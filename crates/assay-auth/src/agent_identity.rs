//! Agent identity endpoints: blueprints and instances (slice 3 inc-1).
//!
//! A blueprint is a private, non-callable template owned by one
//! user. Stamping one mints an instance with its own random slug,
//! DID and registered public key. Owner scope comes only from the
//! verified caller — never a request parameter.

use std::sync::Arc;

use axum::Router;
use axum::extract::{FromRef, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ctx::AuthCtx;
use crate::gate::{CallerSource, extract_caller};
use crate::state::AdminApiKeys;
use crate::store::{
    AgentIdentityStore, AgentInstance, Blueprint, ProfileReadError, RecoveryProfileReader,
    SkillManifestEntry, User,
};

use crate::store::did_host;

const SLUG_ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
const SLUG_LEN: usize = 12;

pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    use rand::RngCore;
    let mut buf = [0u8; N];
    rand::rng().fill_bytes(&mut buf);
    buf
}

fn mint_slug() -> String {
    random_bytes::<SLUG_LEN>()
        .iter()
        .map(|b| SLUG_ALPHABET[(*b as usize) % SLUG_ALPHABET.len()] as char)
        .collect()
}

pub(crate) fn agent_did(tenant_id: &str, slug: &str) -> String {
    format!("did:web:{}:{tenant_id}:{slug}", did_host())
}

pub(crate) fn valid_public_key(key: &str) -> bool {
    matches!(data_encoding::BASE64URL_NOPAD.decode(key.as_bytes()), Ok(bytes) if bytes.len() == 32)
}

pub(crate) fn require_public_key(key: &str) -> Result<(), Box<Response>> {
    if valid_public_key(key) {
        Ok(())
    } else {
        Err(err(
            StatusCode::BAD_REQUEST,
            "public_key must be base64url(no-pad) ed25519 (32 bytes)",
        ))
    }
}

pub(crate) fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(crate) fn err(status: StatusCode, message: &str) -> Box<Response> {
    Box::new((status, Json(json!({ "error": message }))).into_response())
}

/// The managed tenant and the signed-in user acting in it.
async fn tenant_and_user(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
) -> Result<(String, String), Box<Response>> {
    let caller = extract_caller(headers, ctx, keys).await?;
    match caller.source {
        CallerSource::SessionCookie | CallerSource::Jwt => {
            if caller.user_id.starts_with("did:web:") {
                return Err(err(
                    StatusCode::FORBIDDEN,
                    "machine tokens cannot manage agent identities",
                ));
            }
            if let Some(console) = ctx.console.as_ref()
                && console
                    .account_state(&caller.user_id)
                    .await
                    .map_err(|e| {
                        err(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            &format!("account state: {e}"),
                        )
                    })?
                    .is_some()
            {
                return Err(err(
                    StatusCode::FORBIDDEN,
                    "this account is scheduled for deletion; cancel that to use it again",
                ));
            }
            let tenant = crate::console::tenancy::managed_tenant(
                ctx.console.as_deref(),
                headers,
                &caller.user_id,
            )
            .await?;
            if !ctx.permits_org(&tenant) {
                return Err(err(StatusCode::FORBIDDEN, "Select an organisation."));
            }
            Ok((tenant, caller.user_id))
        }
        CallerSource::AdminApiKey => Err(err(
            StatusCode::FORBIDDEN,
            "agent identities require a user session, not the admin key",
        )),
    }
}

pub fn identity_store(ctx: &AuthCtx) -> Result<Arc<dyn AgentIdentityStore>, Box<Response>> {
    ctx.agent_identity.clone().ok_or_else(|| {
        err(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent identity store not configured",
        )
    })
}

pub(crate) async fn resolve(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
) -> Result<(String, Arc<dyn AgentIdentityStore>), Box<Response>> {
    let (tenant, _) = tenant_and_user(headers, ctx, keys).await?;
    Ok((tenant, identity_store(ctx)?))
}

/// [`resolve`] plus the signed-in user as an audit actor, `user:<id>`.
pub(crate) async fn resolve_actor(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
) -> Result<(String, Arc<dyn AgentIdentityStore>, String), Box<Response>> {
    let (tenant, user) = tenant_and_user(headers, ctx, keys).await?;
    Ok((tenant, identity_store(ctx)?, format!("user:{user}")))
}

/// [`resolve`] plus the signed-in user and their `auth_epoch`, for writes
/// that hand out a credential. The caller is authenticated again after the
/// read, so a takeover before it revoked the session and one after moved
/// the epoch.
pub(crate) async fn resolve_with_user(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
) -> Result<(String, Arc<dyn AgentIdentityStore>, String, i64), Box<Response>> {
    let (tenant, user) = tenant_and_user(headers, ctx, keys).await?;
    let epoch = ctx
        .users
        .auth_epoch(&user)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("read auth epoch: {e}"),
            )
        })?
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "user unknown"))?;
    let (_, again) = tenant_and_user(headers, ctx, keys).await?;
    if again != user {
        return Err(err(StatusCode::UNAUTHORIZED, "sign in again"));
    }
    Ok((tenant, identity_store(ctx)?, user, epoch))
}

pub(crate) const ACCOUNT_CHANGED: &str = "the account changed hands; sign in again";

#[derive(Debug, Deserialize)]
pub struct CreateBlueprintBody {
    pub display_name: String,
    pub harness: String,
    #[serde(default)]
    pub default_skills: Vec<String>,
    pub transport: String,
    #[serde(default)]
    pub grants: Vec<String>,
    #[serde(default)]
    pub policy: Option<Value>,
    #[serde(default)]
    pub skills_manifest: Vec<SkillManifestEntry>,
}

fn blank(value: &str) -> bool {
    value.trim().is_empty()
}

async fn create_blueprint(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<CreateBlueprintBody>,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if blank(&body.display_name) || blank(&body.harness) || blank(&body.transport) {
        return *err(
            StatusCode::BAD_REQUEST,
            "display_name, harness and transport are required",
        );
    }
    if let Err(message) = validate_skills_manifest(&body.skills_manifest) {
        return *err(StatusCode::BAD_REQUEST, &message);
    }
    let now = now_secs();
    let blueprint = Blueprint {
        id: format!(
            "bpt_{}",
            data_encoding::BASE64URL_NOPAD.encode(&random_bytes::<12>())
        ),
        tenant_id: tenant,
        display_name: body.display_name,
        harness: body.harness,
        default_skills: body.default_skills,
        transport: body.transport,
        grants: body.grants,
        policy: body.policy.unwrap_or_else(|| json!({})),
        skills_manifest: body.skills_manifest,
        created_at: now,
        updated_at: now,
    };
    match store.create_blueprint(&blueprint).await {
        Ok(()) => (StatusCode::CREATED, Json(blueprint)).into_response(),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("create blueprint: {e}"),
        ),
    }
}

async fn list_blueprints(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match store.list_blueprints(&tenant).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("list blueprints: {e}"),
        ),
    }
}

async fn get_blueprint(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match store.get_blueprint(&tenant, &id).await {
        Ok(Some(row)) => Json(row).into_response(),
        Ok(None) => *err(StatusCode::NOT_FOUND, "blueprint not found"),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("get blueprint: {e}"),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct StampInstanceBody {
    pub display_name: String,
    pub public_key: String,
}

async fn stamp_instance(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<StampInstanceBody>,
) -> Response {
    let (tenant, store, user, epoch) = match resolve_with_user(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if blank(&body.display_name) {
        return *err(StatusCode::BAD_REQUEST, "display_name is required");
    }
    if !valid_public_key(&body.public_key) {
        return *err(
            StatusCode::BAD_REQUEST,
            "public_key must be base64url(no-pad) ed25519 (32 bytes)",
        );
    }
    match store.get_blueprint(&tenant, &id).await {
        Ok(Some(_)) => {}
        Ok(None) => return *err(StatusCode::NOT_FOUND, "blueprint not found"),
        Err(e) => {
            return *err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get blueprint: {e}"),
            );
        }
    }
    match create_instance_with_fresh_slug(
        store.as_ref(),
        &tenant,
        &id,
        &body.display_name,
        &body.public_key,
        crate::store::CUSTODY_CLIENT,
        &user,
        Some(epoch),
    )
    .await
    {
        Ok(Some(instance)) => (StatusCode::CREATED, Json(instance)).into_response(),
        Ok(None) => *err(StatusCode::CONFLICT, ACCOUNT_CHANGED),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("stamp instance: {e}"),
        ),
    }
}

/// Insert `instance`, checking the enroller's `auth_epoch` when it has one.
pub(crate) async fn create_instance_as(
    store: &dyn AgentIdentityStore,
    instance: &AgentInstance,
    epoch: Option<i64>,
) -> anyhow::Result<bool> {
    match epoch {
        Some(epoch) => store.create_instance_at_epoch(instance, epoch).await,
        None => store.create_instance(instance).await.map(|()| true),
    }
}

/// Insert a new active instance under a freshly minted slug, retrying on
/// the (rare) slug collision. `None` when the enroller's `auth_epoch` is no
/// longer `epoch`; an agent enroller has no epoch.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn create_instance_with_fresh_slug(
    store: &dyn AgentIdentityStore,
    tenant: &str,
    blueprint_id: &str,
    display_name: &str,
    public_key: &str,
    custody: &str,
    enrolled_by: &str,
    epoch: Option<i64>,
) -> anyhow::Result<Option<AgentInstance>> {
    let mut last_err = String::new();
    for _ in 0..5 {
        let slug = mint_slug();
        let instance = AgentInstance {
            id: format!(
                "inst_{}",
                data_encoding::BASE64URL_NOPAD.encode(&random_bytes::<12>())
            ),
            blueprint_id: blueprint_id.to_string(),
            tenant_id: tenant.to_string(),
            did: agent_did(tenant, &slug),
            slug,
            display_name: display_name.to_string(),
            public_key: public_key.to_string(),
            status: "active".to_string(),
            card_signature: None,
            card_statement: None,
            custody: custody.to_string(),
            enrolled_by: Some(enrolled_by.to_string()),
            created_at: now_secs(),
        };
        match create_instance_as(store, &instance, epoch).await {
            Ok(created) => return Ok(created.then_some(instance)),
            Err(e) => {
                last_err = format!("{e}");
                if !(last_err.contains("UNIQUE") || last_err.contains("duplicate key")) {
                    break;
                }
            }
        }
    }
    Err(anyhow::anyhow!(last_err))
}

