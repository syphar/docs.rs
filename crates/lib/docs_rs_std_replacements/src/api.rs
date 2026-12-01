use crate::{Config, ReplacementMap};
use anyhow::Result;
use arc_swap::ArcSwapOption;
use bon::bon;
use docs_rs_types::KrateName;
use docs_rs_utils::APP_USER_AGENT;
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_retry::{RetryTransientMiddleware, policies::ExponentialBackoff};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::{sync::broadcast, task::JoinHandle};
use tracing::{error, info, instrument};
use url::Url;

/// Refreshes happen hourly, so the receiver will practically never lag behind.
const CHANGES_CAPACITY: usize = 16;

/// Crates with an added, removed or changed replacement between two snapshots.
fn changed_crates(old: &ReplacementMap, new: &ReplacementMap) -> HashSet<KrateName> {
    let all_keys: HashSet<_> = HashSet::from_iter(old.keys().chain(new.keys()));

    all_keys
        .into_iter()
        .filter(|name| old.get(*name) != new.get(*name))
        .cloned()
        .collect()
}

#[derive(Debug)]
struct Inner {
    client: ClientWithMiddleware,
    url: Url,
    database: Arc<ArcSwapOption<ReplacementMap>>,
    changes: broadcast::Sender<Arc<HashSet<KrateName>>>,
}

impl Inner {
    #[instrument(skip_all)]
    async fn refresh(&self) -> Result<()> {
        info!(url = %self.url, "refreshing standard-library replacements");

        let loaded: ReplacementMap = self
            .client
            .get(self.url.clone())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        info!(entries = loaded.len(), "...done");

        let loaded = Arc::new(loaded);
        if let Some(old) = self.database.swap(Some(loaded.clone())) {
            let changed = changed_crates(&old, &loaded);
            if !changed.is_empty() {
                // fails only without receivers, then nobody is interested.
                let _ = self.changes.send(Arc::new(changed));
            }
        }
        Ok(())
    }
}

/// A replacement dataset refreshed in the background.
#[derive(Debug)]
pub struct StdReplacements {
    inner: Arc<Inner>,
    background_task: Option<JoinHandle<()>>,
}

#[bon]
impl StdReplacements {
    /// Refresh in the background at the configured frequency.
    pub async fn from_config(config: &Config) -> Result<Self> {
        Self::builder(config)
            .start_background_refresh(true)
            .initial_data_load(false)
            .build()
            .await
    }

    #[builder(on(_, into))]
    pub(crate) async fn new(
        #[builder(start_fn)] config: &Config,
        #[builder(default = true)] start_background_refresh: bool,
        #[builder(default = false)] initial_data_load: bool,
    ) -> Result<Self> {
        let client = ClientBuilder::new(
            reqwest::Client::builder()
                .user_agent(APP_USER_AGENT)
                .gzip(true)
                .timeout(Duration::from_secs(30))
                .build()?,
        )
        .with(RetryTransientMiddleware::new_with_policy(
            ExponentialBackoff::builder().build_with_max_retries(config.max_retries),
        ))
        .build();

        let (changes, _) = broadcast::channel(CHANGES_CAPACITY);
        let inner = Arc::new(Inner {
            client,
            url: config.url.clone(),
            database: Arc::new(ArcSwapOption::empty()),
            changes,
        });

        if initial_data_load {
            inner.refresh().await?;
        }

        let background_task = start_background_refresh.then(|| {
            tokio::spawn({
                let inner = inner.clone();
                let refresh_frequency: Duration = config.refresh_frequency.into();
                async move {
                    if initial_data_load {
                        // Fresh data was loaded for the test, so wait until the next cycle.
                        tokio::time::sleep(refresh_frequency).await;
                    }
                    loop {
                        if let Err(err) = inner.refresh().await {
                            error!(?err, url = %inner.url, "failed to load standard-library replacements");
                        }

                        tokio::time::sleep(refresh_frequency).await;
                    }
                }
            })
        });

        Ok(Self {
            inner,
            background_task,
        })
    }

    /// Fetch the current replacement dataset and publish it as a new snapshot.
    #[cfg(test)]
    async fn refresh(&self) -> Result<()> {
        self.inner.refresh().await
    }

    /// Return a stable snapshot, or None if the first load has not succeeded yet.
    pub fn database(&self) -> Option<Arc<ReplacementMap>> {
        self.inner.database.load_full()
    }

