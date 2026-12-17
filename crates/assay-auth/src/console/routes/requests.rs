//! Pending grants. An agent asks for a grant for itself with its machine
//! token; the request waits until the owner approves (the tuple is written)
//! or denies it. A request never leaves the agent's tenant.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use super::audit::{Event, record};
use super::grants::{grant_event, validated_tuple};
use super::subjects::grant_object;
use super::{
    Access, Reply, Scope, console_store, fail, flatten, internal, new_id, now_secs, owner, zanzibar,
};
use crate::console::store::{GrantRequest, REQUEST_APPROVED, REQUEST_DENIED, REQUEST_PENDING};
use crate::ctx::AuthCtx;
use crate::principal::AGENT_TYPE;
use crate::state::AdminApiKeys;

const MAX_PENDING_PER_TENANT: usize = 200;
const MAX_REASON_CHARS: usize = 280;

#[derive(Debug, Deserialize)]
pub struct RequestBody {
    pub object: String,
    pub relation: String,
    pub reason: Option<String>,
}

pub async fn create(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Json(body): Json<RequestBody>,
) -> Response {
    flatten(create_inner(&ctx, &headers, body).await)
}

async fn create_inner(ctx: &AuthCtx, headers: &HeaderMap, body: RequestBody) -> Reply {
    let agent = crate::agent_lifecycle::proof::agent_caller(ctx, headers).await?;
    let tenant = agent.instance.tenant_id.clone();
    let reason = body
        .reason
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty());
    if reason
        .as_deref()
        .is_some_and(|r| r.chars().count() > MAX_REASON_CHARS || r.chars().any(char::is_control))
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "reason must be at most 280 printable characters",
        ));
    }
    let (object, _) = grant_object(ctx, &tenant, &body.object, &body.relation, true).await?;
    if object.object_id == agent.instance.did {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "an agent cannot request access to itself",
        ));
    }
    let subject = format!("{AGENT_TYPE}:{}", agent.instance.did);
    let store = console_store(ctx)?;
    let pending = store
        .list_grant_requests(&tenant, Some(REQUEST_PENDING))
        .await
        .map_err(|e| internal("list requests", e))?;
    let object = object.render();
    if let Some(existing) = pending
        .iter()
        .find(|r| r.object == object && r.relation == body.relation && r.subject == subject)
    {
        return Ok(Json(existing.clone()).into_response());
    }
    if pending.len() >= MAX_PENDING_PER_TENANT {
        return Err(fail(
            StatusCode::TOO_MANY_REQUESTS,
            "too many pending requests",
        ));
    }
    let request = GrantRequest {
        id: new_id("greq"),
        tenant_id: tenant.clone(),
        object,
        relation: body.relation,
        subject,
        status: REQUEST_PENDING.to_string(),
        requested_by: agent.instance.did.clone(),
        reason,
        created_at: now_secs(),
        decided_at: None,
        decided_by: None,
    };
    store
        .create_grant_request(&request)
        .await
        .map_err(|e| internal("create request", e))?;
    record(
        ctx,
        Event::new(&tenant, "grant", "authz.grant.request", &agent.instance.did)
            .agent(&agent.instance.did)
            .key(agent.key_id.as_deref())
            .subject(&request.subject)
            .detail(json!({ "object": request.object, "relation": request.relation, "request_id": request.id })),
    )
    .await;
    Ok((StatusCode::CREATED, Json(request)).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub struct ListParams {
    pub status: Option<String>,
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(params): Query<ListParams>,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Read(Scope::GrantsRead)).await?;
            let status = params
                .status
                .as_deref()
                .filter(|s| !s.is_empty() && *s != "all");
            let rows = console_store(&ctx)?
                .list_grant_requests(&owner.tenant_id, status)
                .await
                .map_err(|e| internal("list requests", e))?;
            Ok(Json(json!({ "requests": rows })).into_response())
        }
        .await,
    )
}

/// Approve: re-validate against the tenant as it is now, claim the request
/// (one decision wins), then write the tuple. A failed write puts the
/// request back to pending.
pub async fn approve(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(approve_inner(&ctx, &keys, &headers, &id).await)
}

async fn approve_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap, id: &str) -> Reply {
    let owner = owner(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    let store = console_store(ctx)?;
    let request = pending_request(ctx, &owner.tenant_id, id).await?;
    let tuple = validated_tuple(
        ctx,
        &owner.tenant_id,
        &request.object,
        &request.relation,
        &request.subject,
    )
    .await?;
    let actor = owner.actor();
    let claimed = store
        .decide_grant_request(&owner.tenant_id, id, REQUEST_APPROVED, &actor, now_secs())
        .await
        .map_err(|e| internal("decide request", e))?;
    if !claimed {
        return Err(fail(StatusCode::CONFLICT, "request already decided"));
    }
    if let Err(e) = zanzibar(ctx)?.write_tuple(&tuple).await {
        let _ = store.reopen_grant_request(&owner.tenant_id, id).await;
        return Err(internal("write grant", e));
    }
    grant_event(ctx, &owner, "authz.grant.approve", &tuple).await;
    let decided = pending_or_any(ctx, &owner.tenant_id, id).await?;
    Ok(Json(decided).into_response())
}

pub async fn deny(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Manage(Scope::GrantsWrite)).await?;
            let request = pending_request(&ctx, &owner.tenant_id, &id).await?;
            let claimed = console_store(&ctx)?
                .decide_grant_request(&owner.tenant_id, &id, REQUEST_DENIED, &owner.actor(), now_secs())
                .await
                .map_err(|e| internal("decide request", e))?;
            if !claimed {
                return Err(fail(StatusCode::CONFLICT, "request already decided"));
            }
            record(
                &ctx,
                Event::new(&owner.tenant_id, "grant", "authz.grant.deny", &owner.actor())
                    .subject(&request.subject)
                    .detail(json!({ "object": request.object, "relation": request.relation, "request_id": id })),
            )
            .await;
            Ok(Json(pending_or_any(&ctx, &owner.tenant_id, &id).await?).into_response())
        }
        .await,
    )
}

async fn pending_or_any(
    ctx: &AuthCtx,
    tenant: &str,
    id: &str,
) -> Result<GrantRequest, Box<Response>> {
    console_store(ctx)?
        .get_grant_request(tenant, id)
        .await
        .map_err(|e| internal("get request", e))?
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "request not found"))
}

async fn pending_request(
    ctx: &AuthCtx,
    tenant: &str,
    id: &str,
) -> Result<GrantRequest, Box<Response>> {
    let request = pending_or_any(ctx, tenant, id).await?;
    if request.status != REQUEST_PENDING {
        return Err(fail(StatusCode::CONFLICT, "request already decided"));
    }
    Ok(request)
}
