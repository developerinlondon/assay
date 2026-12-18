//! Postgres implementation of [`AgentLifecycleStore`].

use anyhow::{Context, Result};
use sqlx::{PgConnection, Row};

use super::lifecycle::{
    AgentEvent, AgentKey, AgentLifecycleStore, AgentProfile, EventQuery, INITIAL_KEY_ID,
    KEY_ACTIVE, KEY_REVOKED, KeyChange, KeyChangeOutcome, ProfileUpdate, ReenrolCode, RevokeKeys,
    mint_key_id,
};
use super::postgres::PostgresAgentIdentityStore;
use super::types::{AgentInstance, CUSTODY_CLIENT, CUSTODY_ENGINE};
use crate::agent_lifecycle::profile::KIND_SERVICE;

const KEY_COLUMNS: &str =
    "instance_id, key_id, tenant_id, public_key, runtime, status, created_at, revoked_at, added_by";
const PROFILE_COLUMNS: &str = "instance_id, tenant_id, runtime, transport, description, kind, model_backends, service_endpoints, persona_public, persona_private, icon, icon_type, updated_at";

fn map_key(row: sqlx::postgres::PgRow) -> AgentKey {
    AgentKey {
        instance_id: row.get("instance_id"),
        key_id: row.get("key_id"),
        tenant_id: row.get("tenant_id"),
        public_key: row.get("public_key"),
        runtime: row.get("runtime"),
        status: row.get("status"),
        created_at: row.get("created_at"),
        revoked_at: row.get("revoked_at"),
        added_by: row.get("added_by"),
    }
}

fn map_profile(row: sqlx::postgres::PgRow) -> AgentProfile {
    let backends: serde_json::Value = row.get("model_backends");
    let endpoints: serde_json::Value = row.get("service_endpoints");
    let persona_public: serde_json::Value = row.get("persona_public");
    let persona_private: serde_json::Value = row.get("persona_private");
    AgentProfile {
        instance_id: row.get("instance_id"),
        tenant_id: row.get("tenant_id"),
        runtime: row.get("runtime"),
        transport: row.get("transport"),
        description: row.get("description"),
        kind: row.get("kind"),
        model_backends: serde_json::from_value(backends).unwrap_or_default(),
        service_endpoints: serde_json::from_value(endpoints).unwrap_or_default(),
        persona_public: serde_json::from_value(persona_public).unwrap_or_default(),
        persona_private: serde_json::from_value(persona_private).unwrap_or_default(),
        icon: super::lifecycle::icon_of(row.get("icon"), row.get("icon_type")),
        updated_at: row.get("updated_at"),
    }
}

async fn insert_key(conn: &mut PgConnection, key: &AgentKey) -> Result<()> {
    sqlx::query(&format!(
        "INSERT INTO auth.agent_keys ({KEY_COLUMNS}) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"
    ))
    .bind(&key.instance_id)
    .bind(&key.key_id)
    .bind(&key.tenant_id)
    .bind(&key.public_key)
    .bind(&key.runtime)
    .bind(&key.status)
    .bind(key.created_at)
    .bind(key.revoked_at)
    .bind(&key.added_by)
    .execute(&mut *conn)
    .await
    .context("auth.agent_keys insert")?;
    Ok(())
}

/// The instance's first key, written with the instance row.
pub(super) async fn insert_initial_key(
    conn: &mut PgConnection,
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
            added_by: inst.enrolled_by.clone(),
        },
    )
    .await
}

const INSERT_INSTANCE: &str = "INSERT INTO auth.agent_instances
         (id, blueprint_id, tenant_id, slug, display_name, did, public_key, status, created_at,
          custody, enrolled_by)
     SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?";
const INSERT_CODE: &str = "INSERT INTO auth.agent_reenrol_codes
         (code_hash, instance_id, tenant_id, runtime, keep_existing_keys, created_at, expires_at,
          used_at, issued_by)
     SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?";

fn epoch_sql(sql: &str, epoch: Option<i64>) -> String {
    match epoch {
        Some(_) => super::epoch::guarded(sql, super::numbered),
        None => super::numbered(sql),
    }
}

