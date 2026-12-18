//! [`TenancyStore`] over the same Postgres and SQLite console stores.

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::Value;

use crate::authz::Grant;

use super::tenancy_store::{
    Confirmation, Invite, Member, RoleChange, STALE_PURGE_SECS, TenancyStore, TenantState,
};

const UPSERT_MEMBER: &str =
    "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
     VALUES (?, ?, ?, ?, ?)
     ON CONFLICT (tenant_id, user_id) DO UPDATE
         SET role = excluded.role, updated_at = excluded.updated_at";
const MEMBER_ROLE: &str =
    "SELECT role FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?";
const SELECT_GRANTS: &str = "SELECT principal, org, scope, policy FROM auth.authz_grants";
const INSERT_GRANT: &str =
    "INSERT INTO auth.authz_grants (principal, org, scope, policy, source, granted_by, granted_at)
     VALUES (?, ?, ?, ?, 'grant', ?, ?)
     ON CONFLICT (principal, scope, policy) DO NOTHING";
const DELETE_MEMBER: &str = "DELETE FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?";
/// A re-enrol code is spent by whoever redeems it, so it must not outlive
/// its issuer's role in the tenant.
const VOID_ISSUED_CODES: &str = "UPDATE auth.agent_reenrol_codes SET used_at = ?
     WHERE tenant_id = ? AND issued_by = ? AND used_at IS NULL";
const COUNT_OWNERS: &str = "SELECT (SELECT COUNT(*) FROM auth.tenant_members
                  WHERE tenant_id = ? AND role = 'owner')
              + (CASE WHEN EXISTS (SELECT 1 FROM auth.tenant_members
                                   WHERE tenant_id = ? AND user_id = ?)
                        OR NOT EXISTS (SELECT 1 FROM auth.users WHERE id = ?)
                      THEN 0 ELSE 1 END) AS n";

/// The statements one role change runs, in order, with their binds.
fn change_statements(tenant: &str, c: &RoleChange) -> (&'static str, Option<String>) {
    match (&c.role, super::tenancy::is_founder(tenant, &c.user_id)) {
        (Some(role), _) => (UPSERT_MEMBER, Some(role.clone())),
        (None, true) => (UPSERT_MEMBER, Some("none".to_string())),
        (None, false) => (DELETE_MEMBER, None),
    }
}

macro_rules! run_role_changes {
    ($conn:expr, $conv:path, $tenant:expr, $changes:expr, $now:expr) => {{
        use sqlx::Row;
        let mut members = true;
        for c in $changes {
            let row = sqlx::query(&$conv(MEMBER_ROLE))
                .bind($tenant)
                .bind(&c.user_id)
                .fetch_optional(&mut *$conn)
                .await
                .context("auth.tenant_members role")?;
            let role: Option<String> = row.map(|r| r.get("role"));
            members &= match role.as_deref() {
                Some(r) => r != "none",
                None => c.user_id == $tenant,
            };
        }
        for c in $changes.iter().filter(|_| members) {
            let (sql, role) = change_statements($tenant, c);
            let sql = $conv(sql);
            let q = sqlx::query(&sql).bind($tenant).bind(&c.user_id);
            let q = match role {
                Some(r) => q.bind(r).bind($now).bind($now),
                None => q,
            };
            q.execute(&mut *$conn)
                .await
                .context("auth.tenant_members change")?;
            if c.role.as_deref() != Some("owner") {
                sqlx::query(&$conv(VOID_ISSUED_CODES))
                    .bind($now)
                    .bind($tenant)
                    .bind(&c.user_id)
                    .execute(&mut *$conn)
                    .await
                    .context("auth.agent_reenrol_codes void")?;
            }
        }
        let row = sqlx::query(&$conv(COUNT_OWNERS))
            .bind($tenant)
            .bind($tenant)
            .bind($tenant)
            .bind($tenant)
            .fetch_one(&mut *$conn)
            .await
            .context("auth.tenant_members count owners")?;
        members && row.try_get::<i64, _>("n")? > 0
    }};
}

