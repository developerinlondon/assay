//! The services screen: services this Org publishes (its agents marked
//! `service`, each with its own DID), services it subscribes to, and the
//! directory of every published service. Subscribing and cancelling go
//! through the existing install and subscription routes.

use crate::console::orgs::screens::OrgScreensStore;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::audit::{Event, record};
use super::super::owner::{account_changed, caller_at_epoch};
use super::super::{
    Access, Caller, Reply, caller, console_store, fail, flatten, internal, now_secs,
};
use super::agent_joins::house_blueprint;
use crate::agent_identity::{
    agent_did, create_instance_as, identity_store, random_bytes, require_public_key,
};
use crate::agent_lifecycle::profile::KIND_SERVICE;
use crate::console::orgs::screens::ServiceListing;
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;
use crate::store::lifecycle::ProfileUpdate;
use crate::store::{AgentIdentityStore, AgentInstance, CUSTODY_CLIENT};

const MAX_NAME_CHARS: usize = 80;

fn valid_slug(slug: &str) -> bool {
    let mut chars = slug.chars();
    (2..=32).contains(&slug.len())
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

async fn subscriber_count(
    store: &dyn AgentIdentityStore,
    did: &str,
) -> Result<usize, Box<Response>> {
    Ok(store
        .list_subscriptions_for_service(did, None)
        .await
        .map_err(|e| internal("list subscribers", e))?
        .iter()
        .filter(|s| s.status == "active")
        .count())
}

async fn listing(ctx: &AuthCtx) -> Result<Vec<ServiceListing>, Box<Response>> {
    console_store(ctx)?
        .service_directory()
        .await
        .map_err(|e| internal("service directory", e))
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(list_inner(&ctx, &keys, &headers).await)
}

async fn list_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap) -> Reply {
    let me = caller(headers, ctx, keys, Access::Member).await?;
    let identity = identity_store(ctx)?;
    let mut published = Vec::new();
    for s in listing(ctx)
        .await?
        .into_iter()
        .filter(|s| s.tenant_id == me.tenant_id)
    {
        let subscribers = subscriber_count(identity.as_ref(), &s.did).await?;
        let mut v = json!(s);
        v["subscribers"] = json!(subscribers);
        published.push(v);
    }
    let subscribed: Vec<Value> = identity
        .list_subscriptions(&me.tenant_id)
        .await
        .map_err(|e| internal("list subscriptions", e))?
        .into_iter()
        .filter(|s| s.status != "revoked")
        .map(|s| json!(s))
        .collect();
    Ok(Json(json!({ "published": published, "subscribed": subscribed })).into_response())
}

/// Every published service, marked when this Org runs or subscribes to it.
pub async fn directory(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let me = caller(&headers, &ctx, &keys, Access::Member).await?;
            let mine = identity_store(&ctx)?
                .list_subscriptions(&me.tenant_id)
                .await
                .map_err(|e| internal("list subscriptions", e))?;
            let services: Vec<Value> = listing(&ctx)
                .await?
                .into_iter()
                .map(|s| {
                    let subscribed = mine
                        .iter()
                        .any(|m| m.service_did == s.did && m.status != "revoked");
                    let own = s.tenant_id == me.tenant_id;
                    let mut v = json!(s);
                    v["own"] = json!(own);
                    v["subscribed"] = json!(subscribed);
                    v
                })
                .collect();
            Ok(Json(json!({ "services": services })).into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
pub struct AddBody {
    pub name: String,
    /// The last part of the service's DID; lowercase letters, digits, `-`.
    pub slug: String,
    pub public_key: String,
}

/// Register a service: an agent of this Org under a chosen slug, so its
/// DID is `did:web:<domain>:<org>:<slug>`, marked `service`.
pub async fn add(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<AddBody>,
) -> Response {
    flatten(add_inner(&ctx, &keys, &headers, body).await)
}

async fn add_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: AddBody,
) -> Reply {
    let (me, epoch) = caller_at_epoch(headers, ctx, keys, Access::Admin).await?;
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "name must be 1 to 80 characters",
        ));
    }
    if !valid_slug(&body.slug) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "slug must be 2 to 32 lowercase letters, digits or -, starting with a letter",
        ));
    }
    let founder = ctx
        .users
        .get_user_by_id(&me.tenant_id)
        .await
        .map_err(|e| internal("load founder", e))?;
    if founder.is_some_and(|u| u.did_slug() == body.slug) {
        return Err(fail(StatusCode::CONFLICT, "that slug is taken in this Org"));
    }
    require_public_key(&body.public_key)?;
    let identity = identity_store(ctx)?;
    let bp = house_blueprint(identity.as_ref(), &me.tenant_id, "svc", "Services")
        .await
        .map_err(|e| internal("services blueprint", e))?;
    let inst = AgentInstance {
        id: format!(
            "inst_{}",
            data_encoding::BASE64URL_NOPAD.encode(&random_bytes::<12>())
        ),
        blueprint_id: bp,
        tenant_id: me.tenant_id.clone(),
        did: agent_did(&me.tenant_id, &body.slug),
        slug: body.slug.clone(),
        display_name: name.to_string(),
        public_key: body.public_key.clone(),
        status: "active".to_string(),
        card_signature: None,
        card_statement: None,
        custody: CUSTODY_CLIENT.to_string(),
        enrolled_by: Some(me.user_id.clone()),
        created_at: now_secs(),
    };
    match create_instance_as(identity.as_ref(), &inst, epoch).await {
        Ok(true) => {}
        Ok(false) => return Err(account_changed()),
        Err(e) if taken(&e) => {
            return Err(fail(StatusCode::CONFLICT, "that slug is taken in this Org"));
        }
        Err(e) => return Err(internal("create service", e)),
    }
    set_kind(identity.as_ref(), &inst, KIND_SERVICE).await?;
    service_event(ctx, &me, "service.add", &inst).await;
    let out = json!({
        "tenant_id": inst.tenant_id,
        "instance_id": inst.id,
        "slug": inst.slug,
        "did": inst.did,
        "display_name": inst.display_name,
        "subscribers": 0,
    });
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

fn taken(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}");
    text.contains("UNIQUE") || text.contains("duplicate key")
}

async fn set_kind(
    store: &dyn AgentIdentityStore,
    inst: &AgentInstance,
    kind: &str,
) -> Result<(), Box<Response>> {
    let update = ProfileUpdate {
        kind: Some(kind.to_string()),
        ..Default::default()
    };
    store
        .patch_profile(&inst.id, &inst.tenant_id, &update, now_secs())
        .await
        .map_err(|e| internal("set kind", e))
}

async fn service_event(ctx: &AuthCtx, me: &Caller, action: &str, inst: &AgentInstance) {
    record(
        ctx,
        Event::new(&me.tenant_id, "service", action, &me.actor())
            .subject(&inst.did)
            .detail(json!({ "instance_id": inst.id })),
    )
    .await;
}

/// Stop publishing a service: the agent stays, no longer marked `service`.
/// Owners only.
pub async fn unpublish(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(
        async {
            let me = caller(&headers, &ctx, &keys, Access::Owner).await?;
            let identity = identity_store(&ctx)?;
            let inst = identity
                .get_instance(&me.tenant_id, &id)
                .await
                .map_err(|e| internal("get instance", e))?
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "no such service"))?;
            set_kind(identity.as_ref(), &inst, "agent").await?;
            service_event(&ctx, &me, "service.unpublish", &inst).await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}
