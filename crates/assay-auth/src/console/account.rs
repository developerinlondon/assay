//! Account deletion state: the pending mark with its last-owner check,
//! what confirming revokes, the purge that follows, erasure holds and the
//! export rate limit.

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Serialize;

pub const ACCOUNT_PENDING: &str = "pending_deletion";
pub const ACCOUNT_PURGING: &str = "purging";
pub const ACCOUNT_DELETED: &str = "deleted";
pub const EXPORT_INTERVAL_SECS: f64 = 3600.0;
const STALE_PURGE_SECS: f64 = 3600.0;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AccountState {
    pub user_id: String,
    pub status: String,
    pub delete_after: Option<f64>,
    pub erase: bool,
    pub requested_at: f64,
    pub updated_at: f64,
}

/// A tenant the user is the last owner of that still has something in it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Blocker {
    pub tenant_id: String,
    /// Any of `members`, `agents`, `subscribers`, `sink`.
    pub reasons: Vec<String>,
}

#[async_trait]
pub trait AccountStore: Send + Sync + 'static {
    async fn account_state(&self, user_id: &str) -> Result<Option<AccountState>>;
    /// Under the member locks: check every tenant the user is the last
    /// owner of, and when none blocks, mark the account pending and revoke
    /// its sessions, tokens, invites, OAuth grants and MCP connections, all
    /// in one transaction. Returns the blockers; empty means done. An
    /// account already pending is left as it is.
    async fn begin_account_deletion(&self, state: &AccountState) -> Result<Vec<Blocker>>;
    /// `false` when no deletion was pending.
    async fn cancel_account_deletion(&self, user_id: &str) -> Result<bool>;
    async fn due_account_deletions(&self, now: f64) -> Result<Vec<AccountState>>;
    /// Make a pending deletion due now, keeping its erase flag. `false`
    /// when none was pending.
    async fn expedite_account_deletion(&self, user_id: &str, now: f64) -> Result<bool> {
        let _ = (user_id, now);
        anyhow::bail!("this account store cannot expedite a pending deletion")
    }
    /// Move a due account to `purging` after checking its blockers again
    /// under the same locks. `Err(blockers)` leaves it pending.
    async fn claim_account_purge(
        &self,
        user_id: &str,
        now: f64,
    ) -> Result<Result<(), Vec<Blocker>>>;
    /// Delete what the account holds and keep the user id as a tombstone:
    /// [`ACCOUNT_PURGE`] plus the scrubbed user row; status `deleted`.
    async fn finish_account_purge(&self, user_id: &str, now: f64) -> Result<()>;
    async fn set_erasure_hold(
        &self,
        tenant_id: &str,
        user_id: &str,
        by: Option<&str>,
        now: f64,
    ) -> Result<bool>;
    async fn erasure_held(&self, tenant_id: &str, user_id: &str) -> Result<bool>;
    /// Take the once-an-hour export slot; `false` when it was taken.
    async fn claim_export(&self, user_id: &str, now: f64) -> Result<bool>;
    /// The profile photo: content type and bytes.
    async fn user_photo(&self, user_id: &str) -> Result<Option<(String, Vec<u8>)>>;
    /// Set, or with `None` remove, the profile photo; `false` when removing
    /// found none.
    async fn set_user_photo(
        &self,
        user_id: &str,
        photo: Option<(&str, &[u8])>,
        now: f64,
    ) -> Result<bool>;
}

