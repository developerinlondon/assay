//! Owner lookups the console needs: the agent behind a DID, its key
//! history, and presence for owners and approved subscribers.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use super::persona::entitled_view;
use super::profile::record_for;
use super::updates::owned_instance;
use super::{internal, respond};
use crate::agent_identity::{err, now_secs, resolve};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

/// Seen within this window counts as online.
pub const ONLINE_WINDOW_SECS: f64 = 300.0;

#[derive(Debug, Deserialize)]
pub struct DidQuery {
    pub did: String,
}

/// The tenant's own agent record for a DID; another tenant's DID is 404.
pub async fn by_did(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(q): Query<DidQuery>,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let instance = match store.get_instance_by_did(&q.did).await {
        Ok(Some(i)) if i.tenant_id == tenant => i,
        Ok(_) => return *err(StatusCode::NOT_FOUND, "agent not found"),
        Err(e) => return *internal("lookup agent", e),
    };
    let mut record = match record_for(store.as_ref(), &instance).await {
        Ok(r) => r,
        Err(e) => return *internal("load record", e),
    };
    crate::console::routes::last_seen::annotate(&ctx, &tenant, &mut record).await;
    Json(record).into_response()
}

/// Every key the instance has held, newest first, revoked ones included.
pub async fn key_history(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (tenant, store) = match resolve(&headers, &ctx, &keys).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let instance = match owned_instance(store.as_ref(), &tenant, &id).await {
        Ok(i) => i,
        Err(r) => return *r,
    };
    respond(
        store
            .list_keys(&instance.id)
            .await
            .map(|mut ks| {
                ks.sort_by(|a, b| b.created_at.total_cmp(&a.created_at));
                json!({ "instance_id": instance.id, "keys": ks })
            })
            .map_err(|e| internal("list keys", e)),
    )
}

/// `last_seen_at` and `online`, for the owner tenant and approved
/// subscribers; everyone else gets 404 so presence never leaks.
pub async fn presence(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(did): Path<String>,
) -> Response {
    let (instance, _, entitled) = match entitled_view(&ctx, &keys, &headers, &did).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if !entitled {
        return *err(StatusCode::NOT_FOUND, "agent not found");
    }
    let Some(console) = ctx.console.as_ref() else {
        return *err(
            StatusCode::SERVICE_UNAVAILABLE,
            "presence is not configured",
        );
    };
    let seen = match console.last_seen(&instance.tenant_id).await {
        Ok(rows) => rows.into_iter().find(|s| s.instance_id == instance.id),
        Err(e) => return *internal("load last seen", e),
    };
    let last = seen.map(|s| s.last_seen_at);
    Json(json!({
        "did": instance.did,
        "last_seen_at": last,
        "online": last.is_some_and(|t| now_secs() - t <= ONLINE_WINDOW_SECS),
    }))
    .into_response()
}