macro_rules! tenancy_store_impl {
    ($name:path, $row:ty, $conv:path, $change:path) => {
        fn map_member(row: &$row) -> Member {
            use sqlx::Row;
            Member {
                tenant_id: row.get("tenant_id"),
                user_id: row.get("user_id"),
                role: row.get("role"),
                created_at: row.get("created_at"),
                updated_at: row.get("updated_at"),
            }
        }

        fn map_grant(row: &$row) -> Grant {
            use sqlx::Row;
            Grant::new(
                row.get("principal"),
                row.get("org"),
                row.get("scope"),
                row.get("policy"),
            )
        }

        fn map_invite(row: &$row) -> Invite {
            use sqlx::Row;
            Invite {
                id: row.get("id"),
                tenant_id: row.get("tenant_id"),
                code_hash: row.get("code_hash"),
                role: row.get("role"),
                created_by: row.get("created_by"),
                created_at: row.get("created_at"),
                expires_at: row.get("expires_at"),
                used_by: row.get("used_by"),
                used_at: row.get("used_at"),
                revoked_at: row.get("revoked_at"),
                email: row.get("email"),
            }
        }

        fn map_state(row: &$row) -> TenantState {
            use sqlx::Row;
            TenantState {
                tenant_id: row.get("tenant_id"),
                status: row.get("status"),
                delete_after: row.get("delete_after"),
                requested_by: row.get("requested_by"),
                updated_at: row.get("updated_at"),
            }
        }

        #[async_trait]
        impl TenancyStore for $name {
            async fn list_members(&self, tenant_id: &str) -> Result<Vec<Member>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.tenant_members WHERE tenant_id = ? ORDER BY created_at",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.tenant_members list")?;
                Ok(rows.iter().map(map_member).collect())
            }

            async fn get_member(&self, tenant_id: &str, user_id: &str) -> Result<Option<Member>> {
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?",
                ))
                .bind(tenant_id)
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.tenant_members get")?;
                Ok(row.as_ref().map(map_member))
            }

            async fn put_member(
                &self,
                tenant_id: &str,
                user_id: &str,
                role: &str,
                now: f64,
            ) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
                     VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT (tenant_id, user_id) DO UPDATE
                         SET role = excluded.role, updated_at = excluded.updated_at",
                ))
                .bind(tenant_id)
                .bind(user_id)
                .bind(role)
                .bind(now)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("auth.tenant_members upsert")?;
                Ok(())
            }

            async fn join_member(
                &self,
                tenant_id: &str,
                user_id: &str,
                role: &str,
                now: f64,
            ) -> Result<bool> {
                let sql = if tenant_id == user_id {
                    "UPDATE auth.tenant_members SET role = ?, updated_at = ?
                     WHERE tenant_id = ? AND user_id = ? AND role = 'none'"
                } else {
                    "INSERT INTO auth.tenant_members AS m (role, updated_at, tenant_id, user_id, created_at)
                     VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT (tenant_id, user_id) DO UPDATE
                         SET role = excluded.role, updated_at = excluded.updated_at
                         WHERE m.role = 'none'"
                };
                let sql = $conv(sql);
                let q = sqlx::query(&sql)
                    .bind(role)
                    .bind(now)
                    .bind(tenant_id)
                    .bind(user_id);
                let q = if tenant_id == user_id { q } else { q.bind(now) };
                let res = q.execute(&self.pool).await.context("auth.tenant_members join")?;
                Ok(res.rows_affected() == 1)
            }

            async fn delete_member(&self, tenant_id: &str, user_id: &str) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?",
                ))
                .bind(tenant_id)
                .bind(user_id)
                .execute(&self.pool)
                .await
                .context("auth.tenant_members delete")?;
                Ok(res.rows_affected() == 1)
            }

            async fn change_roles(
                &self,
                tenant_id: &str,
                changes: &[RoleChange],
                now: f64,
            ) -> Result<bool> {
                $change(&self.pool, tenant_id, changes, now).await
            }

            async fn memberships(&self, user_id: &str) -> Result<Vec<Member>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.tenant_members WHERE user_id = ? ORDER BY created_at",
                ))
                .bind(user_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.tenant_members memberships")?;
                Ok(rows.iter().map(map_member).collect())
            }

            async fn principal_grants(&self, principal: &str) -> Result<Vec<Grant>> {
                let rows = sqlx::query(&$conv(&format!("{SELECT_GRANTS} WHERE principal = ?")))
                    .bind(principal)
                    .fetch_all(&self.pool)
                    .await
                    .context("auth.authz_grants of principal")?;
                Ok(rows.iter().map(map_grant).collect())
            }

            async fn org_grants(&self, org: &str) -> Result<Vec<Grant>> {
                let rows = sqlx::query(&$conv(&format!(
                    "{SELECT_GRANTS} WHERE org = ? ORDER BY principal, scope, policy"
                )))
                .bind(org)
                .fetch_all(&self.pool)
                .await
                .context("auth.authz_grants of org")?;
                Ok(rows.iter().map(map_grant).collect())
            }

            async fn put_grant(&self, g: &Grant, granted_by: &str, now: f64) -> Result<bool> {
                let res = sqlx::query(&$conv(INSERT_GRANT))
                    .bind(&g.principal)
                    .bind(&g.org)
                    .bind(&g.scope)
                    .bind(&g.policy)
                    .bind(granted_by)
                    .bind(now)
                    .execute(&self.pool)
                    .await
                    .context("auth.authz_grants put")?;
                Ok(res.rows_affected() == 1)
            }

            async fn delete_grant(&self, g: &Grant) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.authz_grants WHERE principal = ? AND scope = ? AND policy = ?",
                ))
                .bind(&g.principal)
                .bind(&g.scope)
                .bind(&g.policy)
                .execute(&self.pool)
                .await
                .context("auth.authz_grants delete")?;
                Ok(res.rows_affected() == 1)
            }

            async fn create_invite(&self, i: &Invite) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.tenant_invites
                         (id, tenant_id, code_hash, role, created_by, created_at, expires_at,
                          used_by, used_at, revoked_at, email)
                     VALUES (?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?)",
                ))
                .bind(&i.id)
                .bind(&i.tenant_id)
                .bind(&i.code_hash)
                .bind(&i.role)
                .bind(&i.created_by)
                .bind(i.created_at)
                .bind(i.expires_at)
                .bind(&i.email)
                .execute(&self.pool)
                .await
                .context("auth.tenant_invites insert")?;
                Ok(())
            }

            async fn create_invite_at_epoch(&self, i: &Invite, epoch: i64) -> Result<bool> {
                let res = sqlx::query(&crate::store::epoch::guarded(
                    "INSERT INTO auth.tenant_invites
                         (id, tenant_id, code_hash, role, created_by, created_at, expires_at,
                          used_by, used_at, revoked_at, email)
                     SELECT ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?",
                    $conv,
                ))
                .bind(&i.id)
                .bind(&i.tenant_id)
                .bind(&i.code_hash)
                .bind(&i.role)
                .bind(&i.created_by)
                .bind(i.created_at)
                .bind(i.expires_at)
                .bind(&i.email)
                .bind(&i.created_by)
                .bind(epoch)
                .execute(&self.pool)
                .await
                .context("auth.tenant_invites insert at epoch")?;
                Ok(res.rows_affected() == 1)
            }

            async fn list_invites(&self, tenant_id: &str) -> Result<Vec<Invite>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.tenant_invites WHERE tenant_id = ?
                     ORDER BY created_at DESC LIMIT 500",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.tenant_invites list")?;
                Ok(rows.iter().map(map_invite).collect())
            }

            async fn revoke_invite(&self, tenant_id: &str, id: &str, now: f64) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.tenant_invites SET revoked_at = ?
                     WHERE tenant_id = ? AND id = ? AND used_at IS NULL AND revoked_at IS NULL",
                ))
                .bind(now)
                .bind(tenant_id)
                .bind(id)
                .execute(&self.pool)
                .await
                .context("auth.tenant_invites revoke")?;
                Ok(res.rows_affected() == 1)
            }

            async fn redeem_invite(
                &self,
                code_hash: &str,
                user_id: &str,
                verified_email: Option<&str>,
                now: f64,
            ) -> Result<Option<Invite>> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.tenant_invites SET used_by = ?, used_at = ?
                     WHERE code_hash = ? AND used_at IS NULL AND revoked_at IS NULL
                       AND expires_at > ?
                       AND (email IS NULL OR lower(email) = lower(?))",
                ))
                .bind(user_id)
                .bind(now)
                .bind(code_hash)
                .bind(now)
                .bind(verified_email)
                .execute(&self.pool)
                .await
                .context("auth.tenant_invites redeem")?;
                if res.rows_affected() != 1 {
                    return Ok(None);
                }
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.tenant_invites WHERE code_hash = ?",
                ))
                .bind(code_hash)
                .fetch_optional(&self.pool)
                .await
                .context("auth.tenant_invites get")?;
                Ok(row.as_ref().map(map_invite))
            }

            async fn create_confirmation(&self, c: &Confirmation) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.danger_confirmations
                         (token_hash, tenant_id, user_id, action, params, created_at, expires_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?)",
                ))
                .bind(&c.token_hash)
                .bind(&c.tenant_id)
                .bind(&c.user_id)
                .bind(&c.action)
                .bind(c.params.to_string())
                .bind(c.created_at)
                .bind(c.expires_at)
                .execute(&self.pool)
                .await
                .context("auth.danger_confirmations insert")?;
                Ok(())
            }

            async fn consume_confirmation(
                &self,
                token_hash: &str,
                tenant_id: &str,
                user_id: &str,
                action: &str,
                now: f64,
            ) -> Result<Option<Confirmation>> {
                use sqlx::Row;
                let res = sqlx::query(&$conv(
                    "UPDATE auth.danger_confirmations SET used_at = ?
                     WHERE token_hash = ? AND tenant_id = ? AND user_id = ? AND action = ?
                       AND used_at IS NULL AND expires_at > ?",
                ))
                .bind(now)
                .bind(token_hash)
                .bind(tenant_id)
                .bind(user_id)
                .bind(action)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("auth.danger_confirmations consume")?;
                if res.rows_affected() != 1 {
                    return Ok(None);
                }
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.danger_confirmations WHERE token_hash = ?",
                ))
                .bind(token_hash)
                .fetch_one(&self.pool)
                .await
                .context("auth.danger_confirmations get")?;
                Ok(Some(Confirmation {
                    token_hash: row.get("token_hash"),
                    tenant_id: row.get("tenant_id"),
                    user_id: row.get("user_id"),
                    action: row.get("action"),
                    params: serde_json::from_str(&row.get::<String, _>("params"))
                        .unwrap_or(Value::Null),
                    created_at: row.get("created_at"),
                    expires_at: row.get("expires_at"),
                }))
            }

            async fn tenant_state(&self, tenant_id: &str) -> Result<Option<TenantState>> {
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.tenant_state WHERE tenant_id = ?",
                ))
                .bind(tenant_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.tenant_state get")?;
                Ok(row.as_ref().map(map_state))
            }

            async fn put_tenant_state(&self, s: &TenantState) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.tenant_state
                         (tenant_id, status, delete_after, requested_by, updated_at)
                     VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT (tenant_id) DO UPDATE
                         SET status = excluded.status, delete_after = excluded.delete_after,
                             requested_by = excluded.requested_by,
                             updated_at = excluded.updated_at",
                ))
                .bind(&s.tenant_id)
                .bind(&s.status)
                .bind(s.delete_after)
                .bind(&s.requested_by)
                .bind(s.updated_at)
                .execute(&self.pool)
                .await
                .context("auth.tenant_state upsert")?;
                Ok(())
            }

            async fn clear_tenant_state(&self, tenant_id: &str, status: &str) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.tenant_state WHERE tenant_id = ? AND status = ?",
                ))
                .bind(tenant_id)
                .bind(status)
                .execute(&self.pool)
                .await
                .context("auth.tenant_state clear")?;
                Ok(res.rows_affected() == 1)
            }

            async fn due_deletions(&self, now: f64) -> Result<Vec<TenantState>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.tenant_state
                     WHERE (status = 'pending_deletion' AND delete_after <= ?)
                        OR (status = 'purging' AND updated_at <= ?)",
                ))
                .bind(now)
                .bind(now - STALE_PURGE_SECS)
                .fetch_all(&self.pool)
                .await
                .context("auth.tenant_state due")?;
                Ok(rows.iter().map(map_state).collect())
            }

            async fn claim_deletion(&self, tenant_id: &str, now: f64) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.tenant_state SET status = 'purging', updated_at = ?
                     WHERE tenant_id = ?
                       AND ((status = 'pending_deletion' AND delete_after <= ?)
                            OR (status = 'purging' AND updated_at <= ?))",
                ))
                .bind(now)
                .bind(tenant_id)
                .bind(now)
                .bind(now - STALE_PURGE_SECS)
                .execute(&self.pool)
                .await
                .context("auth.tenant_state claim")?;
                Ok(res.rows_affected() == 1)
            }

            async fn notification_prefs(&self, user_id: &str) -> Result<Option<Value>> {
                use sqlx::Row;
                let row = sqlx::query(&$conv(
                    "SELECT prefs FROM auth.notification_prefs WHERE user_id = ?",
                ))
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.notification_prefs get")?;
                Ok(row.and_then(|r| serde_json::from_str(&r.get::<String, _>("prefs")).ok()))
            }

            async fn put_notification_prefs(
                &self,
                user_id: &str,
                prefs: &Value,
                now: f64,
            ) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.notification_prefs (user_id, prefs, updated_at)
                     VALUES (?, ?, ?)
                     ON CONFLICT (user_id) DO UPDATE
                         SET prefs = excluded.prefs, updated_at = excluded.updated_at",
                ))
                .bind(user_id)
                .bind(prefs.to_string())
                .bind(now)
                .execute(&self.pool)
                .await
                .context("auth.notification_prefs upsert")?;
                Ok(())
            }

            async fn messaging_default(&self, tenant_id: &str) -> Result<Option<String>> {
                use sqlx::Row;
                let row = sqlx::query(&$conv(
                    "SELECT agent_messaging_default FROM auth.messaging_policy WHERE tenant_id = ?",
                ))
                .bind(tenant_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.messaging_policy get")?;
                Ok(row.map(|r| r.get("agent_messaging_default")))
            }

            async fn put_messaging_default(
                &self,
                tenant_id: &str,
                value: Option<&str>,
                now: f64,
            ) -> Result<()> {
                let sql = $conv(match value {
                    Some(_) => {
                        "INSERT INTO auth.messaging_policy
                             (tenant_id, agent_messaging_default, updated_at)
                         VALUES (?, ?, ?)
                         ON CONFLICT (tenant_id) DO UPDATE
                             SET agent_messaging_default = excluded.agent_messaging_default,
                                 updated_at = excluded.updated_at"
                    }
                    None => "DELETE FROM auth.messaging_policy WHERE tenant_id = ?",
                });
                let mut q = sqlx::query(&sql).bind(tenant_id);
                if let Some(v) = value {
                    q = q.bind(v).bind(now);
                }
                q.execute(&self.pool)
                    .await
                    .context("auth.messaging_policy put")?;
                Ok(())
            }
        }
    };
}

