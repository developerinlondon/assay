//! Auth V32: `auth.authz_grants`. Membership confers nothing itself; each
//! member row carries one revocable `role:<role>` grant, written beside it
//! by `authz::membership`. Existing members are backfilled once.

pub(crate) const AUTHZ_GRANTS_VERSION: i32 =
    crate::console::signin::schema_v31::SIGN_IN_METHODS_VERSION + 1;

const BACKFILL: &str = "INSERT INTO auth.authz_grants
     (principal, org, scope, policy, source, granted_by, granted_at)
     SELECT user_id, tenant_id, 'org/' || tenant_id, 'role:' || role, 'membership', NULL, updated_at
     FROM auth.tenant_members WHERE role <> 'none'
     ON CONFLICT (principal, scope, policy) DO NOTHING";

fn table(real: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS auth.authz_grants (
            principal TEXT NOT NULL,
            org TEXT NOT NULL,
            scope TEXT NOT NULL,
            policy TEXT NOT NULL,
            source TEXT NOT NULL,
            granted_by TEXT,
            granted_at {real} NOT NULL,
            PRIMARY KEY (principal, scope, policy))"
    )
}

const APPLIED: &str =
    "SELECT COUNT(*) FROM engine.migrations WHERE module = 'auth' AND version >= ";

#[cfg(feature = "backend-postgres")]
const PG_INDEX: &str = "CREATE INDEX IF NOT EXISTS authz_grants_org ON auth.authz_grants (org)";

/// Run inside the migration transaction, after the DDL packs.
#[cfg(feature = "backend-postgres")]
pub(crate) async fn migrate_postgres(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> anyhow::Result<()> {
    use anyhow::Context;
    for stmt in [table("DOUBLE PRECISION"), PG_INDEX.to_string()] {
        sqlx::query(&stmt)
            .execute(&mut **tx)
            .await
            .context("auth authz grants: ddl")?;
    }
    let applied: i64 = sqlx::query_scalar(&format!("{APPLIED}{AUTHZ_GRANTS_VERSION}"))
        .fetch_one(&mut **tx)
        .await
        .context("auth authz grants: applied")?;
    if applied == 0 {
        sqlx::query(BACKFILL)
            .execute(&mut **tx)
            .await
            .context("auth authz grants: backfill")?;
    }
    Ok(())
}

#[cfg(feature = "backend-sqlite")]
const SQLITE_INDEX: &str = "CREATE INDEX IF NOT EXISTS auth.authz_grants_org ON authz_grants (org)";

/// Run after the other packs, with the auth database attached as `auth`.
#[cfg(feature = "backend-sqlite")]
pub(crate) async fn migrate_sqlite(pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    use anyhow::Context;
    let mut tx = pool.begin().await.context("auth authz grants: begin")?;
    for stmt in [table("REAL"), SQLITE_INDEX.to_string()] {
        sqlx::query(&stmt)
            .execute(&mut *tx)
            .await
            .context("auth authz grants: ddl")?;
    }
    let applied: i64 = sqlx::query_scalar(&format!("{APPLIED}{AUTHZ_GRANTS_VERSION}"))
        .fetch_one(&mut *tx)
        .await
        .context("auth authz grants: applied")?;
    if applied == 0 {
        sqlx::query(BACKFILL)
            .execute(&mut *tx)
            .await
            .context("auth authz grants: backfill")?;
    }
    tx.commit().await.context("auth authz grants: commit")
}
