//! Auth V28: Orgs. `auth.tenants` gains a DID, members gain a title, and
//! agents no longer reference `auth.users`, so an Org's id need not be a
//! user's. Existing tenants are backfilled once: a tenants row per account
//! and per tenant id in use, and an explicit owner row for each founder.

use crate::store::types::AGENT_DID_DOMAIN;

pub(crate) const ORGS_VERSION: i32 = 28;

#[cfg(any(feature = "backend-postgres", test))]
pub(crate) const PG_DDL_ORGS: &str = r#"
CREATE TABLE IF NOT EXISTS auth.tenants (tenant_id TEXT PRIMARY KEY, name TEXT NOT NULL, created_at DOUBLE PRECISION NOT NULL);
ALTER TABLE auth.tenants ADD COLUMN IF NOT EXISTS did TEXT;
ALTER TABLE auth.tenant_members ADD COLUMN IF NOT EXISTS title TEXT;
ALTER TABLE auth.agent_blueprints DROP CONSTRAINT IF EXISTS agent_blueprints_tenant_id_fkey;
ALTER TABLE auth.agent_instances DROP CONSTRAINT IF EXISTS agent_instances_tenant_id_fkey;
"#;

#[cfg(feature = "backend-sqlite")]
pub(crate) const SQLITE_DDL_ORGS: &[(&str, &str)] = &[(
    "tenants",
    "CREATE TABLE IF NOT EXISTS auth.tenants (tenant_id TEXT PRIMARY KEY, name TEXT NOT NULL, created_at REAL NOT NULL)",
)];

#[cfg(feature = "backend-sqlite")]
pub(crate) const SQLITE_DDL_ORGS_COLUMNS: &[(&str, &str)] = &[
    (
        "tenants_did",
        "ALTER TABLE auth.tenants ADD COLUMN did TEXT",
    ),
    (
        "tenant_members_title",
        "ALTER TABLE auth.tenant_members ADD COLUMN title TEXT",
    ),
];

pub fn org_did(tenant_id: &str) -> String {
    format!("did:web:{AGENT_DID_DOMAIN}:{tenant_id}")
}

/// The once-only backfill. `local_part` is the backend's expression for
/// the part of `u.email` before the `@`.
fn backfill(local_part: &str) -> [String; 4] {
    let did = format!("'did:web:{AGENT_DID_DOMAIN}:' || tenant_id");
    [
        format!(
            "INSERT INTO auth.tenants (tenant_id, name, created_at)
             SELECT u.id, COALESCE(NULLIF(TRIM(u.display_name), ''), NULLIF({local_part}, ''), u.id),
                    u.created_at
             FROM auth.users u WHERE TRUE
             ON CONFLICT (tenant_id) DO NOTHING"
        ),
        "INSERT INTO auth.tenants (tenant_id, name, created_at)
         SELECT t.tenant_id, t.tenant_id, MIN(t.created_at) FROM (
             SELECT tenant_id, created_at FROM auth.agent_instances
             UNION ALL SELECT tenant_id, created_at FROM auth.tenant_members) t
         GROUP BY t.tenant_id
         ON CONFLICT (tenant_id) DO NOTHING"
            .to_string(),
        format!("UPDATE auth.tenants SET did = {did} WHERE did IS NULL"),
        "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
         SELECT u.id, u.id, 'owner', u.created_at, u.created_at FROM auth.users u WHERE TRUE
         ON CONFLICT (tenant_id, user_id) DO NOTHING"
            .to_string(),
    ]
}

const APPLIED: &str =
    "SELECT COUNT(*) FROM engine.migrations WHERE module = 'auth' AND version >= ";

#[cfg(feature = "backend-postgres")]
pub(crate) async fn backfill_postgres(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let applied: i64 = sqlx::query_scalar(&format!("{APPLIED}{ORGS_VERSION}"))
        .fetch_one(&mut **tx)
        .await
        .context("auth orgs: applied")?;
    if applied > 0 {
        return Ok(());
    }
    for stmt in backfill("split_part(u.email, '@', 1)") {
        sqlx::query(&stmt)
            .execute(&mut **tx)
            .await
            .context("auth orgs: backfill")?;
    }
    Ok(())
}