/// Revoked when a deletion is confirmed; each binds the user id, and `?`
/// marked `NOW` binds the time. MCP connections carry no user, so the
/// personal tenant's go only when no other owner keeps the tenant.
const CONFIRM_REVOKE: &[&str] = &[
    "DELETE FROM auth.sessions WHERE user_id = ?",
    "DELETE FROM auth.session_meta WHERE user_id = ?",
    "UPDATE auth.personal_tokens SET revoked_at = NOW WHERE user_id = ? AND revoked_at IS NULL",
    "UPDATE auth.tenant_invites SET revoked_at = NOW WHERE created_by = ? AND revoked_at IS NULL AND used_at IS NULL",
    "UPDATE auth.agent_reenrol_codes SET used_at = NOW WHERE issued_by = ? AND used_at IS NULL",
    "UPDATE auth.oidc_refresh_tokens SET revoked = TRUE WHERE user_id = ?",
    "DELETE FROM auth.oidc_sessions WHERE user_id = ?",
    "DELETE FROM auth.oidc_consents WHERE user_id = ?",
    "DELETE FROM auth.oidc_org_consents WHERE user_id = ?",
];

/// Deleted at the purge; each binds the user id. The user row itself is
/// scrubbed, not deleted, so the id stays a tombstone and is never reused.
const ACCOUNT_PURGE: &[&str] = &[
    "DELETE FROM auth.passkeys WHERE user_id = ?",
    "DELETE FROM auth.passkey_ceremonies WHERE user_id = ?",
    "DELETE FROM auth.sessions WHERE user_id = ?",
    "DELETE FROM auth.session_meta WHERE user_id = ?",
    "DELETE FROM auth.user_upstream WHERE user_id = ?",
    "DELETE FROM auth.password_recovery_tokens WHERE user_id = ?",
    "DELETE FROM auth.personal_tokens WHERE user_id = ?",
    "DELETE FROM auth.tenant_invites WHERE created_by = ?",
    "DELETE FROM auth.notification_prefs WHERE user_id = ?",
    "DELETE FROM auth.account_exports WHERE user_id = ?",
    "DELETE FROM auth.user_photos WHERE user_id = ?",
    "DELETE FROM auth.oidc_refresh_tokens WHERE user_id = ?",
    "DELETE FROM auth.oidc_sessions WHERE user_id = ?",
    "DELETE FROM auth.oidc_consents WHERE user_id = ?",
    "DELETE FROM auth.oidc_org_consents WHERE user_id = ?",
    "DELETE FROM auth.erasure_holds WHERE user_id = ?",
    "DELETE FROM auth.zanzibar_tuples WHERE subject_type = 'user' AND subject_id = ?",
    "DELETE FROM auth.zanzibar_tuples WHERE object_type = 'user' AND object_id = ?",
    "UPDATE auth.users SET email = NULL, email_verified = FALSE, display_name = NULL,
         password_hash = NULL WHERE id = ?",
];

/// Identifiers outside the tenant audit that name the user; replaced at
/// the purge. Each binds the user id and `user:<id>`.
const ACCOUNT_SCRUB: &[&str] = &[
    "UPDATE auth.agent_identity_events SET actor = 'erased' WHERE actor IN (?, ?)",
    "UPDATE auth.grant_requests SET requested_by = 'erased' WHERE requested_by IN (?, ?)",
    "UPDATE auth.grant_requests SET decided_by = 'erased' WHERE decided_by IN (?, ?)",
];

/// Tenants the user owns: Org-wide `role:owner` grants, and their own
/// tenant unless a row there says otherwise.
const OWNED: &str = "SELECT org FROM auth.authz_grants
     WHERE principal = ? AND policy = 'role:owner' AND scope = 'org/' || org
     UNION SELECT ? WHERE NOT EXISTS
         (SELECT 1 FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?)";

/// Owners of a tenant besides the user, not counting any account being
/// purged or gone; the founder counts unless a row demotes them.
const OTHER_OWNERS: &str = "SELECT
     (SELECT COUNT(DISTINCT g.principal) FROM auth.authz_grants g
         WHERE g.org = ? AND g.scope = 'org/' || g.org AND g.policy = 'role:owner'
         AND g.principal <> ?
         AND NOT EXISTS (SELECT 1 FROM auth.account_state a WHERE a.user_id = g.principal
             AND a.status IN ('purging', 'deleted')))
   + (SELECT COUNT(*) FROM auth.users u WHERE u.id = ? AND u.id <> ?
         AND NOT EXISTS (SELECT 1 FROM auth.tenant_members m WHERE m.tenant_id = u.id AND m.user_id = u.id)
         AND NOT EXISTS (SELECT 1 FROM auth.account_state a WHERE a.user_id = u.id
             AND a.status IN ('purging', 'deleted')))";