#[derive(Debug, Deserialize)]
pub struct ListInstancesQuery {
    pub blueprint_id: Option<String>,
}

async fn list_instances(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(query): Query<ListInstancesQuery>,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let rows = match store
        .list_instances(&tenant, query.blueprint_id.as_deref())
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            return *err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("list instances: {e}"),
            );
        }
    };
    match crate::agent_lifecycle::profile::records_for_tenant(store.as_ref(), &tenant, &rows).await
    {
        Ok(records) => with_last_seen(&ctx, &tenant, &records).await,
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("list instances: {e}"),
        ),
    }
}

async fn get_instance(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let row = match store.get_instance(&tenant, &id).await {
        Ok(Some(row)) => row,
        Ok(None) => return *err(StatusCode::NOT_FOUND, "instance not found"),
        Err(e) => {
            return *err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get instance: {e}"),
            );
        }
    };
    match crate::agent_lifecycle::profile::record_for(store.as_ref(), &row).await {
        Ok(record) => with_last_seen(&ctx, &tenant, &record).await,
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("get instance: {e}"),
        ),
    }
}

async fn with_last_seen<T: serde::Serialize>(ctx: &AuthCtx, tenant: &str, records: &T) -> Response {
    let mut value = match serde_json::to_value(records) {
        Ok(v) => v,
        Err(e) => {
            return *err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("encode instances: {e}"),
            );
        }
    };
    #[cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]
    crate::console::routes::last_seen::annotate(ctx, tenant, &mut value).await;
    #[cfg(not(all(feature = "auth-oidc-provider", feature = "auth-zanzibar")))]
    let _ = (ctx, tenant);
    Json(value).into_response()
}

const MAX_SKILLS_MANIFEST_ENTRIES: usize = 64;

fn validate_skills_manifest(entries: &[SkillManifestEntry]) -> Result<(), String> {
    if entries.len() > MAX_SKILLS_MANIFEST_ENTRIES {
        return Err("skills_manifest has too many entries".to_string());
    }
    for entry in entries {
        let harness_bad = entry
            .harness
            .as_deref()
            .is_some_and(|h| blank(h) || h.len() > 64);
        if blank(&entry.name)
            || entry.name.len() > 128
            || blank(&entry.source)
            || entry.source.len() > 512
            || entry.r#ref.len() > 128
            || harness_bad
        {
            return Err(
                "skills_manifest entries need a name and source within size limits".to_string(),
            );
        }
    }
    Ok(())
}

/// Vault KV path convention for an instance's recovery profile.
/// The instance writes it with its machine token (realm = its DID);
/// the recovery bundle reads it back under the tenant's session.
pub fn profile_path(instance_id: &str) -> String {
    format!("agent-profiles/{instance_id}/profile")
}

const PROFILE_MAX_BYTES: usize = 2 * 1024 * 1024;

async fn build_recovery_bundle(
    store: &dyn AgentIdentityStore,
    reader: Option<&dyn RecoveryProfileReader>,
    tenant: &str,
    instance_id: &str,
) -> Result<Value, Box<Response>> {
    let instance = store
        .get_instance(tenant, instance_id)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get instance: {e}"),
            )
        })?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "instance not found"))?;
    let blueprint = store
        .get_blueprint(tenant, &instance.blueprint_id)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get blueprint: {e}"),
            )
        })?
        .map(|b| serde_json::to_value(&b).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);

    let (profile, present, error) = match reader {
        None => (Value::Null, false, Some("unavailable")),
        Some(reader) => match reader.read_profile(&instance.did, &instance.id).await {
            Ok(Some(raw)) if raw.len() <= PROFILE_MAX_BYTES => {
                let value = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
                (value, true, None)
            }
            Ok(Some(_)) => (Value::Null, false, Some("too_large")),
            Ok(None) => (Value::Null, false, Some("not_found")),
            Err(ProfileReadError::Sealed) => (Value::Null, false, Some("sealed")),
            Err(ProfileReadError::Backend(_)) => (Value::Null, false, Some("unavailable")),
        },
    };

    Ok(json!({
        "instance": serde_json::to_value(&instance).unwrap_or(Value::Null),
        "blueprint": blueprint,
        "profile": profile,
        "profile_present": present,
        "profile_error": error,
    }))
}

async fn recovery_bundle(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match build_recovery_bundle(
        store.as_ref(),
        ctx.recovery_profile.as_deref(),
        &tenant,
        &id,
    )
    .await
    {
        Ok(bundle) => Json(bundle).into_response(),
        Err(r) => *r,
    }
}

#[cfg(test)]
fn did_document(instance: &AgentInstance) -> Value {
    let key = crate::store::AgentKey {
        instance_id: instance.id.clone(),
        key_id: crate::store::lifecycle::INITIAL_KEY_ID.to_string(),
        tenant_id: instance.tenant_id.clone(),
        public_key: instance.public_key.clone(),
        runtime: None,
        status: crate::store::lifecycle::KEY_ACTIVE.to_string(),
        created_at: instance.created_at,
        revoked_at: None,
        added_by: None,
    };
    did_document_for(instance, &[key], None)
}

/// Every active key is a verification method `<did>#<key_id>`; the
/// service entry names the runtime when it is a publishable label.
fn did_document_for(
    instance: &AgentInstance,
    keys: &[crate::store::AgentKey],
    runtime: Option<String>,
) -> Value {
    let methods: Vec<Value> = keys
        .iter()
        .filter(|k| k.is_active())
        .map(|k| {
            json!({
                "id": format!("{}#{}", instance.did, k.key_id),
                "type": "Ed25519VerificationKey2020",
                "controller": instance.did,
                "publicKeyJwk": { "kty": "OKP", "crv": "Ed25519", "x": k.public_key },
            })
        })
        .collect();
    let ids: Vec<Value> = methods.iter().map(|m| m["id"].clone()).collect();
    let host = did_host();
    let mut service = json!({
        "id": format!("{}#agentid", instance.did),
        "type": "AgentIDService",
        "serviceEndpoint": format!(
            "https://{host}/{}/{}/did.json",
            instance.tenant_id, instance.slug
        ),
    });
    if let Some(runtime) = runtime {
        service["agentRuntime"] = json!(runtime);
    }
    let card = json!({
        "id": format!("{}#a2a", instance.did),
        "type": "A2AAgentCard",
        "serviceEndpoint": format!(
            "https://{host}/{}/{}/agent-card.json",
            instance.tenant_id, instance.slug
        ),
    });
    json!({
        "@context": [
            "https://www.w3.org/ns/did/v1",
            "https://w3id.org/security/suites/ed25519-2020/v1"
        ],
        "id": instance.did,
        "assertionMethod": methods,
        "authentication": ids,
        "service": [service, card],
    })
}

/// `410 Gone` for a removed agent: its DID is never issued again.
async fn gone(store: &dyn AgentIdentityStore, inst: &AgentInstance) -> Box<Response> {
    let removed_at = store.removed_at(&inst.did).await.ok().flatten();
    Box::new(
        (
            StatusCode::GONE,
            Json(json!({ "did": inst.did, "removed_at": removed_at })),
        )
            .into_response(),
    )
}

async fn resolve_did_document(
    store: &dyn AgentIdentityStore,
    tenant: &str,
    slug: &str,
) -> Result<Value, Box<Response>> {
    let instance = store
        .get_instance_by_slug(tenant, slug)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get instance: {e}"),
            )
        })?;
    let inst = match instance {
        Some(inst) if inst.status == "active" => inst,
        Some(inst) if inst.status == crate::store::STATUS_REMOVED => {
            return Err(gone(store, &inst).await);
        }
        _ => return Err(err(StatusCode::NOT_FOUND, "agent not found")),
    };
    let (blueprint, profile, keys) = crate::agent_lifecycle::profile::load_parts(store, &inst)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("load agent: {e}"),
            )
        })?;
    let runtime = crate::agent_lifecycle::profile::public_label(
        crate::agent_lifecycle::profile::effective_runtime(blueprint.as_ref(), profile.as_ref()),
    );
    Ok(did_document_for(&inst, &keys, runtime))
}

async fn did_document_handler(
    State(ctx): State<AuthCtx>,
    Path((tenant, slug)): Path<(String, String)>,
) -> Response {
    let store = match identity_store(&ctx) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    if let Some(mut doc) = resolve_human_did_document(ctx.users.as_ref(), &tenant, &slug).await {
        if let Some(console) = ctx.console.as_ref()
            && let Some(orgs) =
                crate::console::orgs::screens::member_of(console.as_ref(), &tenant).await
        {
            doc["memberOf"] = json!(orgs);
        }
        return Json(doc).into_response();
    }
    match resolve_did_document(store.as_ref(), &tenant, &slug).await {
        Ok(doc) => Json(doc).into_response(),
        Err(r) => *r,
    }
}

fn human_did_document(user: &User) -> Value {
    let host = did_host();
    let did = user.did();
    json!({
        "@context": ["https://www.w3.org/ns/did/v1"],
        "id": did,
        "service": [{
            "id": format!("{did}#agentid"),
            "type": "AgentIDService",
            "serviceEndpoint": format!(
                "https://{host}/{}/{}",
                user.id,
                user.did_slug()
            ),
        }],
    })
}

pub(crate) async fn resolve_human_did_document(
    users: &dyn crate::store::UserStore,
    tenant: &str,
    slug: &str,
) -> Option<Value> {
    let user = users.get_user_by_id(tenant).await.ok()??;
    if user.did_slug() == slug {
        Some(human_did_document(&user))
    } else {
        None
    }
}

