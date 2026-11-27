use anyhow::Result;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Builder {
    pub name: String,
    pub rustc_version: String,
}

pub async fn set_rustc_version(
    conn: &mut sqlx::PgConnection,
    name: &str,
    rustc_version: &str,
) -> Result<()> {
    sqlx::query!(
        "INSERT INTO builders (name, rustc_version)
         VALUES ($1, $2)
         ON CONFLICT (name) DO UPDATE
         SET rustc_version = EXCLUDED.rustc_version, updated_at = NOW()",
        name,
        rustc_version,
    )
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn list(conn: &mut sqlx::PgConnection) -> Result<Vec<Builder>> {
    Ok(sqlx::query_as!(
        Builder,
        "SELECT name, rustc_version FROM builders ORDER BY name"
    )
    .fetch_all(conn)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestDatabase;

    #[tokio::test(flavor = "multi_thread")]
    async fn set_and_list() -> Result<()> {
        let db = TestDatabase::with_test_config().await?;
        let mut conn = db.async_conn().await?;

        assert!(list(&mut conn).await?.is_empty());

        set_rustc_version(&mut conn, "b", "rustc 2").await?;
        set_rustc_version(&mut conn, "a", "rustc 1").await?;
        set_rustc_version(&mut conn, "b", "rustc 3").await?;

        assert_eq!(
            list(&mut conn).await?,
            vec![
                Builder {
                    name: "a".into(),
                    rustc_version: "rustc 1".into()
                },
                Builder {
                    name: "b".into(),
                    rustc_version: "rustc 3".into()
                },
            ]
        );
        Ok(())
    }
}
