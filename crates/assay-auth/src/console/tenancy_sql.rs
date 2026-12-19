//! [`TenancyStore`] over the same Postgres and SQLite console stores.

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::Value;

use crate::authz::Grant;

use super::tenancy_store::{
    Confirmation, Invite, Member, RoleChange, STALE_PURGE_SECS, ServiceBinding, TenancyStore,
    TenantState,
};

const SELECT_GRANTS: &str = "SELECT principal, org, scope, policy FROM auth.authz_grants";
const INSERT_GRANT: &str =
    "INSERT INTO auth.authz_grants (principal, org, scope, policy, source, granted_by, granted_at)
     VALUES (?, ?, ?, ?, 'grant', ?, ?)
     ON CONFLICT (principal, scope, policy) DO NOTHING";
/// A re-enrol code is spent by whoever redeems it, so it must not outlive
/// its issuer's role in the tenant.
const VOID_ISSUED_CODES: &str = "UPDATE auth.agent_reenrol_codes SET used_at = ?
     WHERE tenant_id = ? AND issued_by = ? AND used_at IS NULL";
/// Principals granted `role:owner` Org-wide, plus a founder with no member row.
const COUNT_OWNERS: &str = "SELECT (SELECT COUNT(DISTINCT g.principal) FROM auth.authz_grants g
                  WHERE g.org = ? AND g.scope = 'org/' || ? AND g.policy = 'role:owner'
                    AND NOT EXISTS (SELECT 1 FROM auth.account_state a WHERE a.user_id = g.principal
                                    AND a.status IN ('purging', 'deleted')))
              + (CASE WHEN EXISTS (SELECT 1 FROM auth.tenant_members
                                   WHERE tenant_id = ? AND user_id = ?)
                        OR NOT EXISTS (SELECT 1 FROM auth.users WHERE id = ?)
                        OR EXISTS (SELECT 1 FROM auth.account_state WHERE user_id = ?
                                   AND status IN ('purging', 'deleted'))
                      THEN 0 ELSE 1 END) AS n";

/// Org-wide role grants a principal holds; a join requires none.
const ROLE_GRANTS: &str = "SELECT COUNT(*) FROM auth.authz_grants
     WHERE principal = ? AND org = ? AND scope = 'org/' || ? AND policy LIKE 'role:%'";

/// The role a change leaves the member with; `None` removes the row.
fn changed_role<'a>(tenant: &str, c: &'a RoleChange) -> Option<&'a str> {
    match (
        c.role.as_deref(),
        super::tenancy::is_founder(tenant, &c.user_id),
    ) {
        (Some(role), _) => Some(role),
        (None, true) => Some("none"),
        (None, false) => None,
    }
}

