use crate::Config;
use anyhow::{Context as _, Result};
use arc_swap::ArcSwapOption;
use docs_rs_types::{KrateName, Version};
use docs_rs_utils::spawn_blocking;
use rustsec::advisory::Informational;
use std::{collections::HashSet, path::PathBuf, sync::Arc, time::Duration};
use tokio::{sync::broadcast, task::JoinHandle};
use tracing::{error, info, instrument, warn};

/// Refreshes happen hourly, so the receiver will practically never lag behind.
const CHANGES_CAPACITY: usize = 16;

fn crate_query(name: &KrateName) -> rustsec::database::Query {
    rustsec::database::Query::new()
        .collection(rustsec::Collection::Crates)
        .package_name(
            name.as_str()
                .parse()
                .expect("will never fail because we use KrateName"),
        )
}

/// and opened & loaded rustsec advisory db.
///
/// NOTE: While the real advisory db is a git repo and stored locally on
/// disk, `rustsec::Database` loads everything into memory on `::open`.
#[derive(Debug)]
pub struct RustsecDatabase(pub(crate) Arc<rustsec::Database>);

impl RustsecDatabase {
    /// Fetch the first non-withdrawn unmaintained advisory that affects the
    /// given version.
    ///
    /// Returns `None` when the database has not loaded or no advisory matches.
    #[instrument(skip(self), fields(krate = %name))]
    pub fn find_unmaintained(
        &self,
        name: &KrateName,
        version: &Version,
    ) -> Option<&rustsec::Advisory> {
        let query = crate_query(name)
            .package_version(version.0.clone())
            .withdrawn(false)
            .informational(true);

        self.0
            .query(&query)
            .into_iter()
            .filter(|advisory| advisory.metadata.informational == Some(Informational::Unmaintained))
            // `min_by_key` instead of `find` so the order is deterministic
            .min_by_key(|advisory| advisory.id())
    }
}

type DatabasePtr = Arc<ArcSwapOption<rustsec::Database>>;

/// Crates with any added, removed or changed advisory between two database snapshots.
fn changed_crates(old: &rustsec::Database, new: &rustsec::Database) -> HashSet<KrateName> {
    /// Advisories in `database` without an identical one in `other`.
    fn differing<'a>(
        database: &'a rustsec::Database,
        other: &'a rustsec::Database,
    ) -> impl Iterator<Item = &'a rustsec::Advisory> {
        database
            .iter()
            .filter(|advisory| other.get(advisory.id()) != Some(*advisory))
    }

    // both directions, so removed advisories, or ones moved to another package,
    // also refresh the old crate.
    differing(old, new)
        .chain(differing(new, old))
        .filter(|advisory| advisory.metadata.collection == Some(rustsec::Collection::Crates))
        .filter_map(|advisory| advisory.metadata.package.as_str().parse().ok())
        .collect()
}

/// Swap in a new database and report which crates changed.
fn publish(
    database: &DatabasePtr,
    changes: &broadcast::Sender<Arc<HashSet<KrateName>>>,
    loaded: Arc<rustsec::Database>,
) {
    if let Some(old) = database.swap(Some(loaded.clone())) {
        let changed = changed_crates(&old, &loaded);
        if !changed.is_empty() {
            // fails only without receivers, then nobody is interested.
            let _ = changes.send(Arc::new(changed));
        }
    }
}

/// global rustsec client.
///
/// Manages our local copy of the advisory-db git repo,
/// and it's regular refreshes.
#[derive(Debug)]
pub struct RustsecClient {
    database: DatabasePtr,
    changes: broadcast::Sender<Arc<HashSet<KrateName>>>,
    background_task: Option<JoinHandle<()>>,
}

impl RustsecClient {
    pub async fn from_config(config: &Config) -> Result<Self> {
        let database = Arc::new(ArcSwapOption::empty());
        let (changes, _) = broadcast::channel(CHANGES_CAPACITY);

        // we first try to open an existing local database at the configured location.
        // (either custom folder, or the rustsec standard folder).
        // `rustsec::Database` loads _everything_ into memory on open. At the time of writing
        // it takes ~20ms to load ~1250 advisories. 20ms is ok to add to our server startup time.
        //
        // The background thread will replace that DB later with an updated one.
        match spawn_blocking({
            let advisory_db = config.advisory_db.clone();
            move || Ok(rustsec::Database::open(&advisory_db)?)
        })
        .await
        {
            Ok(loaded) => {
                info!(
                    path = %config.advisory_db.display(),
                    entries = loaded.iter().count(),
                    "loaded existing RustSec advisory database"
                );
                publish(&database, &changes, Arc::new(loaded));
            }
            Err(error) => {
                warn!(
                    ?error,
                    path = %config.advisory_db.display(),
                    "failed to open existing RustSec advisory database; fetching it in the background"
                );
            }
        }

        let background_task = tokio::spawn({
            let database = database.clone();
            let changes = changes.clone();
            let path = config.advisory_db.clone();
            let refresh_frequency: Duration = config.refresh_frequency.into();

            async move {
                loop {
                    if let Err(err) = Self::refresh(path.clone(), &database, &changes).await {
                        error!(?err, "failed to load RustSec database");
                    }

                    tokio::time::sleep(refresh_frequency).await;
                }
            }
        });

        Ok(Self {
            database,
            changes,
            background_task: Some(background_task),
        })
    }