/// The instance and its first key; with an epoch, only while the
/// enroller's `auth_epoch` is still that one.
pub(super) async fn insert_instance(
    pool: &sqlx::PgPool,
    inst: &AgentInstance,
    epoch: Option<i64>,
) -> Result<bool> {
    let sql = epoch_sql(INSERT_INSTANCE, epoch);
    let mut q = sqlx::query(&sql)
        .bind(&inst.id)
        .bind(&inst.blueprint_id)
        .bind(&inst.tenant_id)
        .bind(&inst.slug)
        .bind(&inst.display_name)
        .bind(&inst.did)
        .bind(&inst.public_key)
        .bind(&inst.status)
        .bind(inst.created_at)
        .bind(&inst.custody)
        .bind(&inst.enrolled_by);
    if let Some(epoch) = epoch {
        let enroller = inst
            .enrolled_by
            .as_deref()
            .context("an epoch-bound instance names its enroller")?;
        q = q.bind(enroller).bind(epoch);
    }
    let mut tx = pool.begin().await.context("begin instance insert")?;
    let done = q
        .execute(&mut *tx)
        .await
        .context("auth.agent_instances insert")?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    insert_initial_key(&mut tx, inst).await?;
    tx.commit().await.context("commit instance insert")?;
    Ok(true)
}

/// Store a code, voiding the instance's earlier unused ones; with an
/// epoch, only while the issuer's `auth_epoch` is still that one.
async fn insert_reenrol_code(
    pool: &sqlx::PgPool,
    code: &ReenrolCode,
    epoch: Option<i64>,
) -> Result<bool> {
    let mut tx = pool.begin().await.context("begin reenrol code")?;
    // A founder has no member row to lock, so wait out any role change in
    // flight on the lock it holds; taken first, as role changes take it
    // before they void codes.
    if epoch.is_some() {
        sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtext('tenant_members:' || $1))")
            .bind(&code.tenant_id)
            .execute(&mut *tx)
            .await
            .context("lock tenant members")?;
    }
    sqlx::query(&epoch_sql(
        "UPDATE auth.agent_reenrol_codes SET used_at = ? WHERE instance_id = ? AND used_at IS NULL",
        None,
    ))
    .bind(code.created_at)
    .bind(&code.instance_id)
    .execute(&mut *tx)
    .await
    .context("auth.agent_reenrol_codes void")?;
    let sql = match epoch {
        Some(_) => super::epoch::guarded(
            &format!("{INSERT_CODE}{}", super::lifecycle::ISSUER_HOLDS),
            super::numbered,
        ),
        None => epoch_sql(INSERT_CODE, None),
    };
    let mut q = sqlx::query(&sql)
        .bind(&code.code_hash)
        .bind(&code.instance_id)
        .bind(&code.tenant_id)
        .bind(&code.runtime)
        .bind(code.keep_existing_keys)
        .bind(code.created_at)
        .bind(code.expires_at)
        .bind(code.used_at)
        .bind(&code.issued_by);
    if let Some(epoch) = epoch {
        let issuer = code
            .issued_by
            .as_deref()
            .context("an epoch-bound code names its issuer")?;
        q = q
            .bind(&code.tenant_id)
            .bind(issuer)
            .bind(&code.tenant_id)
            .bind(issuer)
            .bind(issuer)
            .bind(epoch);
    }
    let done = q
        .execute(&mut *tx)
        .await
        .context("auth.agent_reenrol_codes insert")?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    tx.commit().await.context("commit reenrol code")?;
    Ok(true)
}

/// Void the instance's unused re-enrol codes. Every owner key replacement,
/// key revocation and status change runs this in its own transaction, so a
/// code issued before the change cannot undo it.
pub(super) async fn void_codes_in(
    conn: &mut PgConnection,
    instance_id: &str,
    now: f64,
) -> Result<u64> {
    let res = sqlx::query(
        "UPDATE auth.agent_reenrol_codes SET used_at = $1 WHERE instance_id = $2 AND used_at IS NULL",
    )
    .bind(now)
    .bind(instance_id)
    .execute(&mut *conn)
    .await
    .context("auth.agent_reenrol_codes void")?;
    Ok(res.rows_affected())
}

fn json_list<T: serde::Serialize>(list: Option<&[T]>) -> Option<serde_json::Value> {
    list.map(|v| serde_json::to_value(v).unwrap_or_else(|_| serde_json::json!([])))
}

