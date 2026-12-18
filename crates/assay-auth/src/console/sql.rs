//! [`ConsoleStore`] over Postgres and SQLite. One SQL body serves both: the
//! queries use `?` placeholders that the Postgres impl renumbers.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;

use super::store::{
    AuditQuery, AuditRecord, ConsoleStore, GrantRequest, Group, LastSeen, PersonalToken,
    SessionMeta,
};

fn encode_scopes(v: &[String]) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string())
}

/// Filters shared by the audit list and its facet counts.
const AUDIT_FILTER: &str = "tenant_id = ?
       AND (? IS NULL OR kind = ?)
       AND (? IS NULL OR agent_did = ?)
       AND (? IS NULL OR outcome = ?)
       AND (? IS NULL OR source = ?)
       AND (? IS NULL OR last_at >= ?)
       AND (kind <> 'account' OR ? IS NULL OR actor = ? OR substr(actor, 1, length(?)) = ?)
       AND (? IS NULL OR actor LIKE ? ESCAPE '\\' OR action LIKE ? ESCAPE '\\'
            OR subject LIKE ? ESCAPE '\\' OR agent_did LIKE ? ESCAPE '\\')";

enum AuditParam {
    Text(Option<String>),
    Real(Option<f64>),
}

fn audit_params(tenant_id: &str, q: &AuditQuery) -> Vec<AuditParam> {
    use AuditParam::{Real, Text};
    let opt = |v: &Option<String>| Text(v.clone());
    let viewer_token = q.viewer.as_ref().map(|v| format!("user:{v}/token:"));
    let like = q.search.as_ref().map(|s| {
        let escaped = s
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        format!("%{escaped}%")
    });
    let mut out = vec![Text(Some(tenant_id.to_string()))];
    for v in [&q.kind, &q.agent_did, &q.outcome, &q.source] {
        out.extend([opt(v), opt(v)]);
    }
    out.extend([Real(q.since), Real(q.since)]);
    out.extend([
        opt(&q.viewer),
        Text(q.viewer.as_ref().map(|v| format!("user:{v}"))),
        Text(viewer_token.clone()),
        Text(viewer_token),
    ]);
    out.push(opt(&like));
    for _ in 0..4 {
        out.push(opt(&like));
    }
    out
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

        fn map_session_meta(row: &$row) -> SessionMeta {
            use sqlx::Row;
            SessionMeta {
                session_id: row.get("session_id"),
                user_id: row.get("user_id"),
                method: row.get("method"),
                device: row.get("device"),
                browser: row.get("browser"),
                created_at: row.get("created_at"),
            }
        }

        pub(crate) fn map_audit(row: &$row) -> AuditRecord {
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
                source: row
                    .get::<Option<String>, _>("source")
                    .unwrap_or_else(|| "system".to_string()),
                seq: row.get("seq"),
                prev_hash: row.get("prev_hash"),
                hash: row.get("hash"),
                delegation: row
                    .get::<Option<String>, _>("delegation")
                    .and_then(|d| serde_json::from_str(&d).ok()),
                commit: crate::console::store::Commitments {
                    actor_salt: row.try_get("actor_salt").ok().flatten(),
                    actor_digest: row.try_get("actor_digest").ok().flatten(),
                    subject_salt: row.try_get("subject_salt").ok().flatten(),
                    subject_digest: row.try_get("subject_digest").ok().flatten(),
                    delegation_salt: row.try_get("delegation_salt").ok().flatten(),
                    delegation_digest: row.try_get("delegation_digest").ok().flatten(),
                    redacted: row.try_get::<Option<bool>, _>("redacted").ok().flatten().unwrap_or(false),
                },
            }
        }

        #[async_trait]
        impl ConsoleStore for $name {
            fn perm(&self) -> Option<&dyn crate::console::perm_store::PermStore> {
                Some(self)
            }

            fn orgs(&self) -> Option<&dyn crate::console::orgs::OrgStore> {
                Some(self)
            }

            fn org_screens(&self) -> Option<&dyn crate::console::orgs::screens::OrgScreensStore> {
                Some(self)
            }

            fn sign_in(&self) -> Option<&dyn crate::console::signin::SignInStore> {
                Some(self)
            }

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

            async fn list_audit(&self, tenant_id: &str, q: &AuditQuery) -> Result<Vec<AuditRecord>> {
                let (before_at, before_id) = match &q.before {
                    Some((at, id)) => (Some(*at), Some(id.as_str())),
                    None => (None, None),
                };
                let sql = $conv(&format!(
                    "SELECT * FROM auth.tenant_audit WHERE {AUDIT_FILTER}
                       AND (? IS NULL OR created_at < ? OR (created_at = ? AND id < ?))
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?"
                ));
                let mut query = sqlx::query(&sql);
                for p in audit_params(tenant_id, q) {
                    query = match p {
                        AuditParam::Text(v) => query.bind(v),
                        AuditParam::Real(v) => query.bind(v),
                    };
                }
                let rows = query
                    .bind(before_at)
                    .bind(before_at)
                    .bind(before_at)
                    .bind(before_id)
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

            async fn audit_facets(
                &self,
                tenant_id: &str,
                q: &AuditQuery,
            ) -> Result<Vec<(String, String, String, i64)>> {
                use sqlx::Row;
                let sql = $conv(&format!(
                    "SELECT kind, outcome, COALESCE(source, 'system') AS source,
                            CAST(COALESCE(SUM(count), 0) AS BIGINT) AS n
                     FROM auth.tenant_audit WHERE {AUDIT_FILTER}
                     GROUP BY kind, outcome, COALESCE(source, 'system')"
                ));
                let mut query = sqlx::query(&sql);
                for p in audit_params(tenant_id, q) {
                    query = match p {
                        AuditParam::Text(v) => query.bind(v),
                        AuditParam::Real(v) => query.bind(v),
                    };
                }
                let rows = query
                    .fetch_all(&self.pool)
                    .await
                    .context("auth.tenant_audit facets")?;
                rows.iter()
                    .map(|r| Ok((r.try_get("kind")?, r.try_get("outcome")?, r.try_get("source")?, r.try_get("n")?)))
                    .collect()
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

            async fn set_request_block(
                &self,
                tenant_id: &str,
                blocked: &str,
                block: bool,
                now: f64,
            ) -> Result<()> {
                let sql = if block {
                    "INSERT INTO auth.grant_request_blocks (tenant_id, blocked_tenant, created_at)
                     VALUES (?, ?, ?) ON CONFLICT (tenant_id, blocked_tenant) DO NOTHING"
                } else {
                    "DELETE FROM auth.grant_request_blocks
                     WHERE tenant_id = ? AND blocked_tenant = ? AND ? IS NOT NULL"
                };
                sqlx::query(&$conv(sql))
                    .bind(tenant_id)
                    .bind(blocked)
                    .bind(now)
                    .execute(&self.pool)
                    .await
                    .context("auth.grant_request_blocks write")?;
                Ok(())
            }

            async fn request_blocked(&self, tenant_id: &str, from: &str) -> Result<bool> {
                let row = sqlx::query(&$conv(
                    "SELECT 1 FROM auth.grant_request_blocks
                     WHERE tenant_id = ? AND blocked_tenant = ?",
                ))
                .bind(tenant_id)
                .bind(from)
                .fetch_optional(&self.pool)
                .await
                .context("auth.grant_request_blocks read")?;
                Ok(row.is_some())
            }

            async fn passkey_last_used(&self, user_id: &str) -> Result<Vec<(Vec<u8>, f64)>> {
                use sqlx::Row;
                let rows = sqlx::query(&$conv(
                    "SELECT credential_id, last_used_at FROM auth.passkeys
                     WHERE user_id = ? AND last_used_at IS NOT NULL",
                ))
                .bind(user_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.passkeys last used")?;
                Ok(rows.iter().map(|r| (r.get("credential_id"), r.get("last_used_at"))).collect())
            }

            async fn put_session_meta(&self, m: &SessionMeta) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.session_meta
                         (session_id, user_id, method, device, browser, created_at)
                     VALUES (?, ?, ?, ?, ?, ?)
                     ON CONFLICT (session_id) DO NOTHING",
                ))
                .bind(&m.session_id)
                .bind(&m.user_id)
                .bind(&m.method)
                .bind(&m.device)
                .bind(&m.browser)
                .bind(m.created_at)
                .execute(&self.pool)
                .await
                .context("auth.session_meta insert")?;
                Ok(())
            }

            async fn session_meta(&self, user_id: &str) -> Result<Vec<SessionMeta>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.session_meta WHERE user_id = ?
                     ORDER BY created_at DESC LIMIT 200",
                ))
                .bind(user_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.session_meta list")?;
                Ok(rows.iter().map(map_session_meta).collect())
            }

            async fn member_sign_ins(&self, tenant_id: &str) -> Result<Vec<SessionMeta>> {
                let rows = sqlx::query(&$conv(
                    "SELECT s.* FROM auth.session_meta s
                     JOIN auth.tenant_members m ON m.user_id = s.user_id
                     WHERE m.tenant_id = ?
                       AND s.created_at = (SELECT MAX(x.created_at) FROM auth.session_meta x
                                           WHERE x.user_id = s.user_id)",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.session_meta members")?;
                Ok(rows.iter().map(map_session_meta).collect())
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
pub(crate) mod pg {
    use super::*;

    pub(crate) fn numbered(sql: &str) -> String {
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
pub(crate) mod sqlite {
    use super::*;

    pub(crate) fn verbatim(sql: &str) -> String {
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