    /// Create a client backed by an already loaded database.
    ///
    /// This is useful for consumers' tests, which should not need to configure
    /// or fetch a RustSec repository.
    #[cfg(any(test, feature = "testing"))]
    pub fn from_database(database: RustsecDatabase) -> Self {
        let pointer = Arc::new(ArcSwapOption::empty());
        pointer.store(Some(database.0));

        Self {
            database: pointer,
            changes: broadcast::channel(CHANGES_CAPACITY).0,
            background_task: None,
        }
    }

    #[instrument(skip_all, fields(path = %path.display()))]
    async fn refresh(
        path: PathBuf,
        database: &DatabasePtr,
        changes: &broadcast::Sender<Arc<HashSet<KrateName>>>,
    ) -> Result<()> {
        info!("refreshing rustsec advisory database");
        let loaded = spawn_blocking(move || {
            let repo = rustsec::Repository::fetch(
                rustsec::repository::git::DEFAULT_URL,
                path.clone(),
                true,
                Duration::from_mins(5),
            )
            .with_context(|| format!("failed to fetch RustSec database at {}", path.display()))?;
            rustsec::Database::load_from_repo(&repo)
                .context("failed to load fetched RustSec database")
        })
        .await?;
        info!(entries = loaded.iter().count(), "...done");
        publish(database, changes, Arc::new(loaded));
        Ok(())
    }

    /// gives you the database for queries, if it's already loaded.
    pub fn database(&self) -> Option<RustsecDatabase> {
        self.database.load().clone().map(RustsecDatabase)
    }

    /// Receive the crates whose advisories changed in a refresh.
    ///
    /// Only reports changes after this call.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<HashSet<KrateName>>> {
        self.changes.subscribe()
    }
}