fn tenant_did_document(user: &User) -> Value {
    let host = did_host();
    let did = format!("did:web:{host}:{}", user.id);
    json!({
        "@context": ["https://www.w3.org/ns/did/v1"],
        "id": did,
        "controller": user.did(),
        "service": [{
            "id": format!("{did}#agentid"),
            "type": "AgentIDTenantService",
            "serviceEndpoint": format!("https://{host}/{}", user.id),
            "agentDidNamespace": format!("did:web:{host}:{}:", user.id),
        }],
    })
}

async fn tenant_did_document_handler(
    State(ctx): State<AuthCtx>,
    Path(tenant): Path<String>,
) -> Response {
    match ctx.users.get_user_by_id(&tenant).await {
        Ok(Some(user)) => return Json(tenant_did_document(&user)).into_response(),
        Ok(None) => {}
        Err(_) => return *err(StatusCode::NOT_FOUND, "not found"),
    }
    let org = match ctx.console.as_ref() {
        Some(store) => crate::console::orgs::screens::live_org(store.as_ref(), &tenant).await,
        None => None,
    };
    match org {
        Some(org) => Json(org_did_document(&org)).into_response(),
        None => *err(StatusCode::NOT_FOUND, "not found"),
    }
}

fn org_did_document(org: &crate::console::orgs::Org) -> Value {
    let host = did_host();
    json!({
        "@context": ["https://www.w3.org/ns/did/v1"],
        "id": org.did,
        "service": [{
            "id": format!("{}#agentid", org.did),
            "type": "AgentIDTenantService",
            "serviceEndpoint": format!("https://{host}/{}", org.tenant_id),
            "agentDidNamespace": format!("{}:", org.did),
        }],
    })
}

#[cfg(test)]
fn agent_card(instance: &AgentInstance, blueprint: &Blueprint) -> Value {
    agent_card_for(instance, blueprint, None)
}

use crate::agent_lifecycle::card::{agent_card_for, signed_agent_card};

/// The A2A JSON-RPC endpoint NeutronID serves for this DID.
pub(crate) fn a2a_url(instance: &AgentInstance) -> String {
    let host = did_host();
    format!(
        "https://{host}/{}/{}/a2a",
        instance.tenant_id, instance.slug
    )
}

/// Blueprint, profile and keys for the public card; a missing blueprint is
/// a server fault.
async fn card_parts(
    store: &dyn AgentIdentityStore,
    instance: &AgentInstance,
) -> Result<
    (
        Blueprint,
        Option<crate::store::AgentProfile>,
        Vec<crate::store::AgentKey>,
    ),
    Box<Response>,
> {
    let (blueprint, profile, keys) = crate::agent_lifecycle::profile::load_parts(store, instance)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("lookup blueprint: {e}"),
            )
        })?;
    let blueprint = blueprint.ok_or_else(|| {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "blueprint missing for instance",
        )
    })?;
    Ok((blueprint, profile, keys))
}

async fn resolve_agent_card(
    store: &dyn AgentIdentityStore,
    tenant: &str,
    slug: &str,
) -> Result<Value, Box<Response>> {
    let instance = store
        .get_instance_by_slug(tenant, slug)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get instance: {e}"),
            )
        })?;
    let instance = match instance {
        Some(inst) if inst.status == "active" => inst,
        Some(inst) if inst.status == crate::store::STATUS_REMOVED => {
            return Err(gone(store, &inst).await);
        }
        _ => return Err(err(StatusCode::NOT_FOUND, "agent not found")),
    };
    let (blueprint, profile, keys) = card_parts(store, &instance).await?;
    Ok(signed_agent_card(
        &instance,
        &blueprint,
        profile.as_ref(),
        &keys,
    ))
}

async fn agent_card_handler(
    State(ctx): State<AuthCtx>,
    Path((tenant, slug)): Path<(String, String)>,
) -> Response {
    let store = match identity_store(&ctx) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    match resolve_agent_card(store.as_ref(), &tenant, &slug).await {
        Ok(card) => Json(card).into_response(),
        Err(r) => *r,
    }
}

/// Public publisher surface: the DID document and the agent card.
/// No caller authentication; both documents are public by design and
/// revoked or unknown agents return a uniform 404.
pub fn publisher_router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    AuthCtx: FromRef<S>,
{
    crate::router::with_fault_references(
        Router::new()
            .route("/{tenant}/did.json", get(tenant_did_document_handler))
            .route("/{tenant}/{slug}/did.json", get(did_document_handler))
            .route("/{tenant}/{slug}/agent-card.json", get(agent_card_handler)),
    )
}

/// Record an owner action on an agent in the tenant audit feed, as the
/// signed-in user who made it.
async fn audit_agent(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    tenant: &str,
    agent: &AgentInstance,
    action: &str,
) {
    #[cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]
    {
        use crate::console::routes::audit::{Event, record};
        let actor = match extract_caller(headers, ctx, keys).await {
            Ok(c) => format!("user:{}", c.user_id),
            Err(_) => return,
        };
        record(
            ctx,
            Event::new(tenant, "agent", action, &actor)
                .agent(&agent.did)
                .subject(&agent.did),
        )
        .await;
    }
    #[cfg(not(all(feature = "auth-oidc-provider", feature = "auth-zanzibar")))]
    let _ = (ctx, keys, headers, tenant, agent, action);
}

#[derive(Debug, Deserialize)]
pub struct RotateKeyBody {
    pub public_key: String,
}

async fn rotate_instance_key(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<RotateKeyBody>,
) -> Response {
    let (tenant, store, user, epoch) = match resolve_with_user(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if !valid_public_key(&body.public_key) {
        return *err(
            StatusCode::BAD_REQUEST,
            "public_key must be base64url(no-pad) ed25519 (32 bytes)",
        );
    }
    let current = match store.get_instance(&tenant, &id).await {
        Ok(Some(row)) => row,
        Ok(None) => return *err(StatusCode::NOT_FOUND, "instance not found"),
        Err(e) => {
            return *err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get instance: {e}"),
            );
        }
    };
    if current.status != "active" {
        return *err(
            StatusCode::CONFLICT,
            "instance is not active; reactivate it before rotating its key",
        );
    }
    if current.custody == crate::store::CUSTODY_ENGINE {
        return *err(
            StatusCode::FORBIDDEN,
            "engine-custodied agent has no client key",
        );
    }
    match store
        .update_instance(
            &tenant,
            &id,
            Some(&body.public_key),
            None,
            Some((&user, epoch)),
        )
        .await
    {
        Ok(true) => match store.get_instance(&tenant, &id).await {
            Ok(Some(row)) => {
                #[cfg(feature = "auth-jwt")]
                crate::agent_lifecycle::record_event(
                    store.as_ref(),
                    &row,
                    "key.replaced_by_owner",
                    &format!("user:{user}"),
                    json!({ "revoked": "all active keys" }),
                )
                .await;
                audit_agent(&ctx, &keys, &headers, &tenant, &row, "key.rotated").await;
                Json(row).into_response()
            }
            Ok(None) => *err(StatusCode::NOT_FOUND, "instance not found"),
            Err(e) => *err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get instance: {e}"),
            ),
        },
        Ok(false) if !matches!(ctx.users.auth_epoch(&user).await, Ok(Some(e)) if e == epoch) => {
            *err(StatusCode::CONFLICT, ACCOUNT_CHANGED)
        }
        Ok(false) => *err(StatusCode::NOT_FOUND, "instance not found"),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("rotate instance key: {e}"),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct SetInstanceStatusBody {
    pub status: String,
}

async fn set_instance_status(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SetInstanceStatusBody>,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if body.status != "active" && body.status != "revoked" {
        return *err(
            StatusCode::BAD_REQUEST,
            "status must be \"active\" or \"revoked\"",
        );
    }
    match store
        .update_instance(&tenant, &id, None, Some(&body.status), None)
        .await
    {
        Ok(true) => match store.get_instance(&tenant, &id).await {
            Ok(Some(row)) => {
                // A revoked agent loses its sessions: refresh tokens are
                // recorded against the instance DID.
                #[cfg(feature = "auth-oidc-provider")]
                if row.status == "revoked"
                    && let Some(provider) = ctx.oidc_provider.as_ref()
                    && let Err(e) = provider.refresh.revoke_for_user(&row.did).await
                {
                    tracing::error!(?e, did = %row.did, "revoke refresh tokens for revoked instance");
                    return *err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "agent revoked but its sessions could not be ended; retry",
                    );
                }
                let action = if row.status == "revoked" {
                    "agent.revoked"
                } else {
                    "agent.reactivated"
                };
                audit_agent(&ctx, &keys, &headers, &tenant, &row, action).await;
                Json(row).into_response()
            }
            Ok(None) => *err(StatusCode::NOT_FOUND, "instance not found"),
            Err(e) => *err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get instance: {e}"),
            ),
        },
        Ok(false) => *err(StatusCode::NOT_FOUND, "instance not found"),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("set instance status: {e}"),
        ),
    }
}

#[cfg(feature = "auth-jwt")]
const TOKEN_STATEMENT_PREFIX: &str = "neutronid-token-exchange/v1";
#[cfg(feature = "auth-jwt")]
const STATEMENT_MAX_SKEW_SECS: i64 = 300;
#[cfg(feature = "auth-jwt")]
const MACHINE_TOKEN_TTL_SECS: i64 = 900;

#[cfg(feature = "auth-jwt")]
#[derive(Debug, Deserialize)]
pub struct MachineTokenBody {
    pub did: String,
    /// Canonical statement the instance key signs:
    /// `neutronid-token-exchange/v1` + newline + did + newline + exp.
    pub statement: String,
    /// Ed25519 signature over the statement, base64url(no-pad).
    pub signature: String,
    /// Which active key signed; without it every active key is tried.
    #[serde(default)]
    pub key_id: Option<String>,
    /// RFC 8707: a service DID. The token's `aud` becomes that DID, and the
    /// statement must be `neutronid-token-exchange/v2\ndid\nresource\nexp`.
    #[serde(default)]
    pub resource: Option<String>,
}

