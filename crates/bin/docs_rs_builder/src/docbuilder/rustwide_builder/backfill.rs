//! Build rustdoc JSON for releases that were documented before we stored it.

use super::RustwideBuilder;
use anyhow::Result;
use docs_rs_build_limits::blacklist::is_blacklisted;
use docs_rs_database::{crate_details::parse_doc_targets, releases::add_build_logs};
use docs_rs_rustdoc_json::RustdocJsonFormatVersion;
use docs_rs_storage::rustdoc_json_path;
use docs_rs_types::{BuildId, CompressionAlgorithm, KrateName, Version};
use rustwide::Crate;
use sqlx::Connection as _;
use tracing::{error, info, instrument, warn};

const PAGE_SIZE: i64 = 1000;

struct BackfillRelease {
    id: i32,
    name: KrateName,
    version: Version,
    targets: Vec<String>,
    /// Latest successful build, the JSON build logs are attached to it.
    build_id: Option<BuildId>,
}

#[derive(Debug, Default)]
struct BackfillStats {
    releases_built: usize,
    releases_skipped: usize,
    releases_errored: usize,
    targets_succeeded: usize,
    targets_failed: usize,
}

impl RustwideBuilder {
    /// Build & upload missing rustdoc JSON for documented releases, newest first.
    ///
    /// `limit` counts releases for which a build was started.
    pub fn backfill_rustdoc_json(&mut self, latest_only: bool, limit: Option<usize>) -> Result<()> {
        let mut stats = BackfillStats::default();
        let mut before_id = None;

        'pages: loop {
            let page = self
                .runtime
                .block_on(self.backfill_page(latest_only, before_id))?;
            let Some(last) = page.last() else {
                break;
            };
            before_id = Some(last.id);

            for release in &page {
                if limit.is_some_and(|limit| stats.releases_built >= limit) {
                    info!("build limit reached");
                    break 'pages;
                }
                self.backfill_release(release, &mut stats)?;
            }
            info!(?stats, ?before_id, "rustdoc JSON backfill progress");
        }

        info!(?stats, "rustdoc JSON backfill finished");
        Ok(())
    }

    async fn backfill_page(
        &self,
        latest_only: bool,
        before_id: Option<i32>,
    ) -> Result<Vec<BackfillRelease>> {
        let mut conn = self.db.get_async().await?;
        let rows = sqlx::query!(
            r#"SELECT
                 r.id,
                 c.name AS "name: KrateName",
                 r.version AS "version: Version",
                 r.default_target,
                 r.doc_targets,
                 (
                     SELECT b.id
                     FROM builds AS b
                     WHERE b.rid = r.id AND b.build_status = 'success'
                     ORDER BY b.id DESC
                     LIMIT 1
                 ) AS "build_id: BuildId"
               FROM releases AS r
               INNER JOIN crates AS c ON c.id = r.crate_id
               WHERE
                 r.rustdoc_status = true AND
                 ($1::BOOLEAN = false OR c.latest_version_id = r.id) AND
                 ($2::INTEGER IS NULL OR r.id < $2)
               ORDER BY r.id DESC
               LIMIT $3"#,
            latest_only,
            before_id,
            PAGE_SIZE,
        )
        .fetch_all(&mut *conn)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| {
                let mut targets = row
                    .doc_targets
                    .as_ref()
                    .map(parse_doc_targets)
                    .unwrap_or_default();
                if targets.is_empty() {
                    targets.extend(row.default_target);
                }
                BackfillRelease {
                    id: row.id,
                    name: row.name,
                    version: row.version,
                    targets,
                    build_id: row.build_id,
                }
            })
            .collect())
    }

    #[instrument(skip_all, fields(name = %release.name, version = %release.version))]
    fn backfill_release(
        &mut self,
        release: &BackfillRelease,
        stats: &mut BackfillStats,
    ) -> Result<()> {
        let BackfillRelease {
            name,
            version,
            build_id,
            ..
        } = release;

        let missing = self.runtime.block_on(self.missing_json_targets(release))?;
        if missing.is_empty() {
            stats.releases_skipped += 1;
            return Ok(());
        }

        let blacklisted = self.runtime.block_on(async {
            let mut conn = self.db.get_async().await?;
            Ok::<_, anyhow::Error>(is_blacklisted(&mut conn, name).await?)
        })?;
        if blacklisted {
            info!("skipping blacklisted crate");
            stats.releases_skipped += 1;
            return Ok(());
        }

        self.perform_maintenance()?;
        let limits = self.get_limits(name)?;
        let krate = Crate::sparse_registry(
            self.registry_config.sparse_index_host.clone(),
            name.as_str(),
            &version.to_string(),
        )?;

        info!(?missing, "building rustdoc JSON");
        stats.releases_built += 1;
        let results = match self
            .environment
            .release(&krate)
            .directory_label(format!("{name}-{version}"))
            .limits(limits)
            .run(|build| {
                Ok(missing
                    .into_iter()
                    .map(|target| {
                        let json = build.build_rustdoc_json(&target);
                        (target, json)
                    })
                    .collect::<Vec<_>>())
            }) {
            Ok(result) => result.into_inner(),
            Err(err) => {
                // fetch, metadata or sandbox failure: there is no step log to upload.
                error!(?err, "rustdoc JSON build failed before building any target");
                stats.releases_errored += 1;
                return Ok(());
            }
        };

        // Upload before the next `release()` purges the build directory.
        self.publish_json(
            name,
            version,
            results.iter().map(|(target, json)| (target.as_str(), json)),
        );

        for (target, json) in &results {
            if let Err(err) = json {
                warn!(target, ?err, "rustdoc JSON build failed");
                stats.targets_failed += 1;
            } else {
                stats.targets_succeeded += 1;
            }
        }

        let Some(build_id) = *build_id else {
            warn!("release has no successful build to attach the build logs to");
            return Ok(());
        };
        let mut logs = Vec::new();
        for (target, json) in &results {
            logs.extend(self.publish_build_log(
                build_id,
                format!("{target}_json.txt"),
                json,
                json.is_ok(),
            )?);
        }
        self.runtime.block_on(async {
            let mut conn = self.db.get_async().await?;
            add_backfilled_build_logs(&mut conn, build_id, logs).await
        })
    }

    async fn missing_json_targets(&self, release: &BackfillRelease) -> Result<Vec<String>> {
        let mut missing = Vec::new();
        for target in &release.targets {
            // `None`: old files stored zstd-compressed with only a `.json` extension.
            let mut exists = false;
            for alg in [Some(CompressionAlgorithm::Zstd), None] {
                let path = rustdoc_json_path(
                    &release.name,
                    &release.version,
                    target,
                    RustdocJsonFormatVersion::Latest,
                    alg,
                );
                if self.storage.exists(&path).await? {
                    exists = true;
                    break;
                }
            }
            if !exists {
                missing.push(target.clone());
            }
        }
        Ok(missing)
    }
}

