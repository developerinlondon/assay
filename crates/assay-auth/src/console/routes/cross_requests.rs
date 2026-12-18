//! Grant requests that cross tenants: an agent asks another tenant's owner
//! to let it message one of that tenant's agents. Only `message_send` to an
//! active agent, at most 3 pending per (requester tenant, target tenant),
//! refused outright when the target tenant blocks the requester's.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use super::audit::{Event, record};
use super::{
    Access, Reply, Scope, caller, console_store, fail, flatten, internal, new_id, now_secs,
};
use crate::console::store::{GrantRequest, REQUEST_PENDING};
use crate::ctx::AuthCtx;
use crate::principal::{AGENT_TYPE, MESSAGE_SEND, parse_did};
use crate::state::AdminApiKeys;
use crate::zanzibar::ObjectRef;

pub const MAX_PENDING_PER_PAIR: usize = 3;
/// Grant requests one agent may file per hour, in any tenant.
pub const MAX_REQUESTS_PER_HOUR: usize = 10;

/// `true` while `did` is under its hourly request allowance; counts this one.
pub fn within_rate(did: &str, now: f64) -> bool {
    static SEEN: OnceLock<Mutex<HashMap<String, Vec<f64>>>> = OnceLock::new();
    let mut seen = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    count_request(&mut seen, did, now)
}

fn count_request(seen: &mut HashMap<String, Vec<f64>>, did: &str, now: f64) -> bool {
    seen.retain(|_, times| {
        times.retain(|t| now - t < 3600.0);
        !times.is_empty()
    });
    let times = seen.entry(did.to_string()).or_default();
    if times.len() >= MAX_REQUESTS_PER_HOUR {
        return false;
    }
    times.push(now);
    true
}

fn tenant_of_agent(raw: &str) -> Option<(String, String)> {
    let object = ObjectRef::parse(raw)?;
    if object.object_type != AGENT_TYPE {
        return None;
    }
    let (tenant, _) = parse_did(&object.object_id)?;
    Some((tenant.to_string(), object.object_id))
}

/// File (or return the open) request in the object's tenant; returns its id.
pub async fn file(
    ctx: &AuthCtx,
    object: &str,
    relation: &str,
    subject: &str,
    reason: Option<String>,
) -> Result<String, Box<Response>> {
    let refused = || fail(StatusCode::BAD_REQUEST, "that access cannot be requested");
    let (target, object_did) = tenant_of_agent(object).ok_or_else(refused)?;
    let (requester, subject_did) = tenant_of_agent(subject).ok_or_else(refused)?;
    if relation != MESSAGE_SEND || target == requester || object_did == subject_did {
        return Err(refused());
    }
    let identity = crate::agent_identity::identity_store(ctx)?;
    for did in [&object_did, &subject_did] {
        let live = identity
            .get_instance_by_did(did)
            .await
            .map_err(|e| internal("look up agent", e))?
            .is_some_and(|i| i.status == "active");
        if !live {
            return Err(refused());
        }
    }
    let store = console_store(ctx)?;
    if store
        .request_blocked(&target, &requester)
        .await
        .map_err(|e| internal("request block", e))?
    {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "that tenant does not take requests from yours",
        ));
    }
    let pending = store
        .list_grant_requests(&target, Some(REQUEST_PENDING))
        .await
        .map_err(|e| internal("list requests", e))?;
    if let Some(open) = pending
        .iter()
        .find(|r| r.object == object && r.relation == relation && r.subject == subject)
    {
        return Ok(open.id.clone());
    }
    let from_requester = pending
        .iter()
        .filter(|r| parse_did(&r.requested_by).is_some_and(|(t, _)| t == requester))
        .count();
    if from_requester >= MAX_PENDING_PER_PAIR {
        return Err(fail(
            StatusCode::TOO_MANY_REQUESTS,
            "too many pending requests to that tenant",
        ));
    }
    let request = GrantRequest {
        id: new_id("greq"),
        tenant_id: target.clone(),
        object: object.to_string(),
        relation: relation.to_string(),
        subject: subject.to_string(),
        status: REQUEST_PENDING.to_string(),
        requested_by: subject_did.clone(),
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
        Event::new(&target, "grant", "authz.grant.request", &subject_did)
            .source("rest")
            .held()
            .subject(subject)
            .detail(serde_json::json!({
                "object": object, "relation": relation, "request_id": request.id,
                "from_tenant": requester,
            })),
    )
    .await;
    Ok(request.id)
}

/// `PUT` blocks requests from `other`; `DELETE` lifts the block.
pub async fn block(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(other): Path<String>,
) -> Response {
    flatten(set_block(&ctx, &keys, &headers, &other, true).await)
}

pub async fn unblock(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(other): Path<String>,
) -> Response {
    flatten(set_block(&ctx, &keys, &headers, &other, false).await)
}

async fn set_block(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    other: &str,
    blocked: bool,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    if other == owner.tenant_id || other.is_empty() || other.len() > 64 {
        return Err(fail(StatusCode::BAD_REQUEST, "name another tenant"));
    }
    console_store(ctx)?
        .set_request_block(&owner.tenant_id, other, blocked, now_secs())
        .await
        .map_err(|e| internal("request block", e))?;
    let action = if blocked {
        "authz.request.block"
    } else {
        "authz.request.unblock"
    };
    record(
        ctx,
        Event::new(&owner.tenant_id, "grant", action, &owner.actor()).subject(other),
    )
    .await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_whose_hour_has_passed_leave_the_rate_map() {
        let mut seen = HashMap::new();
        for i in 0..100 {
            assert!(count_request(&mut seen, &format!("did:{i}"), f64::from(i)));
        }
        assert!(count_request(&mut seen, "did:late", 10_000.0));
        assert_eq!(seen.len(), 1, "only the agent seen within the hour stays");
    }
}