/// Owner-set key: every active key is revoked and `public_key`, added by
/// `added_by`, becomes the only active one.
pub(super) async fn replace_all_keys(
    conn: &mut PgConnection,
    tenant_id: &str,
    instance_id: &str,
    public_key: &str,
    added_by: Option<&str>,
    now: f64,
) -> Result<()> {
    sqlx::query(
        "UPDATE auth.agent_keys SET status = $1, revoked_at = $2
         WHERE instance_id = $3 AND status = $4",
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
            added_by: added_by.map(str::to_string),
        },
    )
    .await
}

async fn refresh_mirror(conn: &mut PgConnection, instance_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE auth.agent_instances
         SET public_key = COALESCE((SELECT public_key FROM auth.agent_keys
                                    WHERE instance_id = $1 AND status = $2
                                    ORDER BY created_at DESC LIMIT 1), public_key),
             card_signature = NULL, card_statement = NULL
         WHERE id = $1",
    )
    .bind(instance_id)
    .bind(KEY_ACTIVE)
    .execute(&mut *conn)
    .await
    .context("auth.agent_instances refresh key mirror")?;
    Ok(())
}

async fn key_change_in(conn: &mut PgConnection, change: &KeyChange) -> Result<KeyChangeOutcome> {
    // Row lock: concurrent key changes for one agent run one at a time,
    // and a custody transfer cannot slip in between check and write.
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT status, custody FROM auth.agent_instances
         WHERE tenant_id = $1 AND id = $2 FOR UPDATE",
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
            "UPDATE auth.agent_reenrol_codes SET used_at = $1
             WHERE code_hash = $2 AND instance_id = $3 AND used_at IS NULL AND expires_at > $1",
        )
        .bind(now)
        .bind(code_hash)
        .bind(&change.instance_id)
        .execute(&mut *conn)
        .await
        .context("auth.agent_reenrol_codes consume")?;
        if used.rows_affected() != 1 {
            return Ok(KeyChangeOutcome::CodeRejected);
        }
    }
    let revoke_sql = "UPDATE auth.agent_keys SET status = $1, revoked_at = $2
                      WHERE instance_id = $3 AND status = $4";
    match &change.revoke {
        RevokeKeys::One(key_id) => {
            let res = sqlx::query(&format!("{revoke_sql} AND key_id = $5"))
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
        RevokeKeys::None => {
            // A key someone else adds is not the enroller's to answer for.
            if let Some((code_hash, _)) = &change.consume_code {
                sqlx::query(
                    "UPDATE auth.agent_instances SET enrolled_by = NULL
                     WHERE id = $1 AND enrolled_by IS DISTINCT FROM
                         (SELECT issued_by FROM auth.agent_reenrol_codes WHERE code_hash = $2)",
                )
                .bind(&change.instance_id)
                .bind(code_hash)
                .execute(&mut *conn)
                .await
                .context("auth.agent_instances enrolled_by cleared")?;
            }
        }
    }
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth.agent_keys WHERE instance_id = $1 AND status = $2",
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
    if let Some(user) = &change.enrolled_by {
        sqlx::query("UPDATE auth.agent_instances SET enrolled_by = $1 WHERE id = $2")
            .bind(user)
            .bind(&change.instance_id)
            .execute(&mut *conn)
            .await
            .context("auth.agent_instances enrolled_by")?;
    }
    Ok(KeyChangeOutcome::Applied)
}

