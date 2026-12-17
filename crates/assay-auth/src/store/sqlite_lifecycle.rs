//! SQLite implementation of [`AgentLifecycleStore`].

use anyhow::{Context, Result};
use sqlx::{Row, SqliteConnection};

use super::lifecycle::{
    AgentEvent, AgentKey, AgentLifecycleStore, AgentProfile, EventQuery, INITIAL_KEY_ID,
    KEY_ACTIVE, KEY_REVOKED, KeyChange, KeyChangeOutcome, ProfileUpdate, ReenrolCode, RevokeKeys,
    mint_key_id,
};
use super::sqlite::SqliteAgentIdentityStore;
use super::types::{AgentInstance, CUSTODY_CLIENT, CUSTODY_ENGINE};
use crate::agent_lifecycle::profile::KIND_SERVICE;

const KEY_COLUMNS: &str =
    "instance_id, key_id, tenant_id, public_key, runtime, status, created_at, revoked_at";

fn map_key(row: sqlx::sqlite::SqliteRow) -> AgentKey {
    AgentKey {
        instance_id: row.get("instance_id"),
        key_id: row.get("key_id"),
        tenant_id: row.get("tenant_id"),
        public_key: row.get("public_key"),
        runtime: row.get("runtime"),
        status: row.get("status"),
        created_at: row.get("created_at"),
        revoked_at: row.get("revoked_at"),
    }
}

const PROFILE_COLUMNS: &str = "instance_id, tenant_id, runtime, transport, description, kind, model_backends, service_endpoints, updated_at";

fn map_profile(row: sqlx::sqlite::SqliteRow) -> AgentProfile {
    let backends: String = row.get("model_backends");
    let endpoints: String = row.get("service_endpoints");
    AgentProfile {
        instance_id: row.get("instance_id"),
        tenant_id: row.get("tenant_id"),
        runtime: row.get("runtime"),
        transport: row.get("transport"),
        description: row.get("description"),
        kind: row.get("kind"),
        model_backends: serde_json::from_str(&backends).unwrap_or_default(),
        service_endpoints: serde_json::from_str(&endpoints).unwrap_or_default(),
        updated_at: row.get("updated_at"),
    }
}

fn json_list<T: serde::Serialize>(list: Option<&[T]>) -> Option<String> {
    list.map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string()))
}

async fn insert_key(conn: &mut SqliteConnection, key: &AgentKey) -> Result<()> {
    sqlx::query(
        "INSERT INTO auth.agent_keys
             (instance_id, key_id, tenant_id, public_key, runtime, status, created_at, revoked_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&key.instance_id)
    .bind(&key.key_id)
    .bind(&key.tenant_id)
    .bind(&key.public_key)
    .bind(&key.runtime)
    .bind(&key.status)
    .bind(key.created_at)
    .bind(key.revoked_at)
    .execute(&mut *conn)
    .await
    .context("auth.agent_keys insert")?;
    Ok(())
}

/// The instance's first key, written with the instance row.
pub(super) async fn insert_initial_key(
    conn: &mut SqliteConnection,
    inst: &AgentInstance,
) -> Result<()> {
    if inst.custody != CUSTODY_CLIENT {
        return Ok(());
    }
    insert_key(
        conn,
        &AgentKey {
            instance_id: inst.id.clone(),
            key_id: INITIAL_KEY_ID.to_string(),
            tenant_id: inst.tenant_id.clone(),
            public_key: inst.public_key.clone(),
            runtime: None,
            status: KEY_ACTIVE.to_string(),
            created_at: inst.created_at,
            revoked_at: None,
        },
    )
    .await
}

/// Void the instance's unused re-enrol codes. Every owner key replacement,
/// key revocation and status change runs this in its own transaction, so a
/// code issued before the change cannot undo it.
pub(super) async fn void_codes_in(
    conn: &mut SqliteConnection,
    instance_id: &str,
    now: f64,
) -> Result<u64> {
    let res = sqlx::query(
        "UPDATE auth.agent_reenrol_codes SET used_at = ? WHERE instance_id = ? AND used_at IS NULL",
    )
    .bind(now)
    .bind(instance_id)
    .execute(&mut *conn)
    .await
    .context("auth.agent_reenrol_codes void")?;
    Ok(res.rows_affected())
}

/// Owner-set key: every active key is revoked and `public_key` becomes the
/// only active one.
pub(super) async fn replace_all_keys(
    conn: &mut SqliteConnection,
    tenant_id: &str,
    instance_id: &str,
    public_key: &str,
    now: f64,
) -> Result<()> {
    sqlx::query(
        "UPDATE auth.agent_keys SET status = ?, revoked_at = ?
         WHERE instance_id = ? AND status = ?",
    )
    .bind(KEY_REVOKED)
    .bind(now)
    .bind(instance_id)
    .bind(KEY_ACTIVE)
    .execute(&mut *conn)
    .await
    .context("auth.agent_keys revoke all")?;
    insert_key(
        conn,
        &AgentKey {
            instance_id: instance_id.to_string(),
            key_id: mint_key_id(),
            tenant_id: tenant_id.to_string(),
            public_key: public_key.to_string(),
            runtime: None,
            status: KEY_ACTIVE.to_string(),
            created_at: now,
            revoked_at: None,
        },
    )
    .await
}

/// Point the instance's legacy `public_key` column at its newest active
/// key and drop the card signature made with the old one.
async fn refresh_mirror(conn: &mut SqliteConnection, instance_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE auth.agent_instances
         SET public_key = COALESCE((SELECT public_key FROM auth.agent_keys
                                    WHERE instance_id = ? AND status = ?
                                    ORDER BY created_at DESC LIMIT 1), public_key),
             card_signature = NULL, card_statement = NULL
         WHERE id = ?",
    )
    .bind(instance_id)
    .bind(KEY_ACTIVE)
    .bind(instance_id)
    .execute(&mut *conn)
    .await
    .context("auth.agent_instances refresh key mirror")?;
    Ok(())
}