/// SQLite cannot drop a foreign key, so the two agent tables are rebuilt
/// from their own stored definitions minus the `users` reference, with
/// enforcement off for the swap, as SQLite's ALTER TABLE guide describes.
#[cfg(feature = "backend-sqlite")]
pub(crate) async fn migrate_sqlite(pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    use anyhow::Context;
    let mut conn = pool.acquire().await.context("auth orgs: acquire")?;
    let applied: i64 = sqlx::query_scalar(&format!("{APPLIED}{ORGS_VERSION}"))
        .fetch_one(&mut *conn)
        .await
        .context("auth orgs: applied")?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await?;
    let result: anyhow::Result<()> = async {
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
        let body: anyhow::Result<()> = async {
            for table in ["agent_blueprints", "agent_instances"] {
                drop_users_reference(&mut conn, table).await?;
            }
            if applied == 0 {
                for stmt in backfill("substr(u.email, 1, instr(u.email, '@') - 1)") {
                    sqlx::query(&stmt)
                        .execute(&mut *conn)
                        .await
                        .context("auth orgs: backfill")?;
                }
            }
            Ok(())
        }
        .await;
        let end = if body.is_ok() { "COMMIT" } else { "ROLLBACK" };
        sqlx::query(end).execute(&mut *conn).await?;
        body
    }
    .await;
    let restored = sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await;
    // PRAGMA foreign_keys is a no-op inside an open transaction, so a
    // connection that failed anywhere here never returns to the pool.
    if result.is_err() || restored.is_err() {
        conn.close_on_drop();
    }
    result.and(restored.map(drop).map_err(Into::into))
}

#[cfg(feature = "backend-sqlite")]
const USERS_REFERENCE: &str = "REFERENCES users(id) ON DELETE CASCADE";

#[cfg(feature = "backend-sqlite")]
async fn drop_users_reference(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let sql: Option<String> =
        sqlx::query_scalar("SELECT sql FROM auth.sqlite_master WHERE type = 'table' AND name = ?")
            .bind(table)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(sql) = sql.filter(|s| s.contains(USERS_REFERENCE)) else {
        return Ok(());
    };
    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT sql FROM auth.sqlite_master
         WHERE type = 'index' AND tbl_name = ? AND sql IS NOT NULL",
    )
    .bind(table)
    .fetch_all(&mut *conn)
    .await?;
    let body = &sql[sql.find('(').context("auth orgs: table definition")?..];
    let rebuilt = format!("{table}_v{ORGS_VERSION}");
    let steps = [
        format!(
            "CREATE TABLE auth.{rebuilt} {}",
            body.replace(USERS_REFERENCE, "")
        ),
        format!("INSERT INTO auth.{rebuilt} SELECT * FROM auth.{table}"),
        format!("DROP TABLE auth.{table}"),
        format!("ALTER TABLE auth.{rebuilt} RENAME TO {table}"),
    ];
    for step in steps.iter().chain(
        &indexes
            .iter()
            .map(|i| i.replacen(" INDEX ", " INDEX auth.", 1))
            .collect::<Vec<_>>(),
    ) {
        sqlx::query(step)
            .execute(&mut *conn)
            .await
            .with_context(|| format!("auth orgs: rebuild {table}"))?;
    }
    Ok(())
}

#[cfg(all(test, feature = "backend-sqlite"))]
mod tests {
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::{Connection, Executor};

    #[tokio::test]
    async fn a_failed_begin_leaves_foreign_keys_on() {
        let dir = tempfile::tempdir().unwrap();
        let engine = dir.path().join("engine.db");
        let auth = dir.path().join("auth.db");
        let opts = SqliteConnectOptions::new()
            .filename(dir.path().join("main.db"))
            .create_if_missing(true)
            .busy_timeout(std::time::Duration::ZERO);
        let pool = crate::schema::attached_sqlite_pool(
            opts,
            engine.display().to_string(),
            auth.display().to_string(),
        )
        .await;
        crate::schema::migrate_sqlite(&pool).await.unwrap();

        let mut writer =
            sqlx::SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&engine))
                .await
                .unwrap();
        writer.execute("BEGIN IMMEDIATE").await.unwrap();
        assert!(super::migrate_sqlite(&pool).await.is_err());
        writer.execute("ROLLBACK").await.unwrap();

        let on: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            on, 1,
            "the pool hands out a connection with enforcement off"
        );
    }
}