async fn insert_event(conn: &mut PgConnection, e: &AgentEvent) -> Result<()> {
    sqlx::query(
        "INSERT INTO auth.agent_identity_events
             (id, tenant_id, instance_id, did, event, actor, detail, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(&e.id)
    .bind(&e.tenant_id)
    .bind(&e.instance_id)
    .bind(&e.did)
    .bind(&e.event)
    .bind(&e.actor)
    .bind(&e.detail)
    .bind(e.created_at)
    .execute(&mut *conn)
    .await
    .context("auth.agent_identity_events insert")?;
    let record = crate::store::lifecycle::audit_record(e);
    crate::console::audit_store::pg::append_in(conn, &record, None).await?;
    Ok(())
}

async fn transfer_in(conn: &mut PgConnection, e: &AgentEvent, epoch: i64) -> Result<bool> {
    let eligible: Option<String> = sqlx::query_scalar(
        "SELECT i.id FROM auth.agent_instances i
         WHERE i.tenant_id = $1 AND i.id = $2 AND i.status = 'active' AND i.custody = $3
           AND NOT EXISTS (SELECT 1 FROM auth.agent_profiles p
                           WHERE p.instance_id = i.id AND p.kind = $4)
           AND (SELECT auth_epoch FROM auth.users WHERE id = $5 FOR SHARE) = $6
         FOR UPDATE OF i",
    )
    .bind(&e.tenant_id)
    .bind(&e.instance_id)
    .bind(CUSTODY_CLIENT)
    .bind(KIND_SERVICE)
    .bind(&e.actor)
    .bind(epoch)
    .fetch_optional(&mut *conn)
    .await
    .context("auth.agent_instances custody lock")?;
    if eligible.is_none() {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE auth.agent_keys SET status = $1, revoked_at = $2
         WHERE instance_id = $3 AND status = $4",
    )
    .bind(KEY_REVOKED)
    .bind(e.created_at)
    .bind(&e.instance_id)
    .bind(KEY_ACTIVE)
    .execute(&mut *conn)
    .await
    .context("auth.agent_keys revoke all")?;
    void_codes_in(conn, &e.instance_id, e.created_at).await?;
    sqlx::query("UPDATE auth.agent_instances SET custody = $1, enrolled_by = $2 WHERE id = $3")
        .bind(CUSTODY_ENGINE)
        .bind(&e.actor)
        .bind(&e.instance_id)
        .execute(&mut *conn)
        .await
        .context("auth.agent_instances custody")?;
    refresh_mirror(conn, &e.instance_id).await?;
    insert_event(conn, e).await?;
    Ok(true)
}

#[async_trait::async_trait]
impl AgentLifecycleStore for PostgresAgentIdentityStore {
    async fn get_profile(&self, instance_id: &str) -> Result<Option<AgentProfile>> {
        let row = sqlx::query(&format!(
            "SELECT {PROFILE_COLUMNS} FROM auth.agent_profiles WHERE instance_id = $1"
        ))
        .bind(instance_id)
        .fetch_optional(self.pool())
        .await
        .context("auth.agent_profiles select")?;
        Ok(row.map(map_profile))
    }

    async fn list_profiles(&self, tenant_id: &str) -> Result<Vec<AgentProfile>> {
        let rows = sqlx::query(&format!(
            "SELECT {PROFILE_COLUMNS} FROM auth.agent_profiles WHERE tenant_id = $1"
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
            "INSERT INTO auth.agent_profiles AS p
                 (instance_id, tenant_id, runtime, transport, description, kind,
                  model_backends, service_endpoints, updated_at,
                  persona_public, persona_private, icon, icon_type)
             VALUES ($1, $2, $3, $4, $5, $6, COALESCE($7, '[]'::jsonb), COALESCE($8, '[]'::jsonb), $9, COALESCE($16, '{}'::jsonb), COALESCE($17, '{}'::jsonb), $18, $19)
             ON CONFLICT (instance_id) DO UPDATE SET
                 runtime = CASE WHEN $10 THEN EXCLUDED.runtime ELSE p.runtime END,
                 transport = CASE WHEN $11 THEN EXCLUDED.transport ELSE p.transport END,
                 description = CASE WHEN $12 THEN EXCLUDED.description ELSE p.description END,
                 kind = CASE WHEN $13 THEN EXCLUDED.kind ELSE p.kind END,
                 model_backends = CASE WHEN $14 THEN EXCLUDED.model_backends ELSE p.model_backends END,
                 service_endpoints = CASE WHEN $15 THEN EXCLUDED.service_endpoints ELSE p.service_endpoints END,
                 persona_public = CASE WHEN $20 THEN EXCLUDED.persona_public ELSE p.persona_public END,
                 persona_private = CASE WHEN $21 THEN EXCLUDED.persona_private ELSE p.persona_private END,
                 icon = CASE WHEN $22 THEN EXCLUDED.icon ELSE p.icon END,
                 icon_type = CASE WHEN $22 THEN EXCLUDED.icon_type ELSE p.icon_type END,
                 updated_at = EXCLUDED.updated_at",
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
        .bind(u.persona_public.as_ref().map(|v| serde_json::to_value(v).unwrap_or_else(|_| serde_json::json!({}))))
        .bind(u.persona_private.as_ref().map(|v| serde_json::to_value(v).unwrap_or_else(|_| serde_json::json!({}))))
        .bind(u.icon.clone().flatten().map(|i| i.bytes))
        .bind(u.icon.clone().flatten().map(|i| i.content_type))
        .bind(u.persona_public.is_some())
        .bind(u.persona_private.is_some())
        .bind(u.icon.is_some())
        .execute(self.pool())
        .await
        .context("auth.agent_profiles patch")?;
        Ok(())
    }

    async fn list_keys(&self, instance_id: &str) -> Result<Vec<AgentKey>> {
        let rows = sqlx::query(&format!(
            "SELECT {KEY_COLUMNS} FROM auth.agent_keys WHERE instance_id = $1 ORDER BY created_at"
        ))
        .bind(instance_id)
        .fetch_all(self.pool())
        .await
        .context("auth.agent_keys list")?;
        Ok(rows.into_iter().map(map_key).collect())
    }

    async fn list_tenant_keys(&self, tenant_id: &str) -> Result<Vec<AgentKey>> {
        let rows = sqlx::query(&format!(
            "SELECT {KEY_COLUMNS} FROM auth.agent_keys WHERE tenant_id = $1 ORDER BY created_at"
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
        // Instance row first, then keys: the order every key change takes,
        // so two concurrent changes cannot deadlock.
        let owned: Option<String> = sqlx::query_scalar(
            "SELECT id FROM auth.agent_instances WHERE tenant_id = $1 AND id = $2 FOR UPDATE",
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
            "UPDATE auth.agent_keys SET status = $1, revoked_at = $2
             WHERE tenant_id = $3 AND instance_id = $4 AND key_id = $5 AND status = $6",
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
        insert_reenrol_code(self.pool(), code, None).await.map(drop)
    }

    async fn create_reenrol_code_at_epoch(&self, code: &ReenrolCode, epoch: i64) -> Result<bool> {
        insert_reenrol_code(self.pool(), code, Some(epoch)).await
    }

    async fn void_reenrol_codes(
        &self,
        tenant_id: &str,
        instance_id: &str,
        now: f64,
    ) -> Result<u64> {
        let res = sqlx::query(
            "UPDATE auth.agent_reenrol_codes SET used_at = $1
             WHERE tenant_id = $2 AND instance_id = $3 AND used_at IS NULL",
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
             WHERE service_did = $1 AND subscriber_tenant_id = $2 AND status = 'active' AND approved",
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
            "UPDATE auth.subscriptions SET approved = $1, updated_at = $2
             WHERE id = $3 AND service_tenant_id = $4 AND status = 'active'",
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
            "SELECT code_hash, instance_id, tenant_id, runtime, keep_existing_keys, created_at, expires_at, used_at, issued_by
             FROM auth.agent_reenrol_codes WHERE code_hash = $1",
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
            issued_by: row.get("issued_by"),
        }))
    }

    async fn record_event(&self, e: &AgentEvent) -> Result<()> {
        let mut tx = self.pool().begin().await.context("begin event")?;
        insert_event(&mut tx, e).await?;
        tx.commit().await.context("commit event")
    }

    async fn remove_instance(
        &self,
        tenant_id: &str,
        instance_id: &str,
        now: f64,
    ) -> Result<Option<AgentInstance>> {
        use super::AgentIdentityStore;
        use super::lifecycle::{REMOVAL_PURGE, REMOVE_INSTANCE};
        let conv = crate::store::numbered;
        let Some(before) = self.get_instance(tenant_id, instance_id).await? else {
            return Ok(None);
        };
        let mut tx = self.pool().begin().await.context("begin agent removal")?;
        let n = sqlx::query(&conv(REMOVE_INSTANCE))
            .bind(now)
            .bind(tenant_id)
            .bind(instance_id)
            .execute(&mut *tx)
            .await
            .context("auth.agent_instances remove")?
            .rows_affected();
        if n != 1 {
            tx.rollback().await.context("rollback agent removal")?;
            return Ok(None);
        }
        for (sql, binds) in REMOVAL_PURGE {
            let sql_text = conv(sql);
            let mut q = sqlx::query(&sql_text);
            for b in *binds {
                q = q.bind(b.value(instance_id, &before.did));
            }
            q.execute(&mut *tx)
                .await
                .with_context(|| format!("agent removal: {sql}"))?;
        }
        tx.commit().await.context("commit agent removal")?;
        self.get_instance(tenant_id, instance_id).await
    }

    async fn set_enrolled_by(
        &self,
        tenant_id: &str,
        instance_id: &str,
        user: &str,
        epoch: i64,
    ) -> Result<bool> {
        let n = sqlx::query(
            "UPDATE auth.agent_instances SET enrolled_by = $1 WHERE tenant_id = $2 AND id = $3
               AND (SELECT auth_epoch FROM auth.users WHERE id = $1 FOR SHARE) = $4",
        )
        .bind(user)
        .bind(tenant_id)
        .bind(instance_id)
        .bind(epoch)
        .execute(self.pool())
        .await
        .context("auth.agent_instances set enrolled_by")?
        .rows_affected();
        Ok(n == 1)
    }

    async fn rename_instance(
        &self,
        tenant_id: &str,
        instance_id: &str,
        name: &str,
    ) -> Result<bool> {
        let n = sqlx::query(
            "UPDATE auth.agent_instances SET display_name = $1, card_signature = NULL, card_statement = NULL
             WHERE tenant_id = $2 AND id = $3 AND status <> 'removed'",
        )
        .bind(name)
        .bind(tenant_id)
        .bind(instance_id)
        .execute(self.pool())
        .await
        .context("auth.agent_instances rename")?
        .rows_affected();
        Ok(n == 1)
    }

    async fn removed_at(&self, did: &str) -> Result<Option<f64>> {
        let at: Option<Option<f64>> = sqlx::query_scalar(
            "SELECT removed_at FROM auth.agent_instances WHERE did = $1 AND status = 'removed'",
        )
        .bind(did)
        .fetch_optional(self.pool())
        .await
        .context("auth.agent_instances removed_at")?;
        Ok(at.flatten())
    }

    async fn removed_without_event(&self, event: &str, limit: i64) -> Result<Vec<String>> {
        sqlx::query_scalar(&crate::store::numbered(
            super::lifecycle::REMOVED_WITHOUT_EVENT,
        ))
        .bind(event)
        .bind(limit)
        .fetch_all(self.pool())
        .await
        .context("auth.agent_instances removed without event")
    }

    async fn record_dropped(&self, tenant_id: &str) -> Result<()> {
        let now = crate::console::chain::now_secs();
        sqlx::query(&crate::store::numbered(super::lifecycle::RECORD_DROPPED))
            .bind(tenant_id)
            .bind(crate::console::chain::GENESIS)
            .bind(now)
            .bind(crate::console::chain::GENESIS)
            .bind(now)
            .execute(self.pool())
            .await
            .context("auth.tenant_audit_head dropped")?;
        Ok(())
    }

    async fn transfer_to_engine_custody(&self, e: &AgentEvent, epoch: i64) -> Result<bool> {
        let mut tx = self
            .pool()
            .begin()
            .await
            .context("begin custody transfer")?;
        if !transfer_in(&mut tx, e, epoch).await? {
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
             WHERE tenant_id = $1 AND instance_id = $2
               AND ($3::text IS NULL OR event = $3)
               AND ($4::text IS NULL OR (created_at, id) < (
                   SELECT created_at, id FROM auth.agent_identity_events
                   WHERE id = $4 AND tenant_id = $1 AND instance_id = $2))
             ORDER BY created_at DESC, id DESC LIMIT $5",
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
            .map(|row| AgentEvent {
                id: row.get("id"),
                tenant_id: row.get("tenant_id"),
                instance_id: row.get("instance_id"),
                did: row.get("did"),
                event: row.get("event"),
                actor: row.get("actor"),
                detail: row.get("detail"),
                created_at: row.get("created_at"),
            })
            .collect())
    }
}