async fn key_change_in(
    conn: &mut SqliteConnection,
    change: &KeyChange,
) -> Result<KeyChangeOutcome> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT status, custody FROM auth.agent_instances WHERE tenant_id = ? AND id = ?",
    )
    .bind(&change.tenant_id)
    .bind(&change.instance_id)
    .fetch_optional(&mut *conn)
    .await
    .context("auth.agent_instances status")?;
    match row {
        Some((status, _)) if status != "active" => return Ok(KeyChangeOutcome::InstanceNotActive),
        None => return Ok(KeyChangeOutcome::InstanceNotActive),
        Some((_, custody)) if custody != CUSTODY_CLIENT => {
            return Ok(KeyChangeOutcome::EngineCustody);
        }
        Some(_) => {}
    }
    if let Some((code_hash, now)) = &change.consume_code {
        let used = sqlx::query(
            "UPDATE auth.agent_reenrol_codes SET used_at = ?
             WHERE code_hash = ? AND instance_id = ? AND used_at IS NULL AND expires_at > ?",
        )
        .bind(now)
        .bind(code_hash)
        .bind(&change.instance_id)
        .bind(now)
        .execute(&mut *conn)
        .await
        .context("auth.agent_reenrol_codes consume")?;
        if used.rows_affected() != 1 {
            return Ok(KeyChangeOutcome::CodeRejected);
        }
    }
    let revoke_sql = "UPDATE auth.agent_keys SET status = ?, revoked_at = ?
                      WHERE instance_id = ? AND status = ?";
    match &change.revoke {
        RevokeKeys::One(key_id) => {
            let res = sqlx::query(&format!("{revoke_sql} AND key_id = ?"))
                .bind(KEY_REVOKED)
                .bind(change.now)
                .bind(&change.instance_id)
                .bind(KEY_ACTIVE)
                .bind(key_id)
                .execute(&mut *conn)
                .await
                .context("auth.agent_keys revoke one")?;
            if res.rows_affected() != 1 {
                return Ok(KeyChangeOutcome::KeyNotActive);
            }
        }
        RevokeKeys::AllActive => {
            sqlx::query(revoke_sql)
                .bind(KEY_REVOKED)
                .bind(change.now)
                .bind(&change.instance_id)
                .bind(KEY_ACTIVE)
                .execute(&mut *conn)
                .await
                .context("auth.agent_keys revoke all")?;
        }
        RevokeKeys::None => {}
    }
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth.agent_keys WHERE instance_id = ? AND status = ?",
    )
    .bind(&change.instance_id)
    .bind(KEY_ACTIVE)
    .fetch_one(&mut *conn)
    .await
    .context("auth.agent_keys count")?;
    if active as usize >= change.max_active {
        return Ok(KeyChangeOutcome::TooManyKeys);
    }
    insert_key(conn, &change.new_key).await?;
    refresh_mirror(conn, &change.instance_id).await?;
    Ok(KeyChangeOutcome::Applied)
}