#[cfg(feature = "auth-jwt")]
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct MachineTokenClaims {
    sub: String,
    iss: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aud: Option<String>,
    /// Left out of service-scoped tokens: the service needs only `sub`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tenant_id: Option<String>,
    instance_id: String,
    blueprint_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    grants: Vec<String>,
    /// The key that proved possession; checked on every request so a
    /// rotated or revoked key's tokens stop working at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_key: Option<String>,
    /// RFC 8693 actor chain for delegated tokens, outermost first. Reserved
    /// for biscuit delegation; nothing issues it yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    act: Option<Value>,
    /// Service-audience only: see [`crate::agent_lifecycle::accountable`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    act_for: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tenant_owner: Option<String>,
    iat: u64,
    exp: u64,
}

#[cfg(feature = "auth-jwt")]
fn parse_statement(
    statement: &str,
    did: &str,
    resource: Option<&str>,
    now: i64,
) -> Result<(), Box<Response>> {
    let invalid = || err(StatusCode::BAD_REQUEST, "statement is invalid or expired");
    let lines: Vec<&str> = statement.split('\n').collect();
    let exp_line = match resource {
        None if lines.len() == 3 && lines[0] == TOKEN_STATEMENT_PREFIX && lines[1] == did => {
            lines[2]
        }
        Some(r)
            if lines.len() == 4
                && lines[0] == crate::agent_lifecycle::audience::STATEMENT_V2_PREFIX
                && lines[1] == did
                && lines[2] == r =>
        {
            lines[3]
        }
        _ => return Err(invalid()),
    };
    let exp: i64 = exp_line.trim().parse().map_err(|_| invalid())?;
    if exp <= now || exp > now + STATEMENT_MAX_SKEW_SECS {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(feature = "auth-jwt")]
#[derive(Debug)]
struct ExchangeOutcome {
    token: String,
    grants: Vec<String>,
    tenant_id: String,
    instance_id: String,
    key_id: String,
    expires_in: i64,
}

#[cfg(feature = "auth-jwt")]
pub(crate) fn verify_instance_proof(
    public_key_b64: &str,
    statement: &str,
    signature_b64: &str,
) -> Result<(), Box<Response>> {
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    let proof_failed = || err(StatusCode::BAD_REQUEST, "proof verification failed");
    let corrupt_key = || {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stored public key is invalid",
        )
    };
    let pubkey_bytes = data_encoding::BASE64URL_NOPAD
        .decode(public_key_b64.as_bytes())
        .map_err(|_| corrupt_key())?;
    let pubkey: [u8; 32] = pubkey_bytes
        .as_slice()
        .try_into()
        .map_err(|_| corrupt_key())?;
    let sig_bytes = data_encoding::BASE64URL_NOPAD
        .decode(signature_b64.trim().as_bytes())
        .map_err(|_| proof_failed())?;
    let sig = Signature::from_slice(&sig_bytes).map_err(|_| proof_failed())?;
    let verifying = VerifyingKey::from_bytes(&pubkey).map_err(|_| corrupt_key())?;
    verifying
        .verify(statement.as_bytes(), &sig)
        .map_err(|_| proof_failed())
}

#[cfg(all(test, feature = "auth-jwt"))]
async fn exchange_machine_token(
    store: &dyn AgentIdentityStore,
    jwt: &crate::jwt::JwtConfig,
    did: &str,
    statement: &str,
    signature_b64: &str,
    now: i64,
) -> Result<ExchangeOutcome, Box<Response>> {
    let proof = Proof {
        did,
        statement,
        signature_b64,
        key_id: None,
        resource: None,
    };
    exchange_with_key(store, None, None, jwt, &proof, now).await
}

#[cfg(feature = "auth-jwt")]
struct Proof<'a> {
    did: &'a str,
    statement: &'a str,
    signature_b64: &'a str,
    key_id: Option<&'a str>,
    resource: Option<&'a str>,
}

#[cfg(feature = "auth-jwt")]
async fn exchange_with_key(
    store: &dyn AgentIdentityStore,
    console: Option<&dyn crate::console::ConsoleStore>,
    z: crate::agent_lifecycle::audience::Grants<'_>,
    jwt: &crate::jwt::JwtConfig,
    proof: &Proof<'_>,
    now: i64,
) -> Result<ExchangeOutcome, Box<Response>> {
    let Proof {
        did,
        statement,
        signature_b64,
        key_id,
        resource,
    } = *proof;
    parse_statement(statement, did, resource, now)?;
    let instance = store
        .get_instance_by_did(did)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("lookup instance: {e}"),
            )
        })?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "agent not found"))?;
    if instance.status != "active" {
        return Err(err(StatusCode::FORBIDDEN, "agent instance is not active"));
    }
    if instance.custody == crate::store::CUSTODY_ENGINE {
        return Err(err(
            StatusCode::FORBIDDEN,
            "engine-custodied agent: obtain tokens through OAuth",
        ));
    }
    let keys = store.list_keys(&instance.id).await.map_err(|e| {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("lookup keys: {e}"),
        )
    })?;
    let key =
        crate::agent_lifecycle::proof::verifying_key(&keys, key_id, statement, signature_b64)?;
    let key_id = key.key_id.clone();

    let blueprint = store
        .get_blueprint(&instance.tenant_id, &instance.blueprint_id)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("lookup blueprint: {e}"),
            )
        })?
        .ok_or_else(|| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "blueprint missing for instance",
            )
        })?;

    let cap = match resource {
        Some(r) => crate::agent_lifecycle::audience::authorize(store, z, &instance, r).await?,
        None => None,
    };
    let now_u = now.max(0) as u64;
    let mut exp = now_u + MACHINE_TOKEN_TTL_SECS as u64;
    if let Some(cap) = cap {
        if cap <= now as f64 {
            return Err(crate::agent_lifecycle::audience::invalid_target());
        }
        exp = exp.min(cap as u64);
    }
    let accountable = match resource {
        Some(_) => crate::agent_lifecycle::accountable::accountable(
            console,
            &instance,
            key.added_by.as_deref(),
        )
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("lookup owners: {e}"),
            )
        })?,
        None => Default::default(),
    };
    let claims = MachineTokenClaims {
        sub: did.to_string(),
        iss: jwt.issuer(),
        aud: match resource {
            Some(r) => Some(r.to_string()),
            None => jwt.audience().into_iter().next(),
        },
        tenant_id: resource.is_none().then(|| instance.tenant_id.clone()),
        instance_id: instance.id.clone(),
        blueprint_id: instance.blueprint_id.clone(),
        grants: if resource.is_none() {
            blueprint.grants.clone()
        } else {
            Vec::new()
        },
        agent_key: Some(key_id.clone()),
        act: None,
        act_for: accountable.act_for,
        tenant_owner: accountable.tenant_owner,
        iat: now_u,
        exp,
    };
    let token = jwt.issue(&claims).map_err(|_| {
        err(
            StatusCode::SERVICE_UNAVAILABLE,
            "token issuer not configured",
        )
    })?;
    Ok(ExchangeOutcome {
        token,
        grants: blueprint.grants,
        tenant_id: instance.tenant_id,
        instance_id: instance.id,
        key_id,
        expires_in: exp as i64 - now_u as i64,
    })
}

#[cfg(feature = "auth-jwt")]
async fn exchange_token(
    State(ctx): State<AuthCtx>,
    Json(body): Json<MachineTokenBody>,
) -> Response {
    let store = match identity_store(&ctx) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let jwt = match &ctx.jwt {
        Some(j) => j,
        None => return *err(StatusCode::SERVICE_UNAVAILABLE, "jwt issuer not configured"),
    };
    let now = now_secs() as i64;
    let proof = Proof {
        did: &body.did,
        statement: &body.statement,
        signature_b64: &body.signature,
        key_id: body.key_id.as_deref(),
        resource: body.resource.as_deref(),
    };
    #[cfg(feature = "auth-zanzibar")]
    let z = ctx.zanzibar.as_deref();
    #[cfg(not(feature = "auth-zanzibar"))]
    let z = None;
    match exchange_with_key(store.as_ref(), ctx.console.as_deref(), z, jwt, &proof, now).await {
        Ok(out) => {
            if let Some(console) = ctx.console.as_deref()
                && !matches!(
                    crate::console::tenancy::lifecycle_block(console, &out.tenant_id).await,
                    Ok(None)
                )
            {
                return *err(StatusCode::FORBIDDEN, "the agent's tenant is suspended");
            }
            crate::agent_lifecycle::exchange_audit::succeeded(
                &ctx,
                &body.did,
                &out.tenant_id,
                &out.instance_id,
                &out.key_id,
            )
            .await;
            Json(json!({
                "access_token": out.token,
                "token_type": "Bearer",
                "expires_in": out.expires_in,
                "did": body.did,
                "grants": out.grants,
            }))
            .into_response()
        }
        Err(r) => {
            crate::agent_lifecycle::exchange_audit::refused(
                &ctx,
                store.as_ref(),
                &body.did,
                body.key_id.as_deref(),
                r.status(),
            )
            .await;
            *r
        }
    }
}

#[cfg(feature = "auth-jwt")]
pub use crate::agent_lifecycle::card::CardSignatureBody;

#[cfg(feature = "auth-jwt")]
async fn submit_card_signature(
    store: &dyn AgentIdentityStore,
    did: &str,
    protected: &str,
    signature_b64: &str,
) -> Result<Value, Box<Response>> {
    let instance = store
        .get_instance_by_did(did)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("lookup instance: {e}"),
            )
        })?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "agent not found"))?;
    if instance.status != "active" {
        return Err(err(StatusCode::FORBIDDEN, "agent instance is not active"));
    }
    let (blueprint, profile, keys) = card_parts(store, &instance).await?;
    let current = agent_card_for(&instance, &blueprint, profile.as_ref());
    crate::agent_lifecycle::card::verify_card_jws(did, &current, protected, signature_b64, &keys)
        .map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "signature does not verify over the current card; refetch and re-sign",
        )
    })?;
    store
        .set_card_signature(
            &instance.tenant_id,
            &instance.id,
            signature_b64.trim(),
            protected,
        )
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("store card signature: {e}"),
            )
        })?;
    let mut stored = instance;
    stored.card_signature = Some(signature_b64.trim().to_string());
    stored.card_statement = Some(protected.to_string());
    Ok(signed_agent_card(
        &stored,
        &blueprint,
        profile.as_ref(),
        &keys,
    ))
}

