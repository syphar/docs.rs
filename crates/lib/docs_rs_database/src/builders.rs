use anyhow::Result;
use docs_rs_types::RustcVersion;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Builder {
    pub name: String,
    pub rustc_version: RustcVersion,
}

/// Mark a builder as running, called once on startup.
pub async fn register(
    conn: &mut sqlx::PgConnection,
    name: &str,
    rustc_version: &RustcVersion,
) -> Result<()> {
    sqlx::query!(
        "INSERT INTO builders (name, rustc_version)
         VALUES ($1, $2)
         ON CONFLICT (name) DO UPDATE
         SET rustc_version = EXCLUDED.rustc_version, last_seen_at = NOW()",
        name,
        rustc_version as _,
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Only updates registered builders, so one-off CLI runs never show up as running.
pub async fn set_rustc_version(
    conn: &mut sqlx::PgConnection,
    name: &str,
    rustc_version: &RustcVersion,
) -> Result<()> {
    sqlx::query!(
        "UPDATE builders SET rustc_version = $2 WHERE name = $1",
        name,
        rustc_version as _,
    )
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn heartbeat(conn: &mut sqlx::PgConnection, name: &str) -> Result<()> {
    sqlx::query!(
        "UPDATE builders SET last_seen_at = NOW() WHERE name = $1",
        name
    )
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn unregister(conn: &mut sqlx::PgConnection, name: &str) -> Result<()> {
    sqlx::query!("DELETE FROM builders WHERE name = $1", name)
        .execute(conn)
        .await?;
    Ok(())
}

/// Builders with a recent heartbeat.
pub async fn list_active(conn: &mut sqlx::PgConnection) -> Result<Vec<Builder>> {
    Ok(sqlx::query_as!(
        Builder,
        "SELECT name, rustc_version as \"rustc_version: RustcVersion\"
         FROM builders
         WHERE last_seen_at > NOW() - INTERVAL '2 minutes'
         ORDER BY name"
    )
    .fetch_all(conn)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestDatabase;

    fn version(minor: u64) -> RustcVersion {
        format!("rustc 1.{minor}.0-nightly (abcdef123 2026-01-01)")
            .parse()
            .unwrap()
    }

    fn builder(name: &str, minor: u64) -> Builder {
        Builder {
            name: name.into(),
            rustc_version: version(minor),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lifecycle() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        // not registered yet
        set_rustc_version(&mut conn, "a", &version(0)).await?;
        assert!(list_active(&mut conn).await?.is_empty());

        register(&mut conn, "b", &version(2)).await?;
        register(&mut conn, "a", &version(1)).await?;
        set_rustc_version(&mut conn, "b", &version(3)).await?;
        assert_eq!(
            list_active(&mut conn).await?,
            vec![builder("a", 1), builder("b", 3)]
        );

        sqlx::query!(
            "UPDATE builders SET last_seen_at = NOW() - INTERVAL '1 hour' WHERE name = 'a'"
        )
        .execute(&mut *conn)
        .await?;
        assert_eq!(list_active(&mut conn).await?, vec![builder("b", 3)]);
        heartbeat(&mut conn, "a").await?;
        assert_eq!(list_active(&mut conn).await?.len(), 2);

        unregister(&mut conn, "a").await?;
        assert_eq!(list_active(&mut conn).await?, vec![builder("b", 3)]);
        Ok(())
    }
}