async fn insert_event(conn: &mut SqliteConnection, e: &AgentEvent) -> Result<()> {
    sqlx::query(
        "INSERT INTO auth.agent_identity_events
             (id, tenant_id, instance_id, did, event, actor, detail, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&e.id)
    .bind(&e.tenant_id)
    .bind(&e.instance_id)
    .bind(&e.did)
    .bind(&e.event)
    .bind(&e.actor)
    .bind(e.detail.to_string())
    .bind(e.created_at)
    .execute(&mut *conn)
    .await
    .context("auth.agent_identity_events insert")?;
    let (kind, key_id) = crate::store::lifecycle::audit_shape(e);
    sqlx::query(
        "INSERT INTO auth.tenant_audit
             (id, tenant_id, created_at, last_at, kind, action, outcome, actor,
              agent_did, key_id, detail, count)
         VALUES (?, ?, ?, ?, ?, ?, 'ok', ?, ?, ?, ?, 1)",
    )
    .bind(&e.id)
    .bind(&e.tenant_id)
    .bind(e.created_at)
    .bind(e.created_at)
    .bind(kind)
    .bind(&e.event)
    .bind(&e.actor)
    .bind(&e.did)
    .bind(key_id)
    .bind(e.detail.to_string())
    .execute(&mut *conn)
    .await
    .context("auth.tenant_audit mirror")?;
    Ok(())
}

async fn transfer_in(conn: &mut SqliteConnection, e: &AgentEvent) -> Result<bool> {
    let eligible: Option<String> = sqlx::query_scalar(
        "SELECT i.id FROM auth.agent_instances i
         WHERE i.tenant_id = ? AND i.id = ? AND i.status = 'active' AND i.custody = ?
           AND NOT EXISTS (SELECT 1 FROM auth.agent_profiles p
                           WHERE p.instance_id = i.id AND p.kind = ?)",
    )
    .bind(&e.tenant_id)
    .bind(&e.instance_id)
    .bind(CUSTODY_CLIENT)
    .bind(KIND_SERVICE)
    .fetch_optional(&mut *conn)
    .await
    .context("auth.agent_instances custody lock")?;
    if eligible.is_none() {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE auth.agent_keys SET status = ?, revoked_at = ?
         WHERE instance_id = ? AND status = ?",
    )
    .bind(KEY_REVOKED)
    .bind(e.created_at)
    .bind(&e.instance_id)
    .bind(KEY_ACTIVE)
    .execute(&mut *conn)
    .await
    .context("auth.agent_keys revoke all")?;
    void_codes_in(conn, &e.instance_id, e.created_at).await?;
    sqlx::query("UPDATE auth.agent_instances SET custody = ? WHERE id = ?")
        .bind(CUSTODY_ENGINE)
        .bind(&e.instance_id)
        .execute(&mut *conn)
        .await
        .context("auth.agent_instances custody")?;
    refresh_mirror(conn, &e.instance_id).await?;
    insert_event(conn, e).await?;
    Ok(true)
}

#[async_trait::async_trait]
impl AgentLifecycleStore for SqliteAgentIdentityStore {
    async fn get_profile(&self, instance_id: &str) -> Result<Option<AgentProfile>> {
        let row = sqlx::query(&format!(
            "SELECT {PROFILE_COLUMNS} FROM auth.agent_profiles WHERE instance_id = ?"
        ))
        .bind(instance_id)
        .fetch_optional(self.pool())
        .await
        .context("auth.agent_profiles select")?;
        Ok(row.map(map_profile))
    }

    async fn list_profiles(&self, tenant_id: &str) -> Result<Vec<AgentProfile>> {
        let rows = sqlx::query(&format!(
            "SELECT {PROFILE_COLUMNS} FROM auth.agent_profiles WHERE tenant_id = ?"
        ))
        .bind(tenant_id)
        .fetch_all(self.pool())
        .await
        .context("auth.agent_profiles list")?;
        Ok(rows.into_iter().map(map_profile).collect())
    }

    async fn patch_profile(
        &self,
        instance_id: &str,
        tenant_id: &str,
        u: &ProfileUpdate,
        now: f64,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth.agent_profiles
                 (instance_id, tenant_id, runtime, transport, description, kind,
                  model_backends, service_endpoints, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, COALESCE(?7, '[]'), COALESCE(?8, '[]'), ?9)
             ON CONFLICT (instance_id) DO UPDATE SET
                 runtime = CASE WHEN ?10 THEN excluded.runtime ELSE runtime END,
                 transport = CASE WHEN ?11 THEN excluded.transport ELSE transport END,
                 description = CASE WHEN ?12 THEN excluded.description ELSE description END,
                 kind = CASE WHEN ?13 THEN excluded.kind ELSE kind END,
                 model_backends = CASE WHEN ?14 THEN excluded.model_backends ELSE model_backends END,
                 service_endpoints = CASE WHEN ?15 THEN excluded.service_endpoints ELSE service_endpoints END,
                 updated_at = excluded.updated_at",
        )
        .bind(instance_id)
        .bind(tenant_id)
        .bind(&u.runtime)
        .bind(&u.transport)
        .bind(u.description.clone().flatten())
        .bind(&u.kind)
        .bind(json_list(u.model_backends.as_deref()))
        .bind(json_list(u.service_endpoints.as_deref()))
        .bind(now)
        .bind(u.runtime.is_some())
        .bind(u.transport.is_some())
        .bind(u.description.is_some())
        .bind(u.kind.is_some())
        .bind(u.model_backends.is_some())
        .bind(u.service_endpoints.is_some())
        .execute(self.pool())
        .await
        .context("auth.agent_profiles patch")?;
        Ok(())
    }

    async fn list_keys(&self, instance_id: &str) -> Result<Vec<AgentKey>> {
        let rows = sqlx::query(&format!(
            "SELECT {KEY_COLUMNS} FROM auth.agent_keys WHERE instance_id = ? ORDER BY created_at"
        ))
        .bind(instance_id)
        .fetch_all(self.pool())
        .await
        .context("auth.agent_keys list")?;
        Ok(rows.into_iter().map(map_key).collect())
    }

    async fn list_tenant_keys(&self, tenant_id: &str) -> Result<Vec<AgentKey>> {
        let rows = sqlx::query(&format!(
            "SELECT {KEY_COLUMNS} FROM auth.agent_keys WHERE tenant_id = ? ORDER BY created_at"
        ))
        .bind(tenant_id)
        .fetch_all(self.pool())
        .await
        .context("auth.agent_keys list tenant")?;
        Ok(rows.into_iter().map(map_key).collect())
    }

    async fn apply_key_change(&self, change: &KeyChange) -> Result<KeyChangeOutcome> {
        let mut tx = self.pool().begin().await.context("begin key change")?;
        let outcome = key_change_in(&mut tx, change).await?;
        if outcome == KeyChangeOutcome::Applied {
            tx.commit().await.context("commit key change")?;
        } else {
            tx.rollback().await.context("rollback key change")?;
        }
        Ok(outcome)
    }

    async fn revoke_key(
        &self,
        tenant_id: &str,
        instance_id: &str,
        key_id: &str,
        now: f64,
    ) -> Result<bool> {
        let mut tx = self.pool().begin().await.context("begin key revoke")?;
        // Instance first, then keys: the same order as every key change.
        let owned: Option<String> = sqlx::query_scalar(
            "SELECT id FROM auth.agent_instances WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(instance_id)
        .fetch_optional(&mut *tx)
        .await
        .context("auth.agent_instances lock")?;
        if owned.is_none() {
            return Ok(false);
        }
        let res = sqlx::query(
            "UPDATE auth.agent_keys SET status = ?, revoked_at = ?
             WHERE tenant_id = ? AND instance_id = ? AND key_id = ? AND status = ?",
        )
        .bind(KEY_REVOKED)
        .bind(now)
        .bind(tenant_id)
        .bind(instance_id)
        .bind(key_id)
        .bind(KEY_ACTIVE)
        .execute(&mut *tx)
        .await
        .context("auth.agent_keys revoke")?;
        if res.rows_affected() != 1 {
            return Ok(false);
        }
        void_codes_in(&mut tx, instance_id, now).await?;
        refresh_mirror(&mut tx, instance_id).await?;
        tx.commit().await.context("commit key revoke")?;
        Ok(true)
    }

    async fn create_reenrol_code(&self, code: &ReenrolCode) -> Result<()> {
        let mut tx = self.pool().begin().await.context("begin reenrol code")?;
        sqlx::query(
            "UPDATE auth.agent_reenrol_codes SET used_at = ?
             WHERE instance_id = ? AND used_at IS NULL",
        )
        .bind(code.created_at)
        .bind(&code.instance_id)
        .execute(&mut *tx)
        .await
        .context("auth.agent_reenrol_codes void")?;
        sqlx::query(
            "INSERT INTO auth.agent_reenrol_codes
                 (code_hash, instance_id, tenant_id, runtime, keep_existing_keys, created_at, expires_at, used_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&code.code_hash)
        .bind(&code.instance_id)
        .bind(&code.tenant_id)
        .bind(&code.runtime)
        .bind(code.keep_existing_keys)
        .bind(code.created_at)
        .bind(code.expires_at)
        .bind(code.used_at)
        .execute(&mut *tx)
        .await
        .context("auth.agent_reenrol_codes insert")?;
        tx.commit().await.context("commit reenrol code")?;
        Ok(())
    }

    async fn void_reenrol_codes(
        &self,
        tenant_id: &str,
        instance_id: &str,
        now: f64,
    ) -> Result<u64> {
        let res = sqlx::query(
            "UPDATE auth.agent_reenrol_codes SET used_at = ?
             WHERE tenant_id = ? AND instance_id = ? AND used_at IS NULL",
        )
        .bind(now)
        .bind(tenant_id)
        .bind(instance_id)
        .execute(self.pool())
        .await
        .context("auth.agent_reenrol_codes void")?;
        Ok(res.rows_affected())
    }

    async fn subscription_approved(
        &self,
        service_did: &str,
        subscriber_tenant_id: &str,
    ) -> Result<bool> {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM auth.subscriptions
             WHERE service_did = ? AND subscriber_tenant_id = ? AND status = 'active' AND approved = 1",
        )
        .bind(service_did)
        .bind(subscriber_tenant_id)
        .fetch_one(self.pool())
        .await
        .context("auth.subscriptions approved")?;
        Ok(n > 0)
    }

    async fn set_subscription_approval(
        &self,
        service_tenant_id: &str,
        subscription_id: &str,
        approved: bool,
        now: f64,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE auth.subscriptions SET approved = ?, updated_at = ?
             WHERE id = ? AND service_tenant_id = ? AND status = 'active'",
        )
        .bind(approved)
        .bind(now)
        .bind(subscription_id)
        .bind(service_tenant_id)
        .execute(self.pool())
        .await
        .context("auth.subscriptions approve")?;
        Ok(res.rows_affected() == 1)
    }

    async fn get_reenrol_code(&self, code_hash: &str) -> Result<Option<ReenrolCode>> {
        let row = sqlx::query(
            "SELECT code_hash, instance_id, tenant_id, runtime, keep_existing_keys, created_at, expires_at, used_at
             FROM auth.agent_reenrol_codes WHERE code_hash = ?",
        )
        .bind(code_hash)
        .fetch_optional(self.pool())
        .await
        .context("auth.agent_reenrol_codes select")?;
        Ok(row.map(|row| ReenrolCode {
            code_hash: row.get("code_hash"),
            instance_id: row.get("instance_id"),
            tenant_id: row.get("tenant_id"),
            runtime: row.get("runtime"),
            keep_existing_keys: row.get("keep_existing_keys"),
            created_at: row.get("created_at"),
            expires_at: row.get("expires_at"),
            used_at: row.get("used_at"),
        }))
    }

    async fn record_event(&self, e: &AgentEvent) -> Result<()> {
        let mut tx = self.pool().begin().await.context("begin event")?;
        insert_event(&mut tx, e).await?;
        tx.commit().await.context("commit event")
    }

    async fn transfer_to_engine_custody(&self, e: &AgentEvent) -> Result<bool> {
        let mut tx = self
            .pool()
            .begin()
            .await
            .context("begin custody transfer")?;
        if !transfer_in(&mut tx, e).await? {
            tx.rollback().await.context("rollback custody transfer")?;
            return Ok(false);
        }
        tx.commit().await.context("commit custody transfer")?;
        Ok(true)
    }

    async fn list_events(
        &self,
        tenant_id: &str,
        instance_id: &str,
        q: &EventQuery,
    ) -> Result<Vec<AgentEvent>> {
        let rows = sqlx::query(
            "SELECT id, tenant_id, instance_id, did, event, actor, detail, created_at
             FROM auth.agent_identity_events
             WHERE tenant_id = ?1 AND instance_id = ?2
               AND (?3 IS NULL OR event = ?3)
               AND (?4 IS NULL OR (created_at, id) < (
                   SELECT created_at, id FROM auth.agent_identity_events
                   WHERE id = ?4 AND tenant_id = ?1 AND instance_id = ?2))
             ORDER BY created_at DESC, id DESC LIMIT ?5",
        )
        .bind(tenant_id)
        .bind(instance_id)
        .bind(&q.event)
        .bind(&q.before)
        .bind(q.limit)
        .fetch_all(self.pool())
        .await
        .context("auth.agent_identity_events list")?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let detail: String = row.get("detail");
                AgentEvent {
                    id: row.get("id"),
                    tenant_id: row.get("tenant_id"),
                    instance_id: row.get("instance_id"),
                    did: row.get("did"),
                    event: row.get("event"),
                    actor: row.get("actor"),
                    detail: serde_json::from_str(&detail).unwrap_or(serde_json::Value::Null),
                    created_at: row.get("created_at"),
                }
            })
            .collect())
    }
}
