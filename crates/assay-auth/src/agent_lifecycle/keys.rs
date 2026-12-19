//! Key changes that keep the DID: signed rotation by the agent, re-enrol
//! with an owner-issued one-time code, and owner revocation of one key.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::profile::{MAX_ACTIVE_KEYS, record_for, valid_label};
use super::proof::{parse_reenrol, parse_rotation, sha256_hex};
use super::{internal, record_event, respond};
use crate::agent_identity::{
    ACCOUNT_CHANGED, err, identity_store, now_secs, random_bytes, resolve_actor, resolve_with_user,
    valid_public_key, verify_instance_proof,
};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;
use crate::store::lifecycle::{
    KEY_ACTIVE, KeyChange, KeyChangeOutcome, ProfileUpdate, ReenrolCode, RevokeKeys, mint_key_id,
};
use crate::store::{AgentIdentityStore, AgentInstance, AgentKey, CUSTODY_ENGINE};

const CODE_TTL_DEFAULT: u64 = 900;
const CODE_TTL_MIN: u64 = 60;
const CODE_TTL_MAX: u64 = 86_400;

/// An agent that can take a new client-held key: active and not
/// engine-custodied.
fn require_keyable(instance: &AgentInstance) -> Result<(), Box<Response>> {
    if instance.status != "active" {
        return Err(err(StatusCode::FORBIDDEN, "agent instance is not active"));
    }
    if instance.custody == CUSTODY_ENGINE {
        return Err(err(
            StatusCode::FORBIDDEN,
            "engine-custodied agent has no client key",
        ));
    }
    Ok(())
}

async fn agent_by_did(
    store: &dyn AgentIdentityStore,
    did: &str,
) -> Result<AgentInstance, Box<Response>> {
    store
        .get_instance_by_did(did)
        .await
        .map_err(|e| internal("lookup instance", e))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "agent not found"))
}

fn check_runtime(runtime: Option<&str>) -> Result<(), Box<Response>> {
    match runtime {
        Some(r) if !valid_label(r) => Err(err(StatusCode::BAD_REQUEST, "runtime is not valid")),
        _ => Ok(()),
    }
}

fn reject_duplicate(keys: &[AgentKey], public_key: &str) -> Result<(), Box<Response>> {
    if keys
        .iter()
        .any(|k| k.is_active() && k.public_key == public_key)
    {
        return Err(err(StatusCode::CONFLICT, "key is already active"));
    }
    Ok(())
}

async fn apply_change(
    store: &dyn AgentIdentityStore,
    change: &KeyChange,
) -> Result<(), Box<Response>> {
    let outcome = store
        .apply_key_change(change)
        .await
        .map_err(|e| internal("key change", e))?;
    let (status, message) = match outcome {
        KeyChangeOutcome::Applied => return Ok(()),
        KeyChangeOutcome::KeyNotActive => (StatusCode::FORBIDDEN, "signing key is not active"),
        KeyChangeOutcome::CodeRejected => (
            StatusCode::FORBIDDEN,
            "re-enrol code is invalid, used or expired",
        ),
        KeyChangeOutcome::TooManyKeys => (
            StatusCode::CONFLICT,
            "agent already has the maximum number of active keys",
        ),
        KeyChangeOutcome::InstanceNotActive => {
            (StatusCode::FORBIDDEN, "agent instance is not active")
        }
        KeyChangeOutcome::EngineCustody => (
            StatusCode::FORBIDDEN,
            "engine-custodied agent has no client key",
        ),
    };
    Err(err(status, message))
}

async fn set_runtime(
    store: &dyn AgentIdentityStore,
    instance: &AgentInstance,
    runtime: &str,
) -> Result<(), Box<Response>> {
    let update = ProfileUpdate {
        runtime: Some(runtime.to_string()),
        ..ProfileUpdate::default()
    };
    store
        .patch_profile(&instance.id, &instance.tenant_id, &update, now_secs())
        .await
        .map_err(|e| internal("store profile", e))
}