#[cfg(feature = "auth-jwt")]
async fn post_card_signature(
    State(ctx): State<AuthCtx>,
    Json(body): Json<CardSignatureBody>,
) -> Response {
    let store = match identity_store(&ctx) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    match submit_card_signature(store.as_ref(), &body.did, &body.protected, &body.signature).await {
        Ok(card) => Json(card).into_response(),
        Err(r) => *r,
    }
}

#[derive(Debug, Deserialize)]
pub struct InstallBody {
    pub plan: Option<String>,
    pub limits: Option<Value>,
    pub billing_ref: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EntitlementsQuery {
    pub subscriber_tenant: Option<String>,
}

/// The active instance published as a service under `tenant`/`slug`.
pub(crate) async fn active_service(
    store: &dyn AgentIdentityStore,
    tenant: &str,
    slug: &str,
) -> Result<crate::store::AgentInstance, Box<Response>> {
    let service = store
        .get_instance_by_slug(tenant, slug)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("lookup service: {e}"),
            )
        })?;
    let service = match service {
        Some(inst) if inst.status == "active" => inst,
        _ => return Err(err(StatusCode::NOT_FOUND, "service not found")),
    };
    let profile = store.get_profile(&service.id).await.ok().flatten();
    if crate::agent_lifecycle::profile::effective_kind(profile.as_ref())
        != crate::agent_lifecycle::profile::KIND_SERVICE
    {
        return Err(err(StatusCode::NOT_FOUND, "service not found"));
    }
    Ok(service)
}

async fn install_subscription(
    store: &dyn AgentIdentityStore,
    subscriber_tenant: &str,
    service_tenant: &str,
    service_slug: &str,
    terms: InstallBody,
    now: f64,
) -> Result<crate::store::Subscription, Box<Response>> {
    let InstallBody {
        plan,
        limits,
        billing_ref,
    } = terms;
    let service = active_service(store, service_tenant, service_slug).await?;
    let limits = limits.unwrap_or_else(|| json!({}));
    if !limits.is_object() {
        return Err(err(StatusCode::BAD_REQUEST, "limits must be a JSON object"));
    }
    let existing = store
        .list_subscriptions_for_service(&service.did, Some(subscriber_tenant))
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("list subscriptions: {e}"),
            )
        })?;
    if existing.iter().any(|s| s.status == "active") {
        return Err(err(
            StatusCode::CONFLICT,
            "subscription already active for this service",
        ));
    }
    let plan = match plan {
        Some(p) if !blank(&p) => p.trim().to_string(),
        _ => "default".to_string(),
    };
    let subscription = crate::store::Subscription {
        id: format!(
            "sub_{}",
            data_encoding::BASE64URL_NOPAD.encode(&random_bytes::<12>())
        ),
        subscriber_tenant_id: subscriber_tenant.to_string(),
        service_tenant_id: service_tenant.to_string(),
        service_slug: service_slug.to_string(),
        service_did: service.did.clone(),
        plan,
        limits,
        status: "active".to_string(),
        billing_ref,
        created_at: now,
        updated_at: now,
    };
    store
        .create_subscription(&subscription)
        .await
        .map_err(|e| {
            if is_unique_violation(&e) {
                return err(
                    StatusCode::CONFLICT,
                    "subscription already active for this service",
                );
            }
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("create subscription: {e}"),
            )
        })?;
    Ok(subscription)
}

#[cfg(not(any(feature = "backend-postgres", feature = "backend-sqlite")))]
fn is_unique_violation(_: &anyhow::Error) -> bool {
    false
}

#[cfg(any(feature = "backend-postgres", feature = "backend-sqlite"))]
fn is_unique_violation(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<sqlx::Error>()
            .and_then(|s| s.as_database_error())
            .is_some_and(|d| d.is_unique_violation())
    })
}

/// Subscribe `subscriber_tenant` to a service on default terms.
pub(crate) async fn subscribe(
    store: &dyn AgentIdentityStore,
    subscriber_tenant: &str,
    service_tenant: &str,
    service_slug: &str,
) -> Result<crate::store::Subscription, Box<Response>> {
    let terms = InstallBody {
        plan: None,
        limits: None,
        billing_ref: None,
    };
    install_subscription(
        store,
        subscriber_tenant,
        service_tenant,
        service_slug,
        terms,
        now_secs(),
    )
    .await
}

/// Whether `subscriber_tenant` holds a subscription to `service_did` that
/// is not revoked.
pub(crate) async fn has_active_subscription(
    store: &dyn AgentIdentityStore,
    service_did: &str,
    subscriber_tenant: &str,
) -> anyhow::Result<bool> {
    let held = store
        .list_subscriptions_for_service(service_did, Some(subscriber_tenant))
        .await?;
    Ok(held.iter().any(|s| s.status == "active"))
}

async fn revoke_subscription_row(
    store: &dyn AgentIdentityStore,
    subscriber_tenant: &str,
    id: &str,
    now: f64,
) -> Result<crate::store::Subscription, Box<Response>> {
    let existing = store
        .get_subscription(subscriber_tenant, id)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get subscription: {e}"),
            )
        })?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "subscription not found"))?;
    if existing.status != "revoked" {
        store
            .set_subscription_status(subscriber_tenant, id, "revoked", now)
            .await
            .map_err(|e| {
                err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("revoke subscription: {e}"),
                )
            })?;
    }
    store
        .get_subscription(subscriber_tenant, id)
        .await
        .map_err(|e| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("get subscription: {e}"),
            )
        })?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "subscription not found"))
}

fn entitlement_authorized(
    caller_user_id: &str,
    caller_is_machine: bool,
    service: &AgentInstance,
) -> bool {
    if caller_is_machine {
        caller_user_id == service.did
    } else {
        caller_user_id == service.tenant_id
    }
}

async fn install_service_subscription(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path((service_tenant, service_slug)): Path<(String, String)>,
    Json(body): Json<InstallBody>,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match install_subscription(
        store.as_ref(),
        &tenant,
        &service_tenant,
        &service_slug,
        body,
        now_secs(),
    )
    .await
    {
        Ok(subscription) => (StatusCode::CREATED, Json(subscription)).into_response(),
        Err(r) => *r,
    }
}

async fn list_my_subscriptions(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match store.list_subscriptions(&tenant).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("list subscriptions: {e}"),
        ),
    }
}

async fn revoke_subscription(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match revoke_subscription_row(store.as_ref(), &tenant, &id, now_secs()).await {
        Ok(subscription) => Json(subscription).into_response(),
        Err(r) => *r,
    }
}

async fn service_entitlements(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path((service_tenant, service_slug)): Path<(String, String)>,
    Query(query): Query<EntitlementsQuery>,
) -> Response {
    let store = match identity_store(&ctx) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let service = match store
        .get_instance_by_slug(&service_tenant, &service_slug)
        .await
    {
        Ok(Some(inst)) if inst.status == "active" => inst,
        Ok(_) => return *err(StatusCode::NOT_FOUND, "service not found"),
        Err(e) => {
            return *err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("lookup service: {e}"),
            );
        }
    };
    let caller = match extract_caller(&headers, &ctx, &keys).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let caller_is_machine =
        matches!(caller.source, CallerSource::Jwt) && caller.user_id.starts_with("did:web:");
    let caller_id = if caller_is_machine {
        Some(caller.user_id.clone())
    } else {
        crate::console::tenancy::managed_tenant(ctx.console.as_deref(), &headers, &caller.user_id)
            .await
            .ok()
    };
    let allowed = !matches!(caller.source, CallerSource::AdminApiKey)
        && caller_id.is_some_and(|id| entitlement_authorized(&id, caller_is_machine, &service));
    if !allowed {
        return *err(
            StatusCode::FORBIDDEN,
            "entitlements require the service identity or its tenant",
        );
    }
    let subscriber = query.subscriber_tenant.as_deref().filter(|s| !blank(s));
    match store
        .list_subscriptions_for_service(&service.did, subscriber)
        .await
    {
        Ok(rows) => {
            let active: Vec<_> = rows.into_iter().filter(|s| s.status == "active").collect();
            Json(json!({
                "service_did": service.did,
                "entitlements": active,
            }))
            .into_response()
        }
        Err(e) => *err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("list subscriptions: {e}"),
        ),
    }
}

pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    AuthCtx: FromRef<S>,
    AdminApiKeys: FromRef<S>,
{
    let mut r = Router::new()
        .route(
            "/agent-blueprints",
            post(create_blueprint).get(list_blueprints),
        )
        .route("/agent-blueprints/{id}", get(get_blueprint))
        .route("/agent-blueprints/{id}/instances", post(stamp_instance))
        .route("/agent-instances", get(list_instances))
        .route("/agent-instances/{id}", get(get_instance))
        .route(
            "/agent-instances/{id}/rotate-key",
            post(rotate_instance_key),
        )
        .route("/agent-instances/{id}/status", post(set_instance_status))
        .route(
            "/agent-instances/{id}/recovery-bundle",
            get(recovery_bundle),
        )
        .route(
            "/services/{service_tenant}/{service_slug}/install",
            post(install_service_subscription),
        )
        .route(
            "/services/{service_tenant}/{service_slug}/entitlements",
            get(service_entitlements),
        )
        .route("/subscriptions", get(list_my_subscriptions))
        .route("/subscriptions/{id}/revoke", post(revoke_subscription));
    #[cfg(feature = "auth-jwt")]
    {
        r = r.route("/agent-token", post(exchange_token));
        r = r.route("/agent-card-signature", post(post_card_signature));
        r = r.merge(crate::agent_lifecycle::router());
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::str::FromStr;

    fn blueprint(id: &str, tenant: &str) -> Blueprint {
        Blueprint {
            id: id.to_string(),
            tenant_id: tenant.to_string(),
            display_name: "Coding agent".to_string(),
            harness: "claude-code".to_string(),
            default_skills: vec!["work".to_string()],
            transport: "mcp".to_string(),
            grants: vec![],
            policy: json!({}),
            skills_manifest: vec![],
            created_at: 1.0,
            updated_at: 1.0,
        }
    }

    fn instance(id: &str, bp: &str, tenant: &str, slug: &str) -> AgentInstance {
        AgentInstance {
            id: id.to_string(),
            blueprint_id: bp.to_string(),
            tenant_id: tenant.to_string(),
            slug: slug.to_string(),
            display_name: "Paul".to_string(),
            did: agent_did(tenant, slug),
            public_key: data_encoding::BASE64URL_NOPAD.encode(&[3u8; 32]),
            status: "active".to_string(),
            card_signature: None,
            card_statement: None,
            custody: "client".to_string(),
            enrolled_by: None,
            created_at: 2.0,
        }
    }

    #[test]
    fn slug_and_did_shape() {
        let mut seen = HashSet::new();
        for _ in 0..100 {
            let slug = mint_slug();
            assert_eq!(slug.len(), SLUG_LEN);
            assert!(slug.bytes().all(|b| SLUG_ALPHABET.contains(&b)));
            seen.insert(slug);
        }
        assert!(seen.len() > 95);
        assert_eq!(
            agent_did("usr_a", "k7x2q9m4t8zz"),
            "did:web:identity.example.test:usr_a:k7x2q9m4t8zz"
        );
    }

    #[test]
    fn public_key_validation() {
        assert!(valid_public_key(
            &data_encoding::BASE64URL_NOPAD.encode(&[9u8; 32])
        ));
        assert!(!valid_public_key("AAAA"));
        assert!(!valid_public_key("not!base64url"));
    }

    #[cfg(feature = "backend-sqlite")]
    async fn test_pool() -> sqlx::SqlitePool {
        use sqlx::Executor;
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let engine_uri = format!("file:agentid_eng_{suffix}?mode=memory&cache=shared");
        let auth_uri = format!("file:agentid_auth_{suffix}?mode=memory&cache=shared");
        let opts = SqliteConnectOptions::from_str("sqlite::memory:").unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(move |conn, _| {
                let engine_uri = engine_uri.clone();
                let auth_uri = auth_uri.clone();
                Box::pin(async move {
                    conn.execute(format!("ATTACH DATABASE '{engine_uri}' AS engine").as_str())
                        .await?;
                    conn.execute(format!("ATTACH DATABASE '{auth_uri}' AS auth").as_str())
                        .await?;
                    Ok(())
                })
            })
            .connect_with(opts)
            .await
            .expect("connect sqlite");
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS engine.migrations (
                module TEXT NOT NULL, version INTEGER NOT NULL,
                PRIMARY KEY (module, version))",
        )
        .execute(&pool)
        .await
        .expect("engine.migrations");
        crate::schema::migrate_sqlite(&pool).await.expect("migrate");
        for user in ["usr_a", "usr_b"] {
            sqlx::query("INSERT INTO auth.users (id, created_at) VALUES (?, 0.0)")
                .bind(user)
                .execute(&pool)
                .await
                .expect("insert user");
        }
        pool
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn store_isolation_and_slug_uniqueness() {
        let pool = test_pool().await;
        let store = crate::store::SqliteAgentIdentityStore::new(pool);
        store
            .create_blueprint(&blueprint("bpt_a", "usr_a"))
            .await
            .expect("bp a");
        store
            .create_blueprint(&blueprint("bpt_b", "usr_b"))
            .await
            .expect("bp b");

        assert!(
            store
                .get_blueprint("usr_a", "bpt_a")
                .await
                .expect("get a")
                .is_some()
        );
        assert!(
            store
                .get_blueprint("usr_b", "bpt_a")
                .await
                .expect("get cross")
                .is_none()
        );
        assert_eq!(
            store.list_blueprints("usr_b").await.expect("list b").len(),
            1
        );

        let inst_a = instance("inst_a", "bpt_a", "usr_a", "abc123def456");
        store.create_instance(&inst_a).await.expect("inst a");
        assert!(
            store
                .get_instance("usr_a", "inst_a")
                .await
                .expect("get inst")
                .is_some()
        );
        assert!(
            store
                .get_instance("usr_b", "inst_a")
                .await
                .expect("get inst cross")
                .is_none()
        );
        assert_eq!(
            store
                .list_instances("usr_a", Some("bpt_a"))
                .await
                .expect("list inst")
                .len(),
            1
        );

        let dup = instance("inst_dup", "bpt_a", "usr_a", "abc123def456");
        assert!(store.create_instance(&dup).await.is_err());
        let other_tenant = instance("inst_b", "bpt_b", "usr_b", "abc123def456");
        store
            .create_instance(&other_tenant)
            .await
            .expect("same slug other tenant");
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn instance_lookup_by_did() {
        let pool = test_pool().await;
        let store = crate::store::SqliteAgentIdentityStore::new(pool);
        store
            .create_blueprint(&blueprint("bpt_a", "usr_a"))
            .await
            .expect("bp a");
        let inst = instance("inst_a", "bpt_a", "usr_a", "abc123def456");
        store.create_instance(&inst).await.expect("inst a");

        let found = store
            .get_instance_by_did(&inst.did)
            .await
            .expect("lookup by did")
            .expect("instance exists");
        assert_eq!(found.id, "inst_a");
        assert_eq!(found.did, inst.did);
        assert!(
            store
                .get_instance_by_did("did:web:identity.example.test:usr_a:nope00000000")
                .await
                .expect("lookup missing")
                .is_none()
        );
    }

    #[cfg(all(feature = "backend-sqlite", feature = "auth-jwt"))]
    fn jwt_config() -> crate::jwt::JwtConfig {
        let cfg = crate::jwt::JwtConfig::new("assay".to_string(), vec!["assay-engine".to_string()]);
        cfg.set_active(
            crate::jwt::generate_ephemeral_ed25519("kid_test").unwrap(),
            Vec::new(),
        );
        cfg
    }

    #[cfg(all(feature = "backend-sqlite", feature = "auth-jwt"))]
    fn signed_statement(key: &ed25519_dalek::SigningKey, did: &str, exp: i64) -> (String, String) {
        use ed25519_dalek::Signer;
        let statement = format!("{TOKEN_STATEMENT_PREFIX}\n{did}\n{exp}");
        let sig = key.sign(statement.as_bytes());
        (
            statement,
            data_encoding::BASE64URL_NOPAD.encode(&sig.to_bytes()),
        )
    }

    #[cfg(all(feature = "backend-sqlite", feature = "auth-jwt"))]
    fn card_jws(key: &ed25519_dalek::SigningKey, kid: &str, card: &Value) -> (String, String) {
        use ed25519_dalek::Signer;
        let protected = data_encoding::BASE64URL_NOPAD
            .encode(json!({ "alg": "EdDSA", "kid": kid }).to_string().as_bytes());
        let input = crate::agent_lifecycle::card::signing_input(&protected, card);
        let sig = key.sign(input.as_bytes());
        (
            protected,
            data_encoding::BASE64URL_NOPAD.encode(&sig.to_bytes()),
        )
    }

    #[cfg(all(feature = "backend-sqlite", feature = "auth-jwt"))]
    async fn exchange_fixture(
        status: &str,
    ) -> (
        crate::store::SqliteAgentIdentityStore,
        crate::jwt::JwtConfig,
        ed25519_dalek::SigningKey,
        String,
    ) {
        let pool = test_pool().await;
        let store = crate::store::SqliteAgentIdentityStore::new(pool);
        let mut bp = blueprint("bpt_x", "usr_a");
        bp.grants = vec![
            "peg:issues:read".to_string(),
            "peg:issues:write".to_string(),
        ];
        store.create_blueprint(&bp).await.expect("bp x");
        let signing = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let mut inst = instance("inst_x", "bpt_x", "usr_a", "abc123def456");
        inst.public_key =
            data_encoding::BASE64URL_NOPAD.encode(&signing.verifying_key().to_bytes());
        inst.status = status.to_string();
        let did = inst.did.clone();
        store.create_instance(&inst).await.expect("inst x");
        (store, jwt_config(), signing, did)
    }

    #[cfg(all(feature = "backend-sqlite", feature = "auth-jwt"))]
    #[tokio::test]
    async fn exchange_happy_path_mints_machine_token() {
        let (store, jwt, signing, did) = exchange_fixture("active").await;
        // Real clock: jwt.verify checks exp against wall time.
        let now = now_secs() as i64;
        let (statement, sig) = signed_statement(&signing, &did, now + 120);
        let out = exchange_machine_token(&store, &jwt, &did, &statement, &sig, now)
            .await
            .expect("exchange");
        assert_eq!(out.grants.len(), 2);

        let data = jwt
            .verify::<MachineTokenClaims>(&out.token)
            .expect("verify minted token");
        assert_eq!(data.claims.sub, did);
        assert_eq!(data.claims.tenant_id.as_deref(), Some("usr_a"));
        assert_eq!(data.claims.instance_id, "inst_x");
        assert_eq!(data.claims.grants, out.grants);
        assert_eq!(
            data.claims.exp - data.claims.iat,
            MACHINE_TOKEN_TTL_SECS as u64
        );
    }

    #[tokio::test]
    async fn without_a_console_the_tenant_is_its_founders_alone() {
        use crate::agent_lifecycle::accountable::accountable;
        let mut inst = instance("inst_x", "bpt_x", "usr_a", "abc123def456");
        inst.enrolled_by = Some("usr_b".to_string());
        let found = accountable(None, &inst, Some("usr_b")).await.unwrap();
        assert_eq!(found.act_for, None, "only the founder owns the tenant");
        assert_eq!(found.tenant_owner.as_deref(), Some("usr_a"));
        inst.enrolled_by = Some("usr_a".to_string());
        let found = accountable(None, &inst, Some("usr_a")).await.unwrap();
        assert_eq!(found.act_for.as_deref(), Some("usr_a"));
        let found = accountable(None, &inst, Some("usr_b")).await.unwrap();
        assert_eq!(found.act_for, None, "a key the founder did not add");
    }

    #[cfg(all(feature = "backend-sqlite", feature = "auth-jwt"))]
    #[tokio::test]
    async fn exchange_rejects_bad_proof_and_expired_statement() {
        let (store, jwt, signing, did) = exchange_fixture("active").await;
        let now = 1_700_000_000i64;

        let wrong = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let (statement, sig) = signed_statement(&wrong, &did, now + 120);
        let err = exchange_machine_token(&store, &jwt, &did, &statement, &sig, now)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);

        let (statement, sig) = signed_statement(&signing, &did, now - 10);
        let err = exchange_machine_token(&store, &jwt, &did, &statement, &sig, now)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);

        let (statement, sig) = signed_statement(&signing, &did, now + 3600);
        let err = exchange_machine_token(&store, &jwt, &did, &statement, &sig, now)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
    }

    #[cfg(all(feature = "backend-sqlite", feature = "auth-jwt"))]
    #[tokio::test]
    async fn exchange_rejects_revoked_and_unknown_agents() {
        let now = 1_700_000_000i64;
        let (store, jwt, signing, did) = exchange_fixture("revoked").await;
        let (statement, sig) = signed_statement(&signing, &did, now + 120);
        let err = exchange_machine_token(&store, &jwt, &did, &statement, &sig, now)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);

        let unknown = "did:web:identity.example.test:usr_a:zzzzzzzzzzzz";
        let (statement, sig) = signed_statement(&signing, unknown, now + 120);
        let err = exchange_machine_token(&store, &jwt, unknown, &statement, &sig, now)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn instance_key_rotation_and_status() {
        let pool = test_pool().await;
        let store = crate::store::SqliteAgentIdentityStore::new(pool);
        store
            .create_blueprint(&blueprint("bpt_a", "usr_a"))
            .await
            .expect("bp a");
        let inst = instance("inst_a", "bpt_a", "usr_a", "abc123def456");
        store.create_instance(&inst).await.expect("inst a");

        let new_key = data_encoding::BASE64URL_NOPAD.encode(&[9u8; 32]);
        assert!(
            !store
                .update_instance("usr_b", "inst_a", Some(&new_key), None, None)
                .await
                .expect("cross-tenant update")
        );
        assert!(
            store
                .update_instance("usr_a", "inst_a", Some(&new_key), None, None)
                .await
                .expect("rotate")
        );
        let got = store
            .get_instance("usr_a", "inst_a")
            .await
            .expect("get after rotate")
            .expect("instance exists");
        assert_eq!(got.public_key, new_key);
        assert_eq!(got.did, inst.did);
        assert_eq!(got.slug, inst.slug);

        assert!(
            store
                .update_instance("usr_a", "inst_a", None, Some("revoked"), None)
                .await
                .expect("revoke")
        );
        let got = store
            .get_instance("usr_a", "inst_a")
            .await
            .expect("get after revoke")
            .expect("instance exists");
        assert_eq!(got.status, "revoked");
        assert_eq!(got.public_key, new_key);
        assert!(
            !store
                .update_instance("usr_a", "missing", Some(&new_key), None, None)
                .await
                .expect("missing update")
        );
    }

    #[cfg(all(feature = "backend-sqlite", feature = "auth-jwt"))]
    #[tokio::test]
    async fn exchange_uses_rotated_key_only() {
        let (store, jwt, signing, did) = exchange_fixture("active").await;
        let rotated = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let pub9 = data_encoding::BASE64URL_NOPAD.encode(&rotated.verifying_key().to_bytes());
        assert!(
            store
                .update_instance("usr_a", "inst_x", Some(&pub9), None, None)
                .await
                .expect("rotate")
        );
        let now = 1_700_000_000i64;

        let (statement, sig) = signed_statement(&signing, &did, now + 120);
        let err = exchange_machine_token(&store, &jwt, &did, &statement, &sig, now)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);

        let (statement, sig) = signed_statement(&rotated, &did, now + 120);
        exchange_machine_token(&store, &jwt, &did, &statement, &sig, now)
            .await
            .expect("rotated key exchanges");
    }

    fn manifest_entry() -> SkillManifestEntry {
        SkillManifestEntry {
            name: "pdf-tools".to_string(),
            source: "https://example.invalid/skills.git".to_string(),
            r#ref: "abc123".to_string(),
            harness: None,
        }
    }

    #[test]
    fn skills_manifest_validation() {
        assert!(validate_skills_manifest(&[]).is_ok());
        assert!(validate_skills_manifest(&[manifest_entry()]).is_ok());
        let mut bad = manifest_entry();
        bad.name = "  ".to_string();
        assert!(validate_skills_manifest(&[bad]).is_err());
        let mut bad = manifest_entry();
        bad.source = String::new();
        assert!(validate_skills_manifest(&[bad]).is_err());
        let many: Vec<SkillManifestEntry> = (0..=MAX_SKILLS_MANIFEST_ENTRIES)
            .map(|_| manifest_entry())
            .collect();
        assert!(validate_skills_manifest(&many).is_err());
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn skills_manifest_roundtrip() {
        let pool = test_pool().await;
        let store = crate::store::SqliteAgentIdentityStore::new(pool);
        let mut bp = blueprint("bpt_a", "usr_a");
        bp.skills_manifest = vec![manifest_entry()];
        store.create_blueprint(&bp).await.expect("bp a");
        let got = store
            .get_blueprint("usr_a", "bpt_a")
            .await
            .expect("get bp")
            .expect("blueprint exists");
        assert_eq!(got.skills_manifest, bp.skills_manifest);
    }

    struct FakeReader {
        mode: &'static str,
        payload: Option<String>,
    }

    #[async_trait::async_trait]
    impl RecoveryProfileReader for FakeReader {
        async fn read_profile(
            &self,
            _realm: &str,
            _instance_id: &str,
        ) -> Result<Option<String>, ProfileReadError> {
            match self.mode {
                "sealed" => Err(ProfileReadError::Sealed),
                "backend" => Err(ProfileReadError::Backend(anyhow::anyhow!("boom"))),
                _ => Ok(self.payload.clone()),
            }
        }
    }

    #[cfg(feature = "backend-sqlite")]
    async fn bundle_fixture() -> crate::store::SqliteAgentIdentityStore {
        let pool = test_pool().await;
        let store = crate::store::SqliteAgentIdentityStore::new(pool);
        let mut bp = blueprint("bpt_a", "usr_a");
        bp.skills_manifest = vec![manifest_entry()];
        store.create_blueprint(&bp).await.expect("bp a");
        let inst = instance("inst_a", "bpt_a", "usr_a", "abc123def456");
        store.create_instance(&inst).await.expect("inst a");
        store
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn recovery_bundle_profile_outcomes() {
        let store = bundle_fixture().await;

        let reader = FakeReader {
            mode: "ok",
            payload: Some("{\"mcp\":true}".to_string()),
        };
        let bundle = build_recovery_bundle(&store, Some(&reader), "usr_a", "inst_a")
            .await
            .expect("bundle ok");
        assert_eq!(bundle["profile_present"], json!(true));
        assert_eq!(bundle["profile"]["mcp"], json!(true));
        assert!(bundle["profile_error"].is_null());
        assert_eq!(
            bundle["blueprint"]["skills_manifest"][0]["name"],
            json!("pdf-tools")
        );
        assert_eq!(
            bundle["instance"]["did"],
            json!("did:web:identity.example.test:usr_a:abc123def456")
        );

        let reader = FakeReader {
            mode: "sealed",
            payload: None,
        };
        let bundle = build_recovery_bundle(&store, Some(&reader), "usr_a", "inst_a")
            .await
            .expect("bundle sealed still returns");
        assert_eq!(bundle["profile_present"], json!(false));
        assert_eq!(bundle["profile_error"], json!("sealed"));

        let reader = FakeReader {
            mode: "ok",
            payload: None,
        };
        let bundle = build_recovery_bundle(&store, Some(&reader), "usr_a", "inst_a")
            .await
            .expect("bundle not found");
        assert_eq!(bundle["profile_error"], json!("not_found"));

        let reader = FakeReader {
            mode: "ok",
            payload: Some("x".repeat(PROFILE_MAX_BYTES + 1)),
        };
        let bundle = build_recovery_bundle(&store, Some(&reader), "usr_a", "inst_a")
            .await
            .expect("bundle too large");
        assert_eq!(bundle["profile_error"], json!("too_large"));
        assert!(bundle["profile"].is_null());

        let bundle = build_recovery_bundle(&store, None, "usr_a", "inst_a")
            .await
            .expect("bundle unavailable");
        assert_eq!(bundle["profile_error"], json!("unavailable"));

        let err = build_recovery_bundle(&store, None, "usr_b", "inst_a")
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn did_document_shape() {
        let inst = instance("inst_a", "bpt_a", "usr_a", "abc123def456");
        let doc = did_document(&inst);
        assert_eq!(
            doc["id"],
            json!("did:web:identity.example.test:usr_a:abc123def456")
        );
        let jwk = &doc["assertionMethod"][0]["publicKeyJwk"];
        assert_eq!(jwk["kty"], json!("OKP"));
        assert_eq!(jwk["crv"], json!("Ed25519"));
        assert_eq!(jwk["x"], json!(inst.public_key));
        assert_eq!(
            doc["service"][0]["serviceEndpoint"],
            json!("https://identity.example.test/usr_a/abc123def456/did.json")
        );
        assert_eq!(doc["service"][1]["type"], json!("A2AAgentCard"));
        assert_eq!(
            doc["service"][1]["serviceEndpoint"],
            json!("https://identity.example.test/usr_a/abc123def456/agent-card.json")
        );
    }

    #[test]
    fn human_and_tenant_did_document_shapes() {
        let user = User {
            id: "usr_a".to_string(),
            email: Some("alice@example.com".to_string()),
            email_verified: true,
            display_name: Some("Alice".to_string()),
            created_at: 0.0,
            did_slug: None,
        };
        let human = human_did_document(&user);
        assert_eq!(
            human["id"],
            json!("did:web:identity.example.test:usr_a:alice")
        );
        assert_eq!(
            human["service"][0]["serviceEndpoint"],
            json!("https://identity.example.test/usr_a/alice")
        );
        let tenant = tenant_did_document(&user);
        assert_eq!(tenant["id"], json!("did:web:identity.example.test:usr_a"));
        assert_eq!(
            tenant["controller"],
            json!("did:web:identity.example.test:usr_a:alice")
        );
        assert_eq!(
            tenant["service"][0]["agentDidNamespace"],
            json!("did:web:identity.example.test:usr_a:")
        );
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn did_publisher_resolution() {
        let store = bundle_fixture().await;
        let doc = resolve_did_document(&store, "usr_a", "abc123def456")
            .await
            .expect("active agent resolves");
        assert_eq!(
            doc["id"],
            json!("did:web:identity.example.test:usr_a:abc123def456")
        );

        store
            .update_instance("usr_a", "inst_a", None, Some("revoked"), None)
            .await
            .expect("revoke");
        let err = resolve_did_document(&store, "usr_a", "abc123def456")
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);

        let err = resolve_did_document(&store, "usr_b", "abc123def456")
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
        let err = resolve_did_document(&store, "usr_a", "zzzzzzzzzzzz")
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn agent_card_shape() {
        let bp = blueprint("bpt_a", "usr_a");
        let inst = instance("inst_a", "bpt_a", "usr_a", "abc123def456");
        let card = agent_card(&inst, &bp);
        assert_eq!(card["name"], json!("Paul"));
        assert_ne!(card["name"], json!("abc123def456"));
        assert_eq!(card["description"], json!("claude-code"));
        assert_eq!(
            card["skills"],
            json!([{ "id": "work", "name": "work", "description": "work", "tags": [] }])
        );
        assert_eq!(
            card["supportedInterfaces"],
            json!([{
                "url": "https://identity.example.test/usr_a/abc123def456/a2a",
                "protocolBinding": "JSONRPC",
                "protocolVersion": "1.0",
            }])
        );
        assert_eq!(card["capabilities"]["pushNotifications"], json!(true));
        assert_eq!(card["capabilities"]["streaming"], json!(false));
        assert!(card["capabilities"].get("transport").is_none());
        assert!(card.get("extensions").is_none());
        let did_ext = &card["capabilities"]["extensions"][1];
        assert_eq!(
            did_ext["uri"],
            json!("https://identity.example.test/ext/did/v1")
        );
        assert_eq!(
            did_ext["params"]["did"],
            json!("did:web:identity.example.test:usr_a:abc123def456")
        );
        assert_eq!(did_ext["params"]["transport"], json!("mcp"));
        assert!(card.get("iconUrl").is_none());
        assert!(card.get("signatures").is_none());
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn card_publisher_resolution() {
        let store = bundle_fixture().await;
        let card = resolve_agent_card(&store, "usr_a", "abc123def456")
            .await
            .expect("active agent resolves");
        assert_eq!(card["name"], json!("Paul"));
        assert_eq!(card["skills"][0]["name"], json!("pdf-tools"));
        assert!(card.get("signatures").is_none());

        store
            .update_instance("usr_a", "inst_a", None, Some("revoked"), None)
            .await
            .expect("revoke");
        let err = resolve_agent_card(&store, "usr_a", "abc123def456")
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
        let err = resolve_agent_card(&store, "usr_b", "abc123def456")
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
        let err = resolve_agent_card(&store, "usr_a", "zzzzzzzzzzzz")
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    #[cfg(all(feature = "backend-sqlite", feature = "auth-jwt"))]
    #[tokio::test]
    async fn card_signature_submission_flow() {
        let (store, _jwt, signing, did) = exchange_fixture("active").await;
        let card0 = resolve_agent_card(&store, "usr_a", "abc123def456")
            .await
            .expect("unsigned card resolves");
        let kid = format!("{did}#key-1");

        let wrong = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let (protected, sig) = card_jws(&wrong, &kid, &card0);
        let err = submit_card_signature(&store, &did, &protected, &sig)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);

        let (protected, sig) = card_jws(&signing, &format!("{did}#key-9"), &card0);
        let err = submit_card_signature(&store, &did, &protected, &sig)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST, "unknown kid");

        let mut tampered = card0.clone();
        tampered["name"] = json!("Paull");
        let (protected, sig) = card_jws(&signing, &kid, &tampered);
        let err = submit_card_signature(&store, &did, &protected, &sig)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);

        let (protected, sig) = card_jws(&signing, &kid, &card0);
        let signed = submit_card_signature(&store, &did, &protected, &sig)
            .await
            .expect("valid signature accepted");
        assert_eq!(
            signed["signatures"],
            json!([{ "protected": protected, "signature": sig }])
        );

        let resolved = resolve_agent_card(&store, "usr_a", "abc123def456")
            .await
            .expect("signed card resolves");
        assert_eq!(resolved["signatures"][0]["signature"], json!(sig));
        let (_, resigned) = card_jws(&signing, &kid, &resolved);
        assert_eq!(
            resigned, sig,
            "signatures are excluded from the signing input"
        );

        let new_key = data_encoding::BASE64URL_NOPAD.encode(&wrong.verifying_key().to_bytes());
        store
            .update_instance("usr_a", "inst_x", Some(&new_key), None, None)
            .await
            .expect("rotate key");
        let rotated = store
            .get_instance("usr_a", "inst_x")
            .await
            .expect("get instance")
            .expect("instance present");
        assert!(rotated.card_signature.is_none());
        let after = resolve_agent_card(&store, "usr_a", "abc123def456")
            .await
            .expect("card resolves after rotation");
        assert!(after.get("signatures").is_none());
    }

    #[cfg(feature = "backend-sqlite")]
    async fn store_with_service() -> (crate::store::SqliteAgentIdentityStore, AgentInstance) {
        let store = bundle_fixture().await;
        let mut svc = instance("inst_svc", "bpt_a", "usr_b", "peg000000001");
        svc.did = "did:web:identity.example.test:usr_b:peg000000001".to_string();
        store.create_instance(&svc).await.expect("service instance");
        use crate::store::lifecycle::AgentLifecycleStore;
        let kind = crate::store::lifecycle::ProfileUpdate {
            kind: Some("service".to_string()),
            ..Default::default()
        };
        store
            .patch_profile(&svc.id, &svc.tenant_id, &kind, 0.0)
            .await
            .expect("service kind");
        (store, svc)
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn subscription_install_rules() {
        let (store, svc) = store_with_service().await;

        let bad_limits = install_subscription(
            &store,
            "usr_a",
            "usr_b",
            "peg000000001",
            InstallBody {
                plan: None,
                limits: Some(json!([1, 2])),
                billing_ref: None,
            },
            1000.0,
        )
        .await
        .unwrap_err();
        assert_eq!(bad_limits.status(), StatusCode::BAD_REQUEST);

        let unknown = install_subscription(
            &store,
            "usr_a",
            "usr_b",
            "zzzzzzzzzzzz",
            InstallBody {
                plan: None,
                limits: None,
                billing_ref: None,
            },
            1000.0,
        )
        .await
        .unwrap_err();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

        let sub = install_subscription(
            &store,
            "usr_a",
            "usr_b",
            "peg000000001",
            InstallBody {
                plan: Some("team".to_string()),
                limits: Some(json!({ "seats": 5 })),
                billing_ref: Some("cus_1".to_string()),
            },
            1000.0,
        )
        .await
        .expect("install succeeds");
        assert_eq!(sub.status, "active");
        assert_eq!(sub.plan, "team");
        assert_eq!(sub.limits, json!({ "seats": 5 }));
        assert_eq!(
            sub.service_did,
            "did:web:identity.example.test:usr_b:peg000000001"
        );
        assert_eq!(sub.billing_ref.as_deref(), Some("cus_1"));

        let dup = install_subscription(
            &store,
            "usr_a",
            "usr_b",
            "peg000000001",
            InstallBody {
                plan: None,
                limits: None,
                billing_ref: None,
            },
            1001.0,
        )
        .await
        .unwrap_err();
        assert_eq!(dup.status(), StatusCode::CONFLICT);

        assert!(entitlement_authorized(&svc.did, true, &svc));
        assert!(!entitlement_authorized(
            "did:web:identity.example.test:usr_b:other000001",
            true,
            &svc
        ));
        assert!(entitlement_authorized("usr_b", false, &svc));
        assert!(!entitlement_authorized("usr_a", false, &svc));
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn subscription_revoke_and_reinstall() {
        let (store, svc) = store_with_service().await;
        let sub = install_subscription(
            &store,
            "usr_a",
            "usr_b",
            "peg000000001",
            InstallBody {
                plan: None,
                limits: None,
                billing_ref: None,
            },
            1000.0,
        )
        .await
        .expect("install succeeds");

        assert_eq!(
            store
                .list_subscriptions("usr_a")
                .await
                .expect("list mine")
                .len(),
            1
        );
        assert!(
            store
                .list_subscriptions("usr_b")
                .await
                .expect("list other")
                .is_empty()
        );
        assert!(
            store
                .get_subscription("usr_b", &sub.id)
                .await
                .expect("get as other")
                .is_none()
        );

        let foreign = revoke_subscription_row(&store, "usr_b", &sub.id, 1002.0)
            .await
            .unwrap_err();
        assert_eq!(foreign.status(), StatusCode::NOT_FOUND);

        let revoked = revoke_subscription_row(&store, "usr_a", &sub.id, 1002.0)
            .await
            .expect("revoke succeeds");
        assert_eq!(revoked.status, "revoked");
        assert_eq!(revoked.updated_at, 1002.0);

        let again = install_subscription(
            &store,
            "usr_a",
            "usr_b",
            "peg000000001",
            InstallBody {
                plan: None,
                limits: None,
                billing_ref: None,
            },
            1003.0,
        )
        .await
        .expect("reinstall after revoke");
        assert_ne!(again.id, sub.id);
        assert_eq!(again.plan, "default");

        let active: Vec<_> = store
            .list_subscriptions_for_service(&svc.did, Some("usr_a"))
            .await
            .expect("list for service")
            .into_iter()
            .filter(|s| s.status == "active")
            .collect();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, again.id);
    }
}
