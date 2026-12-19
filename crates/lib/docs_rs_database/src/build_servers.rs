use anyhow::Result;
use docs_rs_types::RustcVersion;
use jiff::{SignedDuration, Timestamp};
use jiff_sqlx::ToSqlx as _;

/// What a build server reports about itself, as listed on the builds page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildServerReport {
    pub name: String,
    pub rustc_version: RustcVersion,
    /// The sandbox image, with its registry digest when it has one.
    pub image: Option<String>,
    /// When the build server was last known to be alive.
    pub last_ping: Timestamp,
}

impl BuildServerReport {
    /// A report with `last_ping` set to now.
    pub fn new(
        name: impl Into<String>,
        rustc_version: RustcVersion,
        image: Option<String>,
    ) -> Self {
        Self {
            name: name.into(),
            rustc_version,
            image,
            last_ping: Timestamp::now(),
        }
    }

    /// Store this report, creating the build server's row if needed.
    ///
    /// `last_ping` is written as it is, [`Self::ping`] uses the database's time.
    pub async fn send(&self, conn: &mut sqlx::PgConnection) -> Result<()> {
        sqlx::query!(
            "INSERT INTO build_servers (name, rustc_version, image, last_ping)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (name) DO UPDATE
             SET rustc_version = $2, image = $3, last_ping = $4",
            self.name,
            &self.rustc_version as _,
            self.image,
            self.last_ping.to_sqlx(),
        )
        .execute(conn)
        .await?;
        Ok(())
    }

    /// The stored report of the build server `name`, however old.
    pub async fn fetch(conn: &mut sqlx::PgConnection, name: &str) -> Result<Option<Self>> {
        Ok(sqlx::query!(
            r#"SELECT
                   name,
                   rustc_version as "rustc_version: RustcVersion",
                   image,
                   last_ping as "last_ping: jiff_sqlx::Timestamp"
               FROM build_servers
               WHERE name = $1"#,
            name,
        )
        .fetch_optional(conn)
        .await?
        .map(|row| Self {
            name: row.name,
            rustc_version: row.rustc_version,
            image: row.image,
            last_ping: row.last_ping.to_jiff(),
        }))
    }

    /// Remove the build server `name`, returns whether it existed.
    #[cfg(any(test, feature = "testing"))]
    pub async fn delete(conn: &mut sqlx::PgConnection, name: &str) -> Result<bool> {
        Ok(
            sqlx::query!("DELETE FROM build_servers WHERE name = $1", name)
                .execute(conn)
                .await?
                .rows_affected()
                > 0,
        )
    }