fn new_key(
    instance: &AgentInstance,
    public_key: &str,
    runtime: Option<String>,
    added_by: Option<String>,
) -> AgentKey {
    AgentKey {
        instance_id: instance.id.clone(),
        key_id: mint_key_id(),
        tenant_id: instance.tenant_id.clone(),
        public_key: public_key.to_string(),
        runtime,
        status: KEY_ACTIVE.to_string(),
        created_at: now_secs(),
        revoked_at: None,
        added_by,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RotationBody {
    pub did: String,
    /// `agentid-key-rotation/v1\n<did>\n<old key_id>\n<new public key>\n<exp>`
    pub statement: String,
    /// The old key's signature over `statement`.
    pub signature: String,
    /// The new key's signature over the same `statement`.
    pub new_key_signature: String,
    pub runtime: Option<String>,
}

async fn rotate_inner(
    store: &dyn AgentIdentityStore,
    body: &RotationBody,
    now: i64,
) -> Result<Value, Box<Response>> {
    let st = parse_rotation(&body.statement, &body.did, now)?;
    if !valid_public_key(st.new_public_key) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "new public key must be base64url(no-pad) ed25519 (32 bytes)",
        ));
    }
    check_runtime(body.runtime.as_deref())?;
    let instance = agent_by_did(store, st.did).await?;
    require_keyable(&instance)?;
    let keys = store
        .list_keys(&instance.id)
        .await
        .map_err(|e| internal("list keys", e))?;
    let old = keys
        .iter()
        .find(|k| k.key_id == st.old_key_id && k.is_active())
        .ok_or_else(|| err(StatusCode::FORBIDDEN, "signing key is not active"))?;
    verify_instance_proof(&old.public_key, &body.statement, &body.signature)?;
    verify_instance_proof(st.new_public_key, &body.statement, &body.new_key_signature)?;
    reject_duplicate(&keys, st.new_public_key)?;
    let runtime = body.runtime.clone().or_else(|| old.runtime.clone());
    let key = new_key(&instance, st.new_public_key, runtime, old.added_by.clone());
    let change = KeyChange {
        tenant_id: instance.tenant_id.clone(),
        instance_id: instance.id.clone(),
        revoke: RevokeKeys::One(old.key_id.clone()),
        new_key: key.clone(),
        consume_code: None,
        enrolled_by: None,
        max_active: MAX_ACTIVE_KEYS,
        now: now_secs(),
    };
    apply_change(store, &change).await?;
    if let Some(runtime) = body.runtime.as_deref() {
        set_runtime(store, &instance, runtime).await?;
    }
    record_event(
        store,
        &instance,
        "key.rotated",
        &instance.did,
        json!({ "revoked_key_id": old.key_id, "new_key_id": key.key_id, "runtime": key.runtime }),
    )
    .await;
    record_for(store, &instance)
        .await
        .map_err(|e| internal("load record", e))
}

pub async fn rotate(State(ctx): State<AuthCtx>, Json(body): Json<RotationBody>) -> Response {
    let store = match identity_store(&ctx) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let result = rotate_inner(store.as_ref(), &body, now_secs() as i64).await;
    notify_key_change(&ctx, result.as_ref().ok().cloned(), "rotated its key").await;
    respond(result)
}