#[cfg(feature = "backend-postgres")]
mod pg {
    use super::*;

    fn numbered(sql: &str) -> String {
        crate::store::numbered(sql)
    }

    /// A transaction-scoped advisory lock per tenant serialises role
    /// changes, including inserts of rows that do not exist yet.
    async fn change_roles(
        pool: &sqlx::PgPool,
        tenant: &str,
        changes: &[RoleChange],
        now: f64,
    ) -> Result<bool> {
        let mut tx = pool.begin().await.context("begin role change")?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('tenant_members:' || $1))")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .context("lock tenant members")?;
        let ok = run_role_changes!(tx, numbered, tenant, changes, now);
        if ok {
            tx.commit().await.context("commit role change")?;
        } else {
            tx.rollback().await.context("roll back role change")?;
        }
        Ok(ok)
    }

    tenancy_store_impl!(
        crate::console::PostgresConsoleStore,
        sqlx::postgres::PgRow,
        numbered,
        change_roles
    );
}

#[cfg(feature = "backend-sqlite")]
mod sqlite {
    use super::*;

    fn verbatim(sql: &str) -> String {
        sql.to_string()
    }

    /// `BEGIN IMMEDIATE` takes the write lock before the count, so two
    /// changes cannot both count the owner the other is removing.
    async fn change_roles(
        pool: &sqlx::SqlitePool,
        tenant: &str,
        changes: &[RoleChange],
        now: f64,
    ) -> Result<bool> {
        let mut conn = pool.acquire().await.context("acquire for role change")?;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *conn)
            .await
            .context("begin role change")?;
        let result: Result<bool> =
            async { Ok(run_role_changes!(conn, verbatim, tenant, changes, now)) }.await;
        let end = if matches!(result, Ok(true)) {
            "COMMIT"
        } else {
            "ROLLBACK"
        };
        sqlx::query(end)
            .execute(&mut *conn)
            .await
            .context("end role change")?;
        result
    }

    tenancy_store_impl!(
        crate::console::SqliteConsoleStore,
        sqlx::sqlite::SqliteRow,
        verbatim,
        change_roles
    );
}