/// `(reason, sql)`: what keeps a last owner from leaving; each binds the
/// tenant, then the user.
const CONTENTS: &[(&str, &str)] = &[
    (
        "members",
        "SELECT COUNT(*) FROM auth.tenant_members WHERE tenant_id = ? AND user_id <> ? AND role <> 'none'",
    ),
    (
        "agents",
        "SELECT COUNT(*) FROM auth.agent_instances WHERE tenant_id = ? AND status = 'active' AND ? IS NOT NULL",
    ),
    (
        "subscribers",
        "SELECT COUNT(*) FROM auth.subscriptions WHERE service_tenant_id = ? AND status = 'active' AND ? IS NOT NULL",
    ),
    (
        "sink",
        "SELECT COUNT(*) FROM auth.audit_sinks WHERE tenant_id = ? AND ? IS NOT NULL",
    ),
];

const DELETED_TENANT: &str =
    "SELECT COUNT(*) FROM auth.tenant_state WHERE tenant_id = ? AND status = 'deleted'";

macro_rules! account_store_impl {
    ($name:ty, $pool:ty, $row:ty, $conv:path, $begin:expr, $lock:expr) => {
        type Conn = sqlx::Transaction<'static, <$pool as PoolDb>::Db>;

        async fn count(conn: &mut Conn, sql: &str, binds: &[&str]) -> Result<i64> {
            let sql = $conv(sql);
            let mut q = sqlx::query_scalar::<_, i64>(&sql);
            for b in binds {
                q = q.bind(*b);
            }
            q.fetch_one(&mut **conn).await.with_context(|| format!("account check: {sql}"))
        }

        /// Lock the member rows of every tenant the user owns, in tenant
        /// order, then report the ones that block.
        async fn blockers(conn: &mut Conn, user: &str) -> Result<Vec<Blocker>> {
            use sqlx::Row;
            let mut owned: Vec<String> = sqlx::query(&$conv(OWNED))
                .bind(user)
                .bind(user)
                .bind(user)
                .bind(user)
                .fetch_all(&mut **conn)
                .await
                .context("owned tenants")?
                .iter()
                .map(|r| r.get::<String, _>(0))
                .collect();
            owned.sort();
            owned.dedup();
            let lock: Option<&str> = $lock;
            let mut out = Vec::new();
            for tenant in owned {
                if let Some(lock) = lock {
                    sqlx::query(&$conv(lock)).bind(&tenant).execute(&mut **conn).await.context("lock members")?;
                }
                if count(conn, DELETED_TENANT, &[&tenant]).await? > 0
                    || count(conn, OTHER_OWNERS, &[&tenant, user, &tenant, user]).await? > 0
                {
                    continue;
                }
                let mut reasons = Vec::new();
                for (reason, sql) in CONTENTS {
                    if count(conn, sql, &[&tenant, user]).await? > 0 {
                        reasons.push(reason.to_string());
                    }
                }
                if !reasons.is_empty() {
                    out.push(Blocker { tenant_id: tenant, reasons });
                }
            }
            Ok(out)
        }

        async fn run_all(conn: &mut Conn, steps: &[&str], user: &str, now: f64, also: Option<&str>) -> Result<()> {
            for step in steps {
                let text = $conv(&step.replace("NOW", "?"));
                let mut q = sqlx::query(&text);
                if step.contains("NOW") {
                    q = q.bind(now);
                }
                q = q.bind(user);
                if let Some(a) = also {
                    q = q.bind(a);
                }
                q.execute(&mut **conn).await.with_context(|| format!("account: {step}"))?;
            }
            Ok(())
        }

        async fn in_tx<T, F>(pool: &$pool, f: F) -> Result<T>
        where
            F: for<'c> FnOnce(&'c mut Conn) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(bool, T)>> + Send + 'c>>,
        {
            let mut tx = pool.begin_with($begin).await.context("begin account tx")?;
            match f(&mut tx).await {
                Ok((commit, v)) => {
                    if commit { tx.commit().await } else { tx.rollback().await }.context("end account tx")?;
                    Ok(v)
                }
                Err(e) => {
                    let _ = tx.rollback().await;
                    Err(e)
                }
            }
        }

        fn map_state(row: &$row) -> AccountState {
            use sqlx::Row;
            AccountState {
                user_id: row.get("user_id"),
                status: row.get("status"),
                delete_after: row.get("delete_after"),
                erase: row.get("erase"),
                requested_at: row.get("requested_at"),
                updated_at: row.get("updated_at"),
            }
        }

        #[async_trait]
        impl AccountStore for $name {
            async fn account_state(&self, user_id: &str) -> Result<Option<AccountState>> {
                let row = sqlx::query(&$conv("SELECT * FROM auth.account_state WHERE user_id = ?"))
                    .bind(user_id)
                    .fetch_optional(&self.pool)
                    .await
                    .context("auth.account_state get")?;
                Ok(row.as_ref().map(map_state))
            }

            async fn begin_account_deletion(&self, s: &AccountState) -> Result<Vec<Blocker>> {
                let s = s.clone();
                in_tx(&self.pool, move |c| {
                    Box::pin(async move {
                        let found = blockers(c, &s.user_id).await?;
                        if !found.is_empty() {
                            return Ok((false, found));
                        }
                        let n = sqlx::query(&$conv(
                            "INSERT INTO auth.account_state
                                 (user_id, status, delete_after, erase, requested_at, updated_at)
                             VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (user_id) DO NOTHING",
                        ))
                        .bind(&s.user_id)
                        .bind(&s.status)
                        .bind(s.delete_after)
                        .bind(s.erase)
                        .bind(s.requested_at)
                        .bind(s.updated_at)
                        .execute(&mut **c)
                        .await
                        .context("auth.account_state insert")?
                        .rows_affected();
                        if n == 1 {
                            run_all(c, CONFIRM_REVOKE, &s.user_id, s.requested_at, None).await?;
                            let u = s.user_id.as_str();
                            if count(c, OTHER_OWNERS, &[u, u, u, u]).await? == 0 {
                                let drop = ["DELETE FROM auth.mcp_connections WHERE tenant_id = ?"];
                                run_all(c, &drop, u, s.requested_at, None).await?;
                            }
                        }
                        Ok((true, Vec::new()))
                    })
                })
                .await
            }

            async fn cancel_account_deletion(&self, user_id: &str) -> Result<bool> {
                let n = sqlx::query(&$conv(
                    "DELETE FROM auth.account_state WHERE user_id = ? AND status = ?",
                ))
                .bind(user_id)
                .bind(ACCOUNT_PENDING)
                .execute(&self.pool)
                .await
                .context("auth.account_state cancel")?
                .rows_affected();
                Ok(n == 1)
            }

            async fn expedite_account_deletion(&self, user_id: &str, now: f64) -> Result<bool> {
                let n = sqlx::query(&$conv(
                    "UPDATE auth.account_state SET delete_after = ?, updated_at = ?
                     WHERE user_id = ? AND status = ?",
                ))
                .bind(now)
                .bind(now)
                .bind(user_id)
                .bind(ACCOUNT_PENDING)
                .execute(&self.pool)
                .await
                .context("auth.account_state expedite")?
                .rows_affected();
                Ok(n == 1)
            }

            async fn due_account_deletions(&self, now: f64) -> Result<Vec<AccountState>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.account_state
                     WHERE (status = ? AND delete_after <= ?) OR (status = ? AND updated_at <= ?)",
                ))
                .bind(ACCOUNT_PENDING)
                .bind(now)
                .bind(ACCOUNT_PURGING)
                .bind(now - STALE_PURGE_SECS)
                .fetch_all(&self.pool)
                .await
                .context("auth.account_state due")?;
                Ok(rows.iter().map(map_state).collect())
            }

            async fn claim_account_purge(&self, user_id: &str, now: f64) -> Result<Result<(), Vec<Blocker>>> {
                let user = user_id.to_string();
                in_tx(&self.pool, move |c| {
                    Box::pin(async move {
                        let found = blockers(c, &user).await?;
                        if !found.is_empty() {
                            return Ok((false, Err(found)));
                        }
                        let n = sqlx::query(&$conv(
                            "UPDATE auth.account_state SET status = ?, updated_at = ?
                             WHERE user_id = ? AND ((status = ? AND delete_after <= ?)
                                OR (status = ? AND updated_at <= ?))",
                        ))
                        .bind(ACCOUNT_PURGING)
                        .bind(now)
                        .bind(&user)
                        .bind(ACCOUNT_PENDING)
                        .bind(now)
                        .bind(ACCOUNT_PURGING)
                        .bind(now - STALE_PURGE_SECS)
                        .execute(&mut **c)
                        .await
                        .context("auth.account_state claim")?
                        .rows_affected();
                        Ok((n == 1, if n == 1 { Ok(()) } else { Err(Vec::new()) }))
                    })
                })
                .await
            }

            async fn finish_account_purge(&self, user_id: &str, now: f64) -> Result<()> {
                let user = user_id.to_string();
                in_tx(&self.pool, move |c| {
                    Box::pin(async move {
                        run_all(c, &crate::authz::membership::PURGE, &user, now, None).await?;
                        run_all(c, ACCOUNT_PURGE, &user, now, None).await?;
                        run_all(c, ACCOUNT_SCRUB, &user, now, Some(&format!("user:{user}"))).await?;
                        sqlx::query(&$conv(
                            "UPDATE auth.account_state SET status = ?, updated_at = ? WHERE user_id = ?",
                        ))
                        .bind(ACCOUNT_DELETED)
                        .bind(now)
                        .bind(&user)
                        .execute(&mut **c)
                        .await
                        .context("auth.account_state deleted")?;
                        Ok((true, ()))
                    })
                })
                .await
            }

            async fn set_erasure_hold(&self, tenant_id: &str, user_id: &str, by: Option<&str>, now: f64) -> Result<bool> {
                let n = match by {
                    Some(by) => sqlx::query(&$conv(
                        "INSERT INTO auth.erasure_holds (tenant_id, user_id, placed_by, created_at)
                         VALUES (?, ?, ?, ?) ON CONFLICT (tenant_id, user_id) DO NOTHING",
                    ))
                    .bind(tenant_id)
                    .bind(user_id)
                    .bind(by)
                    .bind(now)
                    .execute(&self.pool)
                    .await,
                    None => sqlx::query(&$conv(
                        "DELETE FROM auth.erasure_holds WHERE tenant_id = ? AND user_id = ?",
                    ))
                    .bind(tenant_id)
                    .bind(user_id)
                    .execute(&self.pool)
                    .await,
                }
                .context("auth.erasure_holds")?
                .rows_affected();
                Ok(n == 1)
            }

            async fn erasure_held(&self, tenant_id: &str, user_id: &str) -> Result<bool> {
                let n: i64 = sqlx::query_scalar(&$conv(
                    "SELECT COUNT(*) FROM auth.erasure_holds WHERE tenant_id = ? AND user_id = ?",
                ))
                .bind(tenant_id)
                .bind(user_id)
                .fetch_one(&self.pool)
                .await
                .context("auth.erasure_holds get")?;
                Ok(n > 0)
            }

            async fn claim_export(&self, user_id: &str, now: f64) -> Result<bool> {
                let n = sqlx::query(&$conv(
                    "INSERT INTO auth.account_exports (user_id, last_at) VALUES (?, ?)
                     ON CONFLICT (user_id) DO UPDATE SET last_at = excluded.last_at
                     WHERE auth.account_exports.last_at <= ?",
                ))
                .bind(user_id)
                .bind(now)
                .bind(now - EXPORT_INTERVAL_SECS)
                .execute(&self.pool)
                .await
                .context("auth.account_exports claim")?
                .rows_affected();
                Ok(n == 1)
            }

            async fn user_photo(&self, user_id: &str) -> Result<Option<(String, Vec<u8>)>> {
                let row: Option<(String, Vec<u8>)> = sqlx::query_as(&$conv(
                    "SELECT content_type, bytes FROM auth.user_photos WHERE user_id = ?",
                ))
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.user_photos get")?;
                Ok(row)
            }

            async fn set_user_photo(&self, user_id: &str, photo: Option<(&str, &[u8])>, now: f64) -> Result<bool> {
                let n = match photo {
                    Some((content_type, bytes)) => sqlx::query(&$conv(
                        "INSERT INTO auth.user_photos (user_id, content_type, bytes, updated_at)
                         VALUES (?, ?, ?, ?)
                         ON CONFLICT (user_id) DO UPDATE SET content_type = excluded.content_type,
                             bytes = excluded.bytes, updated_at = excluded.updated_at",
                    ))
                    .bind(user_id)
                    .bind(content_type)
                    .bind(bytes)
                    .bind(now)
                    .execute(&self.pool)
                    .await,
                    None => sqlx::query(&$conv("DELETE FROM auth.user_photos WHERE user_id = ?"))
                        .bind(user_id)
                        .execute(&self.pool)
                        .await,
                }
                .context("auth.user_photos set")?
                .rows_affected();
                Ok(n == 1)
            }
        }
    };
}