/// Email opted-in members of the agent's tenant about a key change.
async fn notify_key_change(ctx: &AuthCtx, record: Option<Value>, what: &str) {
    let Some(record) = record else {
        return;
    };
    let (Some(tenant), Some(did)) = (record["tenant_id"].as_str(), record["did"].as_str()) else {
        return;
    };
    let name = record["display_name"].as_str().unwrap_or(did);
    crate::console::notify::tenant_event(
        ctx,
        tenant,
        "key_change",
        &format!("NeutronID: {name} {what}"),
        &format!(
            "Agent {name} ({did}) {what}.\n\nIf you did not expect this, revoke the key in the NeutronID console."
        ),
    )
    .await;
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReenrolBody {
    pub did: String,
    pub code: String,
    pub public_key: String,
    /// `agentid-reenrol/v1\n<did>\n<public key>\n<exp>`, signed by the new key.
    pub statement: String,
    pub signature: String,
    pub runtime: Option<String>,
}

async fn reenrol_inner(
    store: &dyn AgentIdentityStore,
    body: &ReenrolBody,
    now: i64,
) -> Result<Value, Box<Response>> {
    let enrolled = parse_reenrol(&body.statement, &body.did, now)?;
    if enrolled != body.public_key || !valid_public_key(&body.public_key) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "public_key must be the base64url ed25519 key named in the statement",
        ));
    }
    check_runtime(body.runtime.as_deref())?;
    verify_instance_proof(&body.public_key, &body.statement, &body.signature)?;
    let instance = agent_by_did(store, &body.did).await?;
    require_keyable(&instance)?;
    let rejected = || {
        err(
            StatusCode::FORBIDDEN,
            "re-enrol code is invalid, used or expired",
        )
    };
    let code_hash = sha256_hex(body.code.trim());
    let code = store
        .get_reenrol_code(&code_hash)
        .await
        .map_err(|e| internal("lookup code", e))?
        .filter(|c| c.instance_id == instance.id)
        .ok_or_else(rejected)?;
    let keys = store
        .list_keys(&instance.id)
        .await
        .map_err(|e| internal("list keys", e))?;
    reject_duplicate(&keys, &body.public_key)?;
    let runtime = code.runtime.clone().or_else(|| body.runtime.clone());
    let key = new_key(
        &instance,
        &body.public_key,
        runtime.clone(),
        code.issued_by.clone(),
    );
    let revoke = if code.keep_existing_keys {
        RevokeKeys::None
    } else {
        RevokeKeys::AllActive
    };
    let change = KeyChange {
        tenant_id: instance.tenant_id.clone(),
        instance_id: instance.id.clone(),
        revoke,
        new_key: key.clone(),
        consume_code: Some((code_hash, now_secs())),
        // Only a code that revoked every older key makes its issuer the
        // one accountable for what the agent now holds.
        enrolled_by: code.issued_by.clone().filter(|_| !code.keep_existing_keys),
        max_active: MAX_ACTIVE_KEYS,
        now: now_secs(),
    };
    apply_change(store, &change).await?;
    if let Some(runtime) = runtime.as_deref() {
        set_runtime(store, &instance, runtime).await?;
    }
    let revoked: Vec<&str> = if code.keep_existing_keys {
        Vec::new()
    } else {
        keys.iter()
            .filter(|k| k.is_active())
            .map(|k| k.key_id.as_str())
            .collect()
    };
    let actor = code
        .issued_by
        .as_ref()
        .map_or_else(|| "reenrol-code".to_string(), |u| format!("user:{u}"));
    record_event(
        store,
        &instance,
        "key.reenrolled",
        &actor,
        json!({ "new_key_id": key.key_id, "revoked_key_ids": revoked, "runtime": runtime }),
    )
    .await;
    record_for(store, &instance)
        .await
        .map_err(|e| internal("load record", e))
}

