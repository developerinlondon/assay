//! Profile reads and updates by the agent itself and by its owner, the
//! audit trail, private service endpoints, and bearer `whoami`.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::profile::{self, ProfilePatch, empty_profile, record_for};
use super::proof::{AgentTokenClaims, agent_caller, is_agent_did, live_agent};
use super::{internal, record_event, respond};
use crate::agent_identity::{err, identity_store, now_secs, resolve, resolve_actor};
use crate::ctx::AuthCtx;
use crate::gate::{CallerSource, extract_caller};
use crate::state::AdminApiKeys;
use crate::store::lifecycle::EventQuery;
use crate::store::{AgentIdentityStore, AgentInstance, is_legacy_did};

pub(super) async fn owned_instance(
    store: &dyn AgentIdentityStore,
    tenant: &str,
    id: &str,
) -> Result<AgentInstance, Box<Response>> {
    store
        .get_instance(tenant, id)
        .await
        .map_err(|e| internal("get instance", e))?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "instance not found"))
}

async fn update_profile(
    store: &dyn AgentIdentityStore,
    instance: &AgentInstance,
    patch: ProfilePatch,
    actor: &str,
) -> Result<Value, Box<Response>> {
    if patch.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "nothing to update"));
    }
    let update = patch
        .validate()
        .map_err(|m| err(StatusCode::BAD_REQUEST, &m))?;
    apply_update(store, instance, update, actor).await
}

pub(super) async fn apply_update(
    store: &dyn AgentIdentityStore,
    instance: &AgentInstance,
    update: crate::store::lifecycle::ProfileUpdate,
    actor: &str,
) -> Result<Value, Box<Response>> {
    let before = store
        .get_profile(&instance.id)
        .await
        .map_err(|e| internal("get profile", e))?
        .unwrap_or_else(|| empty_profile(instance));
    let after = update.applied_to(before.clone());
    if after == before {
        return record_for(store, instance)
            .await
            .map_err(|e| internal("load record", e));
    }
    store
        .patch_profile(&instance.id, &instance.tenant_id, &update, now_secs())
        .await
        .map_err(|e| internal("store profile", e))?;
    record_event(
        store,
        instance,
        "profile.updated",
        actor,
        json!({ "before": before, "after": after }),
    )
    .await;
    record_for(store, instance)
        .await
        .map_err(|e| internal("load record", e))
}

pub async fn get_self(State(ctx): State<AuthCtx>, headers: HeaderMap) -> Response {
    let agent = match agent_caller(&ctx, &headers).await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let store = match identity_store(&ctx) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    respond(
        record_for(store.as_ref(), &agent.instance)
            .await
            .map_err(|e| internal("load record", e)),
    )
}

/// The target is the token's own DID; the body cannot name another agent.
pub async fn patch_self(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Json(patch): Json<ProfilePatch>,
) -> Response {
    let agent = match agent_caller(&ctx, &headers).await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    if patch.kind.is_some() || patch.service_endpoints.is_some() {
        return *err(
            StatusCode::FORBIDDEN,
            "kind and service_endpoints are set by the owner",
        );
    }
    let store = match identity_store(&ctx) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let actor = agent.instance.did.clone();
    respond(update_profile(store.as_ref(), &agent.instance, patch, &actor).await)
}

pub async fn patch_instance(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(patch): Json<ProfilePatch>,
) -> Response {
    let (tenant, store, actor) = match resolve_actor(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let instance = match owned_instance(store.as_ref(), &tenant, &id).await {
        Ok(i) => i,
        Err(r) => return *r,
    };
    respond(update_profile(store.as_ref(), &instance, patch, &actor).await)
}

#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    pub limit: Option<i64>,
    /// Event id from the previous page; returns older events only.
    pub before: Option<String>,
    pub event: Option<String>,
}

pub async fn list_events(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if let Err(r) = owned_instance(store.as_ref(), &tenant, &id).await {
        return *r;
    }
    let q = EventQuery {
        limit: query.limit.unwrap_or(50).clamp(1, 200),
        before: query.before.filter(|b| !b.is_empty()),
        event: query.event.filter(|e| !e.is_empty()),
    };
    match store.list_events(&tenant, &id, &q).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => *internal("list events", e),
    }
}

/// The tenant a caller acts for: an agent's tenant (engine-issued tokens
/// only), or a signed-in user. The admin key has no tenant.
pub(super) async fn caller_tenant(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
) -> Result<String, Box<Response>> {
    if let Some(token) = crate::gate::bearer_token(headers)
        && let Some(jwt) = ctx.jwt.as_ref()
        && let Ok(data) = jwt.verify::<AgentTokenClaims>(token)
        && (is_agent_did(&data.claims.sub) || is_legacy_did(&data.claims.sub))
    {
        return live_agent(ctx, &data.claims)
            .await?
            .map(|a| a.instance.tenant_id)
            .ok_or_else(|| err(StatusCode::FORBIDDEN, "unknown agent"));
    }
    let caller = extract_caller(headers, ctx, keys).await?;
    if caller.source == CallerSource::AdminApiKey || caller.user_id.starts_with("did:") {
        return Err(err(
            StatusCode::FORBIDDEN,
            "service endpoints need an agent or user identity",
        ));
    }
    crate::console::tenancy::managed_tenant(ctx.console.as_deref(), headers, &caller.user_id).await
}

