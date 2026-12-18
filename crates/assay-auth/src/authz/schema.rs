//! Auth V32: `auth.authz_grants`. Membership confers nothing itself: a
//! trigger on `auth.tenant_members` keeps one revocable `role:<role>` grant
//! at the Org per member row, so every membership writer writes the grant
//! in the same statement. It rewrites the grant only when the role changes,
//! so a revoked default grant stays revoked. Existing members are
//! backfilled once.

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
const PG_STATEMENTS: [&str; 3] = [
    "CREATE INDEX IF NOT EXISTS authz_grants_org ON auth.authz_grants (org)",
    "CREATE OR REPLACE FUNCTION auth.authz_membership_grant() RETURNS trigger AS $$
     BEGIN
         IF TG_OP = 'UPDATE' AND NEW.role IS NOT DISTINCT FROM OLD.role THEN
             RETURN NULL;
         END IF;
         IF TG_OP IN ('UPDATE', 'DELETE') THEN
             DELETE FROM auth.authz_grants
             WHERE principal = OLD.user_id AND org = OLD.tenant_id AND source = 'membership';
         END IF;
         IF TG_OP IN ('INSERT', 'UPDATE') AND NEW.role <> 'none' THEN
             INSERT INTO auth.authz_grants
                 (principal, org, scope, policy, source, granted_by, granted_at)
             VALUES (NEW.user_id, NEW.tenant_id, 'org/' || NEW.tenant_id, 'role:' || NEW.role,
                     'membership', NULL, NEW.updated_at)
             ON CONFLICT (principal, scope, policy) DO NOTHING;
         END IF;
         RETURN NULL;
     END $$ LANGUAGE plpgsql",
    "CREATE OR REPLACE TRIGGER tenant_members_authz
     AFTER INSERT OR UPDATE OF role OR DELETE ON auth.tenant_members
     FOR EACH ROW EXECUTE FUNCTION auth.authz_membership_grant()",
];

/// Run inside the migration transaction, after the DDL packs.
#[cfg(feature = "backend-postgres")]
pub(crate) async fn migrate_postgres(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> anyhow::Result<()> {
    use anyhow::Context;
    for stmt in std::iter::once(table("DOUBLE PRECISION")).chain(PG_STATEMENTS.map(String::from)) {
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
const SQLITE_STATEMENTS: [&str; 4] = [
    "CREATE INDEX IF NOT EXISTS auth.authz_grants_org ON authz_grants (org)",
    "CREATE TRIGGER IF NOT EXISTS auth.tenant_members_authz_insert
     AFTER INSERT ON tenant_members WHEN NEW.role <> 'none'
     BEGIN
         INSERT OR IGNORE INTO authz_grants
             (principal, org, scope, policy, source, granted_by, granted_at)
         VALUES (NEW.user_id, NEW.tenant_id, 'org/' || NEW.tenant_id, 'role:' || NEW.role,
                 'membership', NULL, NEW.updated_at);
     END",
    "CREATE TRIGGER IF NOT EXISTS auth.tenant_members_authz_update
     AFTER UPDATE OF role ON tenant_members WHEN NEW.role IS NOT OLD.role
     BEGIN
         DELETE FROM authz_grants
         WHERE principal = OLD.user_id AND org = OLD.tenant_id AND source = 'membership';
         INSERT OR IGNORE INTO authz_grants
             (principal, org, scope, policy, source, granted_by, granted_at)
         SELECT NEW.user_id, NEW.tenant_id, 'org/' || NEW.tenant_id, 'role:' || NEW.role,
                'membership', NULL, NEW.updated_at
         WHERE NEW.role <> 'none';
     END",
    "CREATE TRIGGER IF NOT EXISTS auth.tenant_members_authz_delete
     AFTER DELETE ON tenant_members
     BEGIN
         DELETE FROM authz_grants
         WHERE principal = OLD.user_id AND org = OLD.tenant_id AND source = 'membership';
     END",
];

/// Run after the other packs, with the auth database attached as `auth`.
#[cfg(feature = "backend-sqlite")]
pub(crate) async fn migrate_sqlite(pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    use anyhow::Context;
    let mut tx = pool.begin().await.context("auth authz grants: begin")?;
    for stmt in std::iter::once(table("REAL")).chain(SQLITE_STATEMENTS.map(String::from)) {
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