/// The database a pool belongs to.
pub trait PoolDb {
    type Db: sqlx::Database;
}

#[cfg(feature = "backend-postgres")]
mod pg {
    use super::*;

    impl PoolDb for sqlx::PgPool {
        type Db = sqlx::Postgres;
    }

    account_store_impl!(
        crate::console::PostgresConsoleStore,
        sqlx::PgPool,
        sqlx::postgres::PgRow,
        crate::store::numbered,
        "BEGIN",
        Some("SELECT pg_advisory_xact_lock(hashtext('tenant_members:' || ?))")
    );
}

#[cfg(feature = "backend-sqlite")]
mod sqlite {
    use super::*;

    impl PoolDb for sqlx::SqlitePool {
        type Db = sqlx::Sqlite;
    }

    fn verbatim(sql: &str) -> String {
        sql.to_string()
    }

    account_store_impl!(
        crate::console::SqliteConsoleStore,
        sqlx::SqlitePool,
        sqlx::sqlite::SqliteRow,
        verbatim,
        "BEGIN IMMEDIATE",
        None
    );

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn a_cancelled_transaction_leaves_nothing_open_for_the_next_caller() {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await
                .unwrap();
            sqlx::query("CREATE TABLE t (x INTEGER)")
                .execute(&pool)
                .await
                .unwrap();
            let stuck = in_tx(&pool, |c| {
                Box::pin(async move {
                    sqlx::query("INSERT INTO t VALUES (1)")
                        .execute(&mut **c)
                        .await?;
                    std::future::pending::<()>().await;
                    Ok((true, ()))
                })
            });
            let waited = tokio::time::timeout(std::time::Duration::from_millis(50), stuck).await;
            assert!(waited.is_err(), "cancelled mid-transaction");
            let n: i64 = in_tx(&pool, |c| {
                Box::pin(async move {
                    let n = sqlx::query_scalar("SELECT COUNT(*) FROM t")
                        .fetch_one(&mut **c)
                        .await?;
                    Ok((true, n))
                })
            })
            .await
            .unwrap();
            assert_eq!(n, 0, "the cancelled insert was rolled back");
        }
    }
}
