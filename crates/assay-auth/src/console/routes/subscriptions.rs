//! Pause and resume a subscription. A paused subscription drops out of the
//! service's entitlement list (which serves only `active` rows) until
//! resumed; revoking stays final.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde_json::json;

use super::audit::{Event, record};
use super::{Access, Reply, caller, console_store, fail, flatten, internal, now_secs};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

pub const ACTIVE: &str = "active";
pub const PAUSED: &str = "paused";

pub async fn pause(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(transition(&ctx, &keys, &headers, &id, ACTIVE, PAUSED).await)
}

pub async fn resume(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(transition(&ctx, &keys, &headers, &id, PAUSED, ACTIVE).await)
}

async fn transition(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
    from: &str,
    to: &str,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Admin).await?;
    let identity = crate::agent_identity::identity_store(ctx)?;
    let existing = identity
        .get_subscription(&owner.tenant_id, id)
        .await
        .map_err(|e| internal("get subscription", e))?
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "subscription not found"))?;
    if existing.status == to {
        return Ok(Json(existing).into_response());
    }
    let moved = console_store(ctx)?
        .transition_subscription(&owner.tenant_id, id, from, to, now_secs())
        .await
        .map_err(|e| internal("update subscription", e))?;
    if !moved {
        return Err(fail(
            StatusCode::CONFLICT,
            &format!("only a {from} subscription can move to {to}"),
        ));
    }
    let action = if to == PAUSED {
        "subscription.pause"
    } else {
        "subscription.resume"
    };
    record(
        ctx,
        Event::new(&owner.tenant_id, "subscription", action, &owner.actor())
            .subject(&existing.service_did)
            .detail(json!({ "subscription_id": id })),
    )
    .await;
    let updated = identity
        .get_subscription(&owner.tenant_id, id)
        .await
        .map_err(|e| internal("get subscription", e))?
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "subscription not found"))?;
    Ok(Json(updated).into_response())
}