    /// Mark the build server `name` as alive.
    ///
    /// Returns whether its row exists. A missing row is only recreated by [`Self::send`].
    pub async fn ping(conn: &mut sqlx::PgConnection, name: &str) -> Result<bool> {
        let result = sqlx::query!(
            "UPDATE build_servers SET last_ping = NOW() WHERE name = $1",
            name
        )
        .execute(conn)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// All build servers, by name, however old their last ping is.
    pub async fn list_all(conn: &mut sqlx::PgConnection) -> Result<Vec<Self>> {
        Ok(sqlx::query!(
            r#"SELECT
                   name,
                   rustc_version as "rustc_version: RustcVersion",
                   image,
                   last_ping as "last_ping: jiff_sqlx::Timestamp"
               FROM build_servers
               ORDER BY name"#
        )
        .fetch_all(conn)
        .await?
        .into_iter()
        .map(|row| Self {
            name: row.name,
            rustc_version: row.rustc_version,
            image: row.image,
            last_ping: row.last_ping.to_jiff(),
        })
        .collect())
    }

    /// Build servers that pinged in the last 15 minutes, by name.
    ///
    /// The heartbeat is every minute; this tolerates restarts and hides retired servers.
    pub async fn list_active(conn: &mut sqlx::PgConnection) -> Result<Vec<Self>> {
        let cutoff = Timestamp::now() - SignedDuration::from_mins(15);
        Ok(Self::list_all(conn)
            .await?
            .into_iter()
            .filter(|server| server.last_ping > cutoff)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestDatabase;

    fn rustc() -> RustcVersion {
        "rustc 1.97.0-nightly (abcdef123 2026-12-18)"
            .parse()
            .unwrap()
    }

    fn hour_ago() -> Timestamp {
        Timestamp::now() - SignedDuration::from_hours(1)
    }

    /// Store a build server that last pinged an hour ago.
    async fn store_stale(conn: &mut sqlx::PgConnection, name: &str) -> Result<()> {
        BuildServerReport {
            last_ping: hour_ago(),
            ..BuildServerReport::new(name, rustc(), None)
        }
        .send(conn)
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn send_creates_and_updates_the_row() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        store_stale(&mut conn, "builder-1").await?;
        assert!(BuildServerReport::list_active(&mut conn).await?.is_empty());

        let sent = BuildServerReport::new("builder-1", rustc(), Some("img".into()));
        sent.send(&mut conn).await?;

        // new state, and the new ping
        assert_eq!(
            BuildServerReport::list_active(&mut conn)
                .await?
                .iter()
                .map(|server| (&server.name, &server.rustc_version, &server.image))
                .collect::<Vec<_>>(),
            [(&sent.name, &sent.rustc_version, &sent.image)]
        );
        assert!(sent.last_ping > hour_ago());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fetch_returns_the_row_even_when_stale() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        assert_eq!(
            BuildServerReport::fetch(&mut conn, "builder-1").await?,
            None
        );

        store_stale(&mut conn, "builder-1").await?;
        BuildServerReport::new("builder-2", rustc(), Some("img".into()))
            .send(&mut conn)
            .await?;

        let stale = BuildServerReport::fetch(&mut conn, "builder-1")
            .await?
            .unwrap();
        assert_eq!(stale.name, "builder-1");
        assert_eq!(stale.rustc_version, rustc());
        assert_eq!(stale.image, None);
        assert!(stale.last_ping <= hour_ago());

        let fresh = BuildServerReport::fetch(&mut conn, "builder-2")
            .await?
            .unwrap();
        assert_eq!(fresh.image.as_deref(), Some("img"));

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn delete_removes_only_the_named_row() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        BuildServerReport::new("builder-1", rustc(), None)
            .send(&mut conn)
            .await?;
        BuildServerReport::new("builder-2", rustc(), None)
            .send(&mut conn)
            .await?;

        assert!(BuildServerReport::delete(&mut conn, "builder-1").await?);
        assert!(!BuildServerReport::delete(&mut conn, "builder-1").await?);
        assert_eq!(
            BuildServerReport::fetch(&mut conn, "builder-1").await?,
            None
        );
        assert!(
            BuildServerReport::fetch(&mut conn, "builder-2")
                .await?
                .is_some()
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ping_refreshes_existing_rows_only() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        assert!(!BuildServerReport::ping(&mut conn, "builder-1").await?);

        store_stale(&mut conn, "builder-1").await?;
        assert!(BuildServerReport::list_active(&mut conn).await?.is_empty());

        assert!(BuildServerReport::ping(&mut conn, "builder-1").await?);
        assert_eq!(BuildServerReport::list_active(&mut conn).await?.len(), 1);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lists_are_sorted_and_only_active_hides_stale_servers() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        BuildServerReport::new("builder-b", rustc(), None)
            .send(&mut conn)
            .await?;
        store_stale(&mut conn, "builder-stale").await?;
        BuildServerReport::new("builder-a", rustc(), None)
            .send(&mut conn)
            .await?;

        let names: Vec<_> = BuildServerReport::list_active(&mut conn)
            .await?
            .into_iter()
            .map(|server| server.name)
            .collect();
        assert_eq!(names, ["builder-a", "builder-b"]);

        let all: Vec<_> = BuildServerReport::list_all(&mut conn)
            .await?
            .into_iter()
            .map(|server| server.name)
            .collect();
        assert_eq!(all, ["builder-a", "builder-b", "builder-stale"]);

        Ok(())
    }
}