macro_rules! run_role_changes {
    ($conn:expr, $conv:path, $tenant:expr, $changes:expr, $now:expr) => {{
        let mut members = true;
        for c in $changes {
            let role: Option<String> =
                crate::authz::membership::member_role!($conn, $conv, $tenant, &c.user_id);
            members &= match role.as_deref() {
                Some(r) => r != "none",
                None => c.user_id == $tenant,
            };
        }
        for c in $changes.iter().filter(|_| members) {
            crate::authz::membership::write_membership!(
                $conn,
                $conv,
                $tenant,
                &c.user_id,
                changed_role($tenant, c),
                $now
            );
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
        members && count_owners!($conn, $conv, $tenant) > 0
    }};
}

macro_rules! count_owners {
    ($conn:expr, $conv:path, $tenant:expr) => {{
        use sqlx::Row;
        let sql = $conv(COUNT_OWNERS);
        let mut q = sqlx::query(&sql);
        for _ in 0..6 {
            q = q.bind($tenant);
        }
        q.fetch_one(&mut *$conn)
            .await
            .context("count owners")?
            .try_get::<i64, _>("n")?
    }};
}

macro_rules! tenancy_store_impl {
    ($name:path, $row:ty, $conv:path, $locked:path) => {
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

        fn map_binding(row: &$row) -> ServiceBinding {
            use sqlx::Row;
            ServiceBinding {
                id: row.get("id"),
                tenant_id: row.get("tenant_id"),
                service_did: row.get("service_did"),
                external_ref: row.get("external_ref"),
                created_at: row.get("created_at"),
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
                let mut tx = $locked(&self.pool, tenant_id).await?;
                crate::authz::membership::write_membership!(
                    tx, $conv, tenant_id, user_id, Some(role), now
                );
                tx.commit().await.context("commit put member")
            }

            async fn join_member(
                &self,
                tenant_id: &str,
                user_id: &str,
                role: &str,
                now: f64,
            ) -> Result<bool> {
                let mut tx = $locked(&self.pool, tenant_id).await?;
                let old = crate::authz::membership::member_role!(tx, $conv, tenant_id, user_id);
                let granted: i64 = sqlx::query_scalar(&$conv(ROLE_GRANTS))
                    .bind(user_id)
                    .bind(tenant_id)
                    .bind(tenant_id)
                    .fetch_one(&mut *tx)
                    .await
                    .context("auth.authz_grants role")?;
                let joins = granted == 0
                    && match old.as_deref() {
                        Some(r) => r == "none",
                        None => tenant_id != user_id,
                    };
                if joins {
                    crate::authz::membership::write_membership!(
                        tx, $conv, tenant_id, user_id, Some(role), now
                    );
                }
                tx.commit().await.context("commit join member")?;
                Ok(joins)
            }

            async fn delete_member(&self, tenant_id: &str, user_id: &str) -> Result<bool> {
                let mut tx = $locked(&self.pool, tenant_id).await?;
                let old = crate::authz::membership::member_role!(tx, $conv, tenant_id, user_id);
                if old.is_some() {
                    crate::authz::membership::write_membership!(
                        tx, $conv, tenant_id, user_id, None, 0.0
                    );
                }
                tx.commit().await.context("commit delete member")?;
                Ok(old.is_some())
            }

            async fn change_roles(
                &self,
                tenant_id: &str,
                changes: &[RoleChange],
                now: f64,
            ) -> Result<bool> {
                let mut tx = $locked(&self.pool, tenant_id).await?;
                let ok = run_role_changes!(tx, $conv, tenant_id, changes, now);
                if ok {
                    tx.commit().await.context("commit role change")?;
                } else {
                    tx.rollback().await.context("roll back role change")?;
                }
                Ok(ok)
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
                let mut tx = $locked(&self.pool, &g.org).await?;
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.authz_grants WHERE principal = ? AND scope = ? AND policy = ?",
                ))
                .bind(&g.principal)
                .bind(&g.scope)
                .bind(&g.policy)
                .execute(&mut *tx)
                .await
                .context("auth.authz_grants delete")?;
                if g.policy == "role:owner" && count_owners!(tx, $conv, &g.org) == 0 {
                    tx.rollback().await.context("roll back grant delete")?;
                    return Err(crate::console::tenancy_store::LastOwner.into());
                }
                tx.commit().await.context("commit grant delete")?;
                Ok(res.rows_affected() == 1)
            }

            async fn tenant_rev(&self, tenant_id: &str) -> Result<i64> {
                let row = sqlx::query(&$conv(
                    "SELECT COUNT(*) AS n, COALESCE(MAX(granted_at), 0) AS mx \
                     FROM auth.authz_grants WHERE org = ?",
                ))
                .bind(tenant_id)
                .fetch_one(&self.pool)
                .await
                .context("auth.authz_grants rev")?;
                use sqlx::Row;
                let n: i64 = row.get("n");
                let mx: f64 = row.get("mx");
                Ok(n * 1_000_000_000_000 + (mx * 1_000_000.0) as i64)
            }

            async fn create_service_binding(&self, b: &ServiceBinding) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "INSERT INTO auth.org_service_bindings
                         (id, tenant_id, service_did, external_ref, created_at)
                     VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT (tenant_id, service_did) DO NOTHING",
                ))
                .bind(&b.id)
                .bind(&b.tenant_id)
                .bind(&b.service_did)
                .bind(&b.external_ref)
                .bind(b.created_at)
                .execute(&self.pool)
                .await
                .context("auth.org_service_bindings create")?;
                Ok(res.rows_affected() == 1)
            }

            async fn list_service_bindings(
                &self,
                tenant_id: &str,
                service_did: Option<&str>,
            ) -> Result<Vec<ServiceBinding>> {
                let mut rows = if let Some(did) = service_did {
                    sqlx::query(&$conv(
                        "SELECT * FROM auth.org_service_bindings
                         WHERE tenant_id = ? AND service_did = ? ORDER BY created_at",
                    ))
                    .bind(tenant_id)
                    .bind(did)
                    .fetch_all(&self.pool)
                    .await
                } else {
                    sqlx::query(&$conv(
                        "SELECT * FROM auth.org_service_bindings
                         WHERE tenant_id = ? ORDER BY created_at",
                    ))
                    .bind(tenant_id)
                    .fetch_all(&self.pool)
                    .await
                }
                .context("auth.org_service_bindings list")?;
                Ok(rows.drain(..).map(|r| map_binding(&r)).collect())
            }

            async fn delete_service_binding(
                &self,
                tenant_id: &str,
                id: &str,
            ) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.org_service_bindings WHERE tenant_id = ? AND id = ?",
                ))
                .bind(tenant_id)
                .bind(id)
                .execute(&self.pool)
                .await
                .context("auth.org_service_bindings delete")?;
                Ok(res.rows_affected() == 1)
            }

            async fn org_for_service(
                &self,
                service_did: &str,
            ) -> Result<Option<ServiceBinding>> {
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.org_service_bindings
                     WHERE service_did = ? ORDER BY created_at LIMIT 1",
                ))
                .bind(service_did)
                .fetch_optional(&self.pool)
                .await
                .context("auth.org_service_bindings by service")?;
                Ok(row.map(|r| map_binding(&r)))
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

    /// A transaction holding the tenant's advisory lock, which serialises
    /// member and grant writes, including inserts of rows not there yet.
    async fn locked(
        pool: &sqlx::PgPool,
        tenant: &str,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>> {
        let mut tx = pool.begin().await.context("begin tenant write")?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('tenant_members:' || $1))")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .context("lock tenant members")?;
        Ok(tx)
    }

    tenancy_store_impl!(
        crate::console::PostgresConsoleStore,
        sqlx::postgres::PgRow,
        numbered,
        locked
    );
}

#[cfg(feature = "backend-sqlite")]
mod sqlite {
    use super::*;

    fn verbatim(sql: &str) -> String {
        sql.to_string()
    }

    /// `BEGIN IMMEDIATE` takes the database write lock before any count,
    /// so two writes cannot both count the owner the other is removing.
    async fn locked(
        pool: &sqlx::SqlitePool,
        tenant: &str,
    ) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
        let _ = tenant;
        pool.begin_with("BEGIN IMMEDIATE")
            .await
            .context("begin tenant write")
    }

    tenancy_store_impl!(
        crate::console::SqliteConsoleStore,
        sqlx::sqlite::SqliteRow,
        verbatim,
        locked
    );
}