/// Private endpoints of a service, for its own tenant and for tenants with
/// an active subscription to it.
pub async fn service_endpoints(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path((service_tenant, service_slug)): Path<(String, String)>,
) -> Response {
    let store = match identity_store(&ctx) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let tenant = match caller_tenant(&headers, &ctx, &keys).await {
        Ok(t) => t,
        Err(r) => return *r,
    };
    let service = match store
        .get_instance_by_slug(&service_tenant, &service_slug)
        .await
    {
        Ok(Some(inst)) if inst.status == "active" => inst,
        Ok(_) => return *err(StatusCode::NOT_FOUND, "service not found"),
        Err(e) => return *internal("lookup service", e),
    };
    let profile = match store.get_profile(&service.id).await {
        Ok(p) => p,
        Err(e) => return *internal("get profile", e),
    };
    if profile::effective_kind(profile.as_ref()) != profile::KIND_SERVICE {
        return *err(StatusCode::NOT_FOUND, "service not found");
    }
    let entitled = tenant == service.tenant_id
        || match store.subscription_approved(&service.did, &tenant).await {
            Ok(approved) => approved,
            Err(e) => return *internal("check subscription", e),
        };
    if !entitled {
        return *err(
            StatusCode::FORBIDDEN,
            "no subscription to this service approved by its owner",
        );
    }
    Json(json!({
        "service_did": service.did,
        "endpoints": profile.map(|p| p.service_endpoints).unwrap_or_default(),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalBody {
    pub approved: bool,
}

/// The service owner approves or withdraws approval of one subscription to
/// one of its services. Only approved subscriptions see private endpoints.
pub async fn set_subscription_approval(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<ApprovalBody>,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match store
        .set_subscription_approval(&tenant, &id, body.approved, now_secs())
        .await
    {
        Ok(true) => {
            tracing::info!(
                target: "assay_auth::audit",
                event = "subscription.approval",
                subscription = %id,
                actor = %tenant,
                approved = body.approved,
            );
            Json(json!({ "id": id, "approved": body.approved })).into_response()
        }
        Ok(false) => *err(StatusCode::NOT_FOUND, "active subscription not found"),
        Err(e) => *internal("set approval", e),
    }
}

pub enum BearerIdentity {
    Agent(Value),
    User(String),
}

/// `whoami` for a bearer token issued by this engine: the live agent it
/// names, or the user id for a user token.
pub async fn bearer_identity(
    ctx: &AuthCtx,
    headers: &HeaderMap,
) -> Option<Result<BearerIdentity, Box<Response>>> {
    let token = crate::gate::bearer_token(headers)?;
    let unauthorized = || err(StatusCode::UNAUTHORIZED, "invalid token");
    let Some(jwt) = ctx.jwt.as_ref() else {
        return Some(Err(unauthorized()));
    };
    let Ok(data) = jwt.verify::<AgentTokenClaims>(token) else {
        return Some(Err(unauthorized()));
    };
    if !is_agent_did(&data.claims.sub) && !is_legacy_did(&data.claims.sub) {
        return Some(Ok(BearerIdentity::User(data.claims.sub)));
    }
    Some(agent_whoami(ctx, &data.claims).await)
}

async fn agent_whoami(
    ctx: &AuthCtx,
    claims: &AgentTokenClaims,
) -> Result<BearerIdentity, Box<Response>> {
    let agent = live_agent(ctx, claims)
        .await?
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "unknown agent"))?;
    let store = identity_store(ctx)?;
    let (blueprint, prof, _) = profile::load_parts(store.as_ref(), &agent.instance)
        .await
        .map_err(|e| internal("load agent", e))?;
    let i = &agent.instance;
    let runtime = profile::effective_runtime(blueprint.as_ref(), prof.as_ref());
    Ok(BearerIdentity::Agent(json!({
        "principal": "agent",
        "kind": profile::effective_kind(prof.as_ref()),
        "did": i.did,
        "org_id": i.tenant_id,
        "org": i.tenant_id,
        "instance_id": i.id,
        "display_name": i.display_name,
        "status": i.status,
        "harness": runtime,
        "runtime": runtime,
        "transport": profile::effective_transport(blueprint.as_ref(), prof.as_ref()),
        "model_backends": prof.map(|p| p.model_backends).unwrap_or_default(),
        "key_id": agent.key_id,
    })))
}