pub async fn reenrol(State(ctx): State<AuthCtx>, Json(body): Json<ReenrolBody>) -> Response {
    let store = match identity_store(&ctx) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let result = reenrol_inner(store.as_ref(), &body, now_secs() as i64).await;
    notify_key_change(
        &ctx,
        result.as_ref().ok().cloned(),
        "re-enrolled with a new key",
    )
    .await;
    respond(result)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReenrolCodeBody {
    pub ttl_secs: Option<u64>,
    #[serde(default)]
    pub keep_existing_keys: bool,
    pub runtime: Option<String>,
}

async fn issue_code_inner(
    store: &dyn AgentIdentityStore,
    tenant: &str,
    issuer: &str,
    epoch: i64,
    id: &str,
    body: ReenrolCodeBody,
) -> Result<Value, Box<Response>> {
    let ttl = body.ttl_secs.unwrap_or(CODE_TTL_DEFAULT);
    if !(CODE_TTL_MIN..=CODE_TTL_MAX).contains(&ttl) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "ttl_secs must be between 60 and 86400",
        ));
    }
    check_runtime(body.runtime.as_deref())?;
    let instance = store
        .get_instance(tenant, id)
        .await
        .map_err(|e| internal("get instance", e))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "instance not found"))?;
    require_keyable(&instance)?;
    let code = format!(
        "rec_{}",
        data_encoding::BASE64URL_NOPAD.encode(&random_bytes::<32>())
    );
    let now = now_secs();
    let expires_at = now + ttl as f64;
    let stored = store
        .create_reenrol_code_at_epoch(
            &ReenrolCode {
                code_hash: sha256_hex(&code),
                instance_id: instance.id.clone(),
                tenant_id: instance.tenant_id.clone(),
                runtime: body.runtime.clone(),
                keep_existing_keys: body.keep_existing_keys,
                created_at: now,
                expires_at,
                used_at: None,
                issued_by: Some(issuer.to_string()),
            },
            epoch,
        )
        .await
        .map_err(|e| internal("store code", e))?;
    if !stored {
        return Err(err(StatusCode::CONFLICT, ACCOUNT_CHANGED));
    }
    record_event(
        store,
        &instance,
        "reenrol_code.issued",
        &format!("user:{issuer}"),
        json!({ "expires_at": expires_at, "keep_existing_keys": body.keep_existing_keys, "runtime": body.runtime }),
    )
    .await;
    Ok(json!({
        "code": code,
        "did": instance.did,
        "expires_at": expires_at,
        "keep_existing_keys": body.keep_existing_keys,
    }))
}

pub async fn issue_reenrol_code(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<ReenrolCodeBody>,
) -> Response {
    let (tenant, store, user, epoch) = match resolve_with_user(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match issue_code_inner(store.as_ref(), &tenant, &user, epoch, &id, body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(r) => *r,
    }
}

/// Withdraw any unused re-enrol code of the agent.
pub async fn void_reenrol_code(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (tenant, store, actor) = match resolve_actor(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let instance = match store.get_instance(&tenant, &id).await {
        Ok(Some(i)) => i,
        Ok(None) => return *err(StatusCode::NOT_FOUND, "instance not found"),
        Err(e) => return *internal("get instance", e),
    };
    let voided = match store.void_reenrol_codes(&tenant, &id, now_secs()).await {
        Ok(n) => n,
        Err(e) => return *internal("void codes", e),
    };
    if voided > 0 {
        record_event(
            store.as_ref(),
            &instance,
            "reenrol_code.voided",
            &actor,
            json!({ "count": voided }),
        )
        .await;
    }
    Json(json!({ "voided": voided })).into_response()
}

pub async fn revoke_key(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path((id, key_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let (tenant, store, actor) = match resolve_actor(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let instance = match store.get_instance(&tenant, &id).await {
        Ok(Some(i)) => i,
        Ok(None) => return *err(StatusCode::NOT_FOUND, "instance not found"),
        Err(e) => return *internal("get instance", e),
    };
    match store.revoke_key(&tenant, &id, &key_id, now_secs()).await {
        Ok(true) => {}
        Ok(false) => return *err(StatusCode::NOT_FOUND, "active key not found"),
        Err(e) => return *internal("revoke key", e),
    }
    record_event(
        store.as_ref(),
        &instance,
        "key.revoked",
        &actor,
        json!({ "key_id": key_id }),
    )
    .await;
    let result = record_for(store.as_ref(), &instance)
        .await
        .map_err(|e| internal("load record", e));
    notify_key_change(
        &ctx,
        result.as_ref().ok().cloned(),
        &format!("had key {key_id} revoked"),
    )
    .await;
    respond(result)
}