impl Drop for RustsecClient {
    fn drop(&mut self) {
        if let Some(background_task) = &self.background_task {
            background_task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{advisory, database};
    use docs_rs_types::testing::{DUMMY, V0_1, V1, V2};
    use rustsec::VersionReq;
    use test_case::test_case;

    const OWNED_ALLOC: KrateName = KrateName::from_static("owned-alloc");

    fn assert_unmaintained(
        advisories: impl IntoIterator<Item = rustsec::Advisory>,
        expected: Option<&str>,
    ) -> Result<()> {
        let database = database(advisories)?;
        assert_eq!(
            database
                .find_unmaintained(&OWNED_ALLOC, &V1)
                .map(|advisory| advisory.id().as_str()),
            expected
        );
        Ok(())
    }

    #[test]
    fn finds_unmaintained_advisory() -> Result<()> {
        let inserted = advisory(&OWNED_ALLOC)
            .informational(Informational::Unmaintained)
            .build();

        let database = database([inserted.clone()])?;

        let queried = database
            .find_unmaintained(&OWNED_ALLOC, &V1)
            .expect("unmaintained advisory");
        assert_eq!(queried.id(), inserted.id());
        assert_eq!(queried.title(), "`owned-alloc` is unmaintained");
        assert_eq!(
            queried.metadata.informational,
            Some(Informational::Unmaintained)
        );
        Ok(())
    }

    #[test_case(Some(Informational::Unmaintained), Some("2026-09-24"); "withdrawn")]
    #[test_case(None, None; "security advisory")]
    #[test_case(Some(Informational::Unsound), None; "other informational")]
    #[test_case(Some(Informational::Other("future-notice".to_string())), None; "unknown informational")]
    fn ignores_non_matching_advisory(
        informational: Option<Informational>,
        withdrawn: Option<&str>,
    ) -> Result<()> {
        assert_unmaintained(
            [advisory(&OWNED_ALLOC)
                .maybe_informational(informational)
                .maybe_withdrawn(withdrawn)
                .build()],
            None,
        )
    }

    #[test_case(V0_1, true; "version below the unaffected range is unmaintained")]
    #[test_case(V1, false; "first unaffected version is not unmaintained")]
    #[test_case(V2, false; "later unaffected version is not unmaintained")]
    fn respects_unaffected_versions(version: Version, expected: bool) -> Result<()> {
        let database = database([advisory(&OWNED_ALLOC)
            .informational(Informational::Unmaintained)
            .unaffected(VersionReq::parse(">= 1.0.0").unwrap())
            .build()])?;
        assert_eq!(
            database.find_unmaintained(&OWNED_ALLOC, &version).is_some(),
            expected
        );
        Ok(())
    }

    #[test_case(V0_1, true; "version before the patch is unmaintained")]
    #[test_case(V1, false; "patched version is not unmaintained")]
    fn respects_patched_versions(version: Version, expected: bool) -> Result<()> {
        let database = database([advisory(&OWNED_ALLOC)
            .informational(Informational::Unmaintained)
            .patched(VersionReq::parse(">= 1.0.0").unwrap())
            .build()])?;
        assert_eq!(
            database.find_unmaintained(&OWNED_ALLOC, &version).is_some(),
            expected
        );
        Ok(())
    }

    #[test]
    fn ignores_advisory_for_another_crate() -> Result<()> {
        let advisory_for_other_crate = advisory(&DUMMY)
            .informational(Informational::Unmaintained)
            .build();
        assert_unmaintained([advisory_for_other_crate], None)
    }

    #[test]
    fn finds_no_unmaintained_advisory_in_empty_database() -> Result<()> {
        assert_unmaintained([], None)
    }

    #[test]
    fn finds_first_unmaintained_advisory() -> Result<()> {
        let first = advisory(&OWNED_ALLOC)
            .informational(Informational::Unmaintained)
            .build();

        let database = database([
            first.clone(),
            advisory(&OWNED_ALLOC)
                .informational(Informational::Unmaintained)
                .build(),
        ])?;

        assert_eq!(
            database.find_unmaintained(&OWNED_ALLOC, &V1).unwrap().id(),
            first.id()
        );
        Ok(())
    }

    #[test]
    fn changed_crates_reports_added_removed_and_changed_advisories() -> Result<()> {
        const ADDED: KrateName = KrateName::from_static("added");
        const REMOVED: KrateName = KrateName::from_static("removed");
        const WITHDRAWN: KrateName = KrateName::from_static("withdrawn");

        let unchanged = advisory(&DUMMY).build();
        let removed = advisory(&REMOVED).build();
        let withdrawn = advisory(&WITHDRAWN)
            .id("RUSTSEC-2026-0400")
            .informational(Informational::Unmaintained)
            .build();

        let old = database([unchanged.clone(), removed, withdrawn])?;
        let new = database([
            unchanged,
            advisory(&ADDED).build(),
            advisory(&WITHDRAWN)
                .id("RUSTSEC-2026-0400")
                .informational(Informational::Unmaintained)
                .withdrawn("2026-09-24")
                .build(),
        ])?;

        assert_eq!(
            changed_crates(&old.0, &new.0),
            HashSet::from([ADDED, REMOVED, WITHDRAWN])
        );
        assert!(changed_crates(&new.0, &new.0).is_empty());
        Ok(())
    }

    #[test]
    fn changed_crates_reports_both_crates_when_advisory_moves() -> Result<()> {
        const ID: &str = "RUSTSEC-2026-0401";

        let old = database([advisory(&DUMMY).id(ID).build()])?;
        let new = database([advisory(&OWNED_ALLOC).id(ID).build()])?;

        assert_eq!(
            changed_crates(&old.0, &new.0),
            HashSet::from([DUMMY, OWNED_ALLOC])
        );
        Ok(())
    }

    #[test]
    fn changed_crates_ignores_rust_collection() -> Result<()> {
        let mut toolchain_advisory = advisory(&DUMMY).build();
        toolchain_advisory.metadata.collection = Some(rustsec::Collection::Rust);

        let old = database([])?;
        let new = database([toolchain_advisory])?;

        assert_eq!(new.0.iter().count(), 1, "advisory was loaded");
        assert!(changed_crates(&old.0, &new.0).is_empty());
        Ok(())
    }

    #[test]
    fn publish_reports_changes_after_first_load() -> Result<()> {
        let pointer: DatabasePtr = Arc::new(ArcSwapOption::empty());
        let (changes, mut receiver) = broadcast::channel(CHANGES_CAPACITY);

        let first = database([advisory(&DUMMY).build()])?;
        publish(&pointer, &changes, first.0.clone());
        // the first load has nothing to compare against.
        assert!(receiver.try_recv().is_err());

        // same content again: nothing to report
        publish(&pointer, &changes, first.0);
        assert!(receiver.try_recv().is_err());

        publish(
            &pointer,
            &changes,
            database([advisory(&OWNED_ALLOC).build()])?.0,
        );
        assert_eq!(
            receiver.try_recv()?,
            Arc::new(HashSet::from([DUMMY, OWNED_ALLOC]))
        );
        Ok(())
    }

    #[test]
    fn finds_unmaintained_advisory_alongside_withdrawn_advisory() -> Result<()> {
        const ID: &str = "RUSTSEC-2026-0300";

        assert_unmaintained(
            [
                advisory(&OWNED_ALLOC)
                    .informational(Informational::Unmaintained)
                    .withdrawn("2026-09-24")
                    .build(),
                advisory(&OWNED_ALLOC)
                    .id(ID)
                    .informational(Informational::Unmaintained)
                    .build(),
            ],
            Some(ID),
        )
    }
}