/// Builds without `builds_logs` rows predate the table, and the build page lists the
/// S3 prefix for them. Adding a row there would hide their other logs.
async fn add_backfilled_build_logs(
    conn: &mut sqlx::PgConnection,
    build_id: BuildId,
    logs: Vec<(String, bool)>,
) -> Result<()> {
    if logs.is_empty() {
        return Ok(());
    }

    let mut tx = conn.begin().await?;
    let has_rows = sqlx::query_scalar!(
        r#"SELECT EXISTS(SELECT 1 FROM builds_logs WHERE build_id = $1) AS "exists!""#,
        build_id as _,
    )
    .fetch_one(&mut *tx)
    .await?;
    if !has_rows {
        return Ok(());
    }

    // no unique constraint, and the original build may have a failed JSON log row.
    let filenames: Vec<String> = logs.iter().map(|(filename, _)| filename.clone()).collect();
    sqlx::query!(
        "DELETE FROM builds_logs WHERE build_id = $1 AND log_filename = ANY($2)",
        build_id as _,
        &filenames as &[String],
    )
    .execute(&mut *tx)
    .await?;
    add_build_logs(&mut tx, build_id, logs).await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestEnvironment;
    use docs_rs_database::releases::{initialize_build, initialize_crate, initialize_release};
    use docs_rs_utils::block_on_async_with_conn;

    fn log_rows(env: &TestEnvironment, build_id: BuildId) -> Result<Vec<(String, bool)>> {
        block_on_async_with_conn!(env, |mut conn| async {
            Ok(sqlx::query_as::<_, (String, bool)>(
                "SELECT log_filename, success FROM builds_logs WHERE build_id = $1 ORDER BY log_filename",
            )
            .bind(build_id)
            .fetch_all(&mut *conn)
            .await?)
        })
    }

    #[test]
    fn backfilled_build_logs_respect_the_s3_listing_fallback() -> Result<()> {
        let env = TestEnvironment::new()?;
        let (with_rows, without_rows) = block_on_async_with_conn!(env, |mut conn| async {
            let name: KrateName = "krate".parse()?;
            let crate_id = initialize_crate(&mut *conn, &name).await?;
            let release_id =
                initialize_release(&mut *conn, crate_id, &Version::new(0, 1, 0)).await?;
            let with_rows = initialize_build(&mut *conn, release_id).await?;
            let without_rows = initialize_build(&mut *conn, release_id).await?;
            add_build_logs(
                &mut *conn,
                with_rows,
                vec![
                    ("target.txt".into(), true),
                    ("target_json.txt".into(), false),
                ],
            )
            .await?;

            for build_id in [with_rows, without_rows] {
                add_backfilled_build_logs(
                    &mut *conn,
                    build_id,
                    vec![("target_json.txt".into(), true)],
                )
                .await?;
            }
            Ok((with_rows, without_rows))
        })?;

        assert_eq!(
            log_rows(&env, with_rows)?,
            vec![
                ("target.txt".into(), true),
                ("target_json.txt".into(), true),
            ]
        );
        assert!(log_rows(&env, without_rows)?.is_empty());
        Ok(())
    }
}
