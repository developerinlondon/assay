//! [`ConsoleStore`] over Postgres and SQLite. One SQL body serves both: the
//! queries use `?` placeholders that the Postgres impl renumbers.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;

use super::store::{
    AuditQuery, AuditRecord, ConsoleStore, GrantRequest, Group, LastSeen, PersonalToken,
};

fn encode_scopes(v: &[String]) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string())
}

fn decode_scopes(s: &str) -> Vec<String> {
    serde_json::from_str(s).unwrap_or_default()
}

macro_rules! console_store_impl {
    ($name:ident, $pool:ty, $row:ty, $conv:path) => {
        #[derive(Clone)]
        pub struct $name {
            pub(crate) pool: $pool,
        }

        impl $name {
            pub fn new(pool: $pool) -> Self {
                Self { pool }
            }
            pub fn into_dyn(self) -> Arc<dyn ConsoleStore> {
                Arc::new(self)
            }
        }

        fn map_group(row: &$row) -> Group {
            use sqlx::Row;
            Group {
                id: row.get("id"),
                tenant_id: row.get("tenant_id"),
                slug: row.get("slug"),
                name: row.get("name"),
                created_at: row.get("created_at"),
                updated_at: row.get("updated_at"),
            }
        }

        fn map_request(row: &$row) -> GrantRequest {
            use sqlx::Row;
            GrantRequest {
                id: row.get("id"),
                tenant_id: row.get("tenant_id"),
                object: row.get("object"),
                relation: row.get("relation"),
                subject: row.get("subject"),
                status: row.get("status"),
                requested_by: row.get("requested_by"),
                reason: row.get("reason"),
                created_at: row.get("created_at"),
                decided_at: row.get("decided_at"),
                decided_by: row.get("decided_by"),
            }
        }

        fn map_token(row: &$row) -> PersonalToken {
            use sqlx::Row;
            PersonalToken {
                id: row.get("id"),
                user_id: row.get("user_id"),
                tenant_id: row.get("tenant_id"),
                name: row.get("name"),
                token_hash: row.get("token_hash"),
                prefix: row.get("prefix"),
                scopes: decode_scopes(&row.get::<String, _>("scopes")),
                created_at: row.get("created_at"),
                expires_at: row.get("expires_at"),
                last_used_at: row.get("last_used_at"),
                revoked_at: row.get("revoked_at"),
            }
        }

        fn map_audit(row: &$row) -> AuditRecord {
            use sqlx::Row;
            AuditRecord {
                id: row.get("id"),
                tenant_id: row.get("tenant_id"),
                created_at: row.get("created_at"),
                last_at: row.get("last_at"),
                kind: row.get("kind"),
                action: row.get("action"),
                outcome: row.get("outcome"),
                actor: row.get("actor"),
                agent_did: row.get("agent_did"),
                key_id: row.get("key_id"),
                subject: row.get("subject"),
                detail: serde_json::from_str(&row.get::<String, _>("detail"))
                    .unwrap_or(serde_json::Value::Null),
                count: row.get("count"),
                dedupe_key: row.get("dedupe_key"),
            }
        }

        #[async_trait]
        impl ConsoleStore for $name {
            async fn create_group(&self, g: &Group) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "INSERT INTO auth.agentid_groups
                         (id, tenant_id, slug, name, created_at, updated_at)
                     VALUES (?, ?, ?, ?, ?, ?)
                     ON CONFLICT (tenant_id, slug) DO NOTHING",
                ))
                .bind(&g.id)
                .bind(&g.tenant_id)
                .bind(&g.slug)
                .bind(&g.name)
                .bind(g.created_at)
                .bind(g.updated_at)
                .execute(&self.pool)
                .await
                .context("auth.agentid_groups insert")?;
                Ok(res.rows_affected() == 1)
            }

            async fn list_groups(&self, tenant_id: &str) -> Result<Vec<Group>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.agentid_groups WHERE tenant_id = ? ORDER BY slug",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.agentid_groups list")?;
                Ok(rows.iter().map(map_group).collect())
            }

            async fn get_group(&self, tenant_id: &str, slug: &str) -> Result<Option<Group>> {
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.agentid_groups WHERE tenant_id = ? AND slug = ?",
                ))
                .bind(tenant_id)
                .bind(slug)
                .fetch_optional(&self.pool)
                .await
                .context("auth.agentid_groups get")?;
                Ok(row.as_ref().map(map_group))
            }

            async fn rename_group(
                &self,
                tenant_id: &str,
                slug: &str,
                name: &str,
                now: f64,
            ) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.agentid_groups SET name = ?, updated_at = ?
                     WHERE tenant_id = ? AND slug = ?",
                ))
                .bind(name)
                .bind(now)
                .bind(tenant_id)
                .bind(slug)
                .execute(&self.pool)
                .await
                .context("auth.agentid_groups rename")?;
                Ok(res.rows_affected() == 1)
            }

            async fn delete_group(&self, tenant_id: &str, slug: &str) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.agentid_groups WHERE tenant_id = ? AND slug = ?",
                ))
                .bind(tenant_id)
                .bind(slug)
                .execute(&self.pool)
                .await
                .context("auth.agentid_groups delete")?;
                Ok(res.rows_affected() == 1)
            }

            async fn create_grant_request(&self, r: &GrantRequest) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.grant_requests
                         (id, tenant_id, object, relation, subject, status, requested_by,
                          reason, created_at, decided_at, decided_by)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                ))
                .bind(&r.id)
                .bind(&r.tenant_id)
                .bind(&r.object)
                .bind(&r.relation)
                .bind(&r.subject)
                .bind(&r.status)
                .bind(&r.requested_by)
                .bind(&r.reason)
                .bind(r.created_at)
                .bind(r.decided_at)
                .bind(&r.decided_by)
                .execute(&self.pool)
                .await
                .context("auth.grant_requests insert")?;
                Ok(())
            }

            async fn list_grant_requests(
                &self,
                tenant_id: &str,
                status: Option<&str>,
            ) -> Result<Vec<GrantRequest>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.grant_requests
                     WHERE tenant_id = ? AND (? IS NULL OR status = ?)
                     ORDER BY created_at DESC, id DESC LIMIT 500",
                ))
                .bind(tenant_id)
                .bind(status)
                .bind(status)
                .fetch_all(&self.pool)
                .await
                .context("auth.grant_requests list")?;
                Ok(rows.iter().map(map_request).collect())
            }

            async fn get_grant_request(
                &self,
                tenant_id: &str,
                id: &str,
            ) -> Result<Option<GrantRequest>> {
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.grant_requests WHERE tenant_id = ? AND id = ?",
                ))
                .bind(tenant_id)
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.grant_requests get")?;
                Ok(row.as_ref().map(map_request))
            }

            async fn decide_grant_request(
                &self,
                tenant_id: &str,
                id: &str,
                status: &str,
                decided_by: &str,
                now: f64,
            ) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.grant_requests
                     SET status = ?, decided_by = ?, decided_at = ?
                     WHERE tenant_id = ? AND id = ? AND status = 'pending'",
                ))
                .bind(status)
                .bind(decided_by)
                .bind(now)
                .bind(tenant_id)
                .bind(id)
                .execute(&self.pool)
                .await
                .context("auth.grant_requests decide")?;
                Ok(res.rows_affected() == 1)
            }

            async fn reopen_grant_request(&self, tenant_id: &str, id: &str) -> Result<()> {
                sqlx::query(&$conv(
                    "UPDATE auth.grant_requests
                     SET status = 'pending', decided_by = NULL, decided_at = NULL
                     WHERE tenant_id = ? AND id = ? AND status = 'approved'",
                ))
                .bind(tenant_id)
                .bind(id)
                .execute(&self.pool)
                .await
                .context("auth.grant_requests reopen")?;
                Ok(())
            }

            async fn transition_subscription(
                &self,
                subscriber_tenant_id: &str,
                id: &str,
                from: &str,
                to: &str,
                now: f64,
            ) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.subscriptions SET status = ?, updated_at = ?
                     WHERE subscriber_tenant_id = ? AND id = ? AND status = ?",
                ))
                .bind(to)
                .bind(now)
                .bind(subscriber_tenant_id)
                .bind(id)
                .bind(from)
                .execute(&self.pool)
                .await
                .context("auth.subscriptions transition")?;
                Ok(res.rows_affected() == 1)
            }

            async fn create_token(&self, t: &PersonalToken) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.personal_tokens
                         (id, user_id, tenant_id, name, token_hash, prefix, scopes, created_at,
                          expires_at, last_used_at, revoked_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                ))
                .bind(&t.id)
                .bind(&t.user_id)
                .bind(&t.tenant_id)
                .bind(&t.name)
                .bind(&t.token_hash)
                .bind(&t.prefix)
                .bind(encode_scopes(&t.scopes))
                .bind(t.created_at)
                .bind(t.expires_at)
                .bind(t.last_used_at)
                .bind(t.revoked_at)
                .execute(&self.pool)
                .await
                .context("auth.personal_tokens insert")?;
                Ok(())
            }

            async fn create_token_at_epoch(&self, t: &PersonalToken, epoch: i64) -> Result<bool> {
                let res = sqlx::query(&crate::store::epoch::guarded(
                    "INSERT INTO auth.personal_tokens
                         (id, user_id, tenant_id, name, token_hash, prefix, scopes, created_at,
                          expires_at, last_used_at, revoked_at)
                     SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?",
                    $conv,
                ))
                .bind(&t.id)
                .bind(&t.user_id)
                .bind(&t.tenant_id)
                .bind(&t.name)
                .bind(&t.token_hash)
                .bind(&t.prefix)
                .bind(encode_scopes(&t.scopes))
                .bind(t.created_at)
                .bind(t.expires_at)
                .bind(t.last_used_at)
                .bind(t.revoked_at)
                .bind(&t.user_id)
                .bind(epoch)
                .execute(&self.pool)
                .await
                .context("auth.personal_tokens insert at epoch")?;
                Ok(res.rows_affected() == 1)
            }

            async fn list_tokens(&self, user_id: &str) -> Result<Vec<PersonalToken>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.personal_tokens WHERE user_id = ?
                     ORDER BY created_at DESC, id DESC",
                ))
                .bind(user_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.personal_tokens list")?;
                Ok(rows.iter().map(map_token).collect())
            }

            async fn token_by_hash(&self, token_hash: &str) -> Result<Option<PersonalToken>> {
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.personal_tokens WHERE token_hash = ?",
                ))
                .bind(token_hash)
                .fetch_optional(&self.pool)
                .await
                .context("auth.personal_tokens get")?;
                Ok(row.as_ref().map(map_token))
            }

            async fn revoke_token(&self, user_id: &str, id: &str, now: f64) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.personal_tokens SET revoked_at = ?
                     WHERE user_id = ? AND id = ? AND revoked_at IS NULL",
                ))
                .bind(now)
                .bind(user_id)
                .bind(id)
                .execute(&self.pool)
                .await
                .context("auth.personal_tokens revoke")?;
                Ok(res.rows_affected() == 1)
            }

            async fn touch_token(&self, id: &str, now: f64) -> Result<()> {
                sqlx::query(&$conv(
                    "UPDATE auth.personal_tokens SET last_used_at = ?
                     WHERE id = ? AND (last_used_at IS NULL OR last_used_at <= ?)",
                ))
                .bind(now)
                .bind(id)
                .bind(now - 60.0)
                .execute(&self.pool)
                .await
                .context("auth.personal_tokens touch")?;
                Ok(())
            }

            async fn append_audit(&self, r: &AuditRecord, collapse_secs: Option<f64>) -> Result<()> {
                if let (Some(window), Some(key)) = (collapse_secs, r.dedupe_key.as_deref()) {
                    let res = sqlx::query(&$conv(
                        "UPDATE auth.tenant_audit SET count = count + 1, last_at = ?
                         WHERE tenant_id = ? AND dedupe_key = ? AND last_at >= ?",
                    ))
                    .bind(r.last_at)
                    .bind(&r.tenant_id)
                    .bind(key)
                    .bind(r.last_at - window)
                    .execute(&self.pool)
                    .await
                    .context("auth.tenant_audit collapse")?;
                    if res.rows_affected() > 0 {
                        return Ok(());
                    }
                }
                sqlx::query(&$conv(
                    "INSERT INTO auth.tenant_audit
                         (id, tenant_id, created_at, last_at, kind, action, outcome, actor,
                          agent_did, key_id, subject, detail, count, dedupe_key)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                ))
                .bind(&r.id)
                .bind(&r.tenant_id)
                .bind(r.created_at)
                .bind(r.last_at)
                .bind(&r.kind)
                .bind(&r.action)
                .bind(&r.outcome)
                .bind(&r.actor)
                .bind(&r.agent_did)
                .bind(&r.key_id)
                .bind(&r.subject)
                .bind(r.detail.to_string())
                .bind(r.count)
                .bind(&r.dedupe_key)
                .execute(&self.pool)
                .await
                .context("auth.tenant_audit insert")?;
                Ok(())
            }

            async fn list_audit(&self, tenant_id: &str, q: &AuditQuery) -> Result<Vec<AuditRecord>> {
                let (before_at, before_id) = match &q.before {
                    Some((at, id)) => (Some(*at), Some(id.as_str())),
                    None => (None, None),
                };
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.tenant_audit
                     WHERE tenant_id = ?
                       AND (? IS NULL OR kind = ?)
                       AND (? IS NULL OR agent_did = ?)
                       AND (? IS NULL OR outcome = ?)
                       AND (? IS NULL OR last_at >= ?)
                       AND (? IS NULL OR created_at < ? OR (created_at = ? AND id < ?))
                       AND (kind <> 'account' OR ? IS NULL OR actor = ? OR substr(actor, 1, length(?)) = ?)
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?",
                ))
                .bind(tenant_id)
                .bind(q.kind.as_deref())
                .bind(q.kind.as_deref())
                .bind(q.agent_did.as_deref())
                .bind(q.agent_did.as_deref())
                .bind(q.outcome.as_deref())
                .bind(q.outcome.as_deref())
                .bind(q.since)
                .bind(q.since)
                .bind(before_at)
                .bind(before_at)
                .bind(before_at)
                .bind(before_id)
                .bind(q.viewer.as_deref())
                .bind(q.viewer.as_ref().map(|v| format!("user:{v}")))
                .bind(q.viewer.as_ref().map(|v| format!("user:{v}/token:")))
                .bind(q.viewer.as_ref().map(|v| format!("user:{v}/token:")))
                .bind(q.limit)
                .fetch_all(&self.pool)
                .await
                .context("auth.tenant_audit list")?;
                Ok(rows.iter().map(map_audit).collect())
            }

            async fn count_audit(&self, tenant_id: &str, outcome: &str, since: f64) -> Result<i64> {
                use sqlx::Row;
                let row = sqlx::query(&$conv(
                    "SELECT CAST(COALESCE(SUM(count), 0) AS BIGINT) AS n FROM auth.tenant_audit
                     WHERE tenant_id = ? AND outcome = ? AND last_at >= ?",
                ))
                .bind(tenant_id)
                .bind(outcome)
                .bind(since)
                .fetch_one(&self.pool)
                .await
                .context("auth.tenant_audit count")?;
                Ok(row.try_get::<i64, _>("n")?)
            }

            async fn touch_last_seen(
                &self,
                tenant_id: &str,
                instance_id: &str,
                key_id: Option<&str>,
                now: f64,
            ) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.agent_last_seen (instance_id, tenant_id, last_seen_at, key_id)
                     VALUES (?, ?, ?, ?)
                     ON CONFLICT (instance_id) DO UPDATE
                         SET last_seen_at = excluded.last_seen_at, key_id = excluded.key_id",
                ))
                .bind(instance_id)
                .bind(tenant_id)
                .bind(now)
                .bind(key_id)
                .execute(&self.pool)
                .await
                .context("auth.agent_last_seen upsert")?;
                Ok(())
            }

            async fn last_seen(&self, tenant_id: &str) -> Result<Vec<LastSeen>> {
                use sqlx::Row;
                let rows = sqlx::query(&$conv(
                    "SELECT instance_id, last_seen_at, key_id FROM auth.agent_last_seen
                     WHERE tenant_id = ?",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.agent_last_seen list")?;
                Ok(rows
                    .iter()
                    .map(|r| LastSeen {
                        instance_id: r.get("instance_id"),
                        last_seen_at: r.get("last_seen_at"),
                        key_id: r.get("key_id"),
                    })
                    .collect())
            }

            async fn passkey_names(&self, user_id: &str) -> Result<Vec<(Vec<u8>, String)>> {
                use sqlx::Row;
                let rows = sqlx::query(&$conv(
                    "SELECT credential_id, name FROM auth.passkeys
                     WHERE user_id = ? AND name IS NOT NULL",
                ))
                .bind(user_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.passkeys names")?;
                Ok(rows
                    .iter()
                    .map(|r| (r.get("credential_id"), r.get("name")))
                    .collect())
            }

            async fn rename_passkey(
                &self,
                user_id: &str,
                credential_id: &[u8],
                name: &str,
            ) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.passkeys SET name = ? WHERE user_id = ? AND credential_id = ?",
                ))
                .bind(name)
                .bind(user_id)
                .bind(credential_id)
                .execute(&self.pool)
                .await
                .context("auth.passkeys rename")?;
                Ok(res.rows_affected() == 1)
            }

            async fn delete_passkey(&self, user_id: &str, credential_id: &[u8]) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.passkeys WHERE user_id = ? AND credential_id = ?",
                ))
                .bind(user_id)
                .bind(credential_id)
                .execute(&self.pool)
                .await
                .context("auth.passkeys delete")?;
                Ok(res.rows_affected() == 1)
            }
        }
    };
}

#[cfg(feature = "backend-postgres")]
mod pg {
    use super::*;

    pub(super) fn numbered(sql: &str) -> String {
        crate::store::numbered(sql)
    }

    console_store_impl!(
        PostgresConsoleStore,
        sqlx::PgPool,
        sqlx::postgres::PgRow,
        numbered
    );
}

#[cfg(feature = "backend-sqlite")]
mod sqlite {
    use super::*;

    pub(super) fn verbatim(sql: &str) -> String {
        sql.to_string()
    }

    console_store_impl!(
        SqliteConsoleStore,
        sqlx::SqlitePool,
        sqlx::sqlite::SqliteRow,
        verbatim
    );
}

#[cfg(feature = "backend-postgres")]
pub use pg::PostgresConsoleStore;
#[cfg(feature = "backend-sqlite")]
pub use sqlite::SqliteConsoleStore;