    /// Receive the crates whose replacement changed in a refresh.
    ///
    /// Only reports changes after this call.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<HashSet<KrateName>>> {
        self.inner.changes.subscribe()
    }
}

impl Drop for StdReplacements {
    fn drop(&mut self) {
        if let Some(background_task) = &self.background_task {
            background_task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{StdReplacementMockServer, std_replacement};
    use docs_rs_types::KrateName;
    use http::StatusCode;
    use test_case::test_case;

    const FAKE_PACKAGE: KrateName = KrateName::from_static("fake-package");

    async fn loaded_client(server: &StdReplacementMockServer) -> Result<StdReplacements> {
        StdReplacements::builder(&server.config().build())
            .start_background_refresh(false)
            .initial_data_load(true)
            .build()
            .await
    }

    #[tokio::test]
    async fn get_reads_loaded_snapshot() -> Result<()> {
        let server = StdReplacementMockServer::new().await;
        let server = server
            .mock()
            .replacement(FAKE_PACKAGE, std_replacement("Use std"))
            .start()
            .await;
        let api = loaded_client(&server).await?;
        let replacement = api
            .database()
            .and_then(|database| database.get(&FAKE_PACKAGE).cloned());
        assert_eq!(replacement.unwrap().description(), "Use std");
        server.assert_async().await;
        Ok(())
    }

    #[tokio::test]
    async fn refresh_reports_changed_crates() -> Result<()> {
        const UNCHANGED: KrateName = KrateName::from_static("unchanged");
        const REMOVED: KrateName = KrateName::from_static("removed");
        const ADDED: KrateName = KrateName::from_static("added");

        async fn with_initial_data(server: StdReplacementMockServer) -> StdReplacementMockServer {
            server
                .mock()
                .replacement(FAKE_PACKAGE, std_replacement("Use std"))
                .replacement(UNCHANGED, std_replacement("Use core"))
                .replacement(REMOVED, std_replacement("Use alloc"))
                .start()
                .await
        }

        let mut server = with_initial_data(StdReplacementMockServer::new().await).await;
        let api = StdReplacements::builder(&server.config().build())
            .start_background_refresh(false)
            .build()
            .await?;
        let mut changes = api.subscribe();

        // first load: nothing to compare against
        api.refresh().await?;
        assert!(changes.try_recv().is_err());

        // identical data
        server.assert_and_remove_mock().await;
        server = with_initial_data(server).await;
        api.refresh().await?;
        assert!(changes.try_recv().is_err());

        // failed refresh keeps the old data
        server.assert_and_remove_mock().await;
        server = server
            .mock()
            .status_code(StatusCode::INTERNAL_SERVER_ERROR)
            .start()
            .await;
        assert!(api.refresh().await.is_err());
        assert!(changes.try_recv().is_err());

        server.assert_and_remove_mock().await;
        server = server
            .mock()
            .replacement(FAKE_PACKAGE, std_replacement("Use std, really"))
            .replacement(UNCHANGED, std_replacement("Use core"))
            .replacement(ADDED, std_replacement("Use alloc"))
            .start()
            .await;
        api.refresh().await?;
        assert_eq!(
            changes.try_recv()?,
            Arc::new(HashSet::from([FAKE_PACKAGE, REMOVED, ADDED]))
        );
        server.assert_async().await;
        Ok(())
    }

    #[test_case(500, "failed"; "HTTP error")]
    #[test_case(404, "missing"; "missing dataset")]
    #[test_case(200, "invalid JSON"; "invalid dataset")]
    #[tokio::test]
    async fn refresh_retains_snapshot_on_failure_then_replaces_it(
        status: usize,
        body: &str,
    ) -> Result<()> {
        let mut server = StdReplacementMockServer::new()
            .await
            .mock()
            .replacement(FAKE_PACKAGE, std_replacement("Use std"))
            .start()
            .await;
        let api = loaded_client(&server).await?;
        let old = api.database().expect("loaded database");
        server.assert_and_remove_mock().await;
        server = server
            .mock()
            .status_code(StatusCode::from_u16(status as u16)?)
            .raw_body(body.to_owned())
            .start()
            .await;
        assert!(api.refresh().await.is_err());
        assert!(Arc::ptr_eq(&old, &api.database().unwrap()));
        server.assert_and_remove_mock().await;
        server = server.mock().start().await;
        api.refresh().await?;
        assert!(api.database().expect("updated database").is_empty());
        assert_eq!(old.len(), 1);
        server.assert_async().await;
        Ok(())
    }
}
