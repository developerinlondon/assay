//! The grants of one Org: list them, grant a permission bundle to any
//! principal (member or not), revoke one.

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use super::catalogue::{ACTIONS, policy_actions, role_policy};
use super::{Grant, scope_of};
use crate::console::routes::audit::{Event, record};
use crate::console::routes::{
    Access, Caller, caller, console_store, fail, flatten, internal, now_secs,
};
use crate::console::tenancy::Role;
use crate::console::tenancy_store::LastOwner;
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

type Fallible<T> = Result<T, Box<Response>>;

#[non_exhaustive]
#[derive(Debug, Deserialize)]
pub struct GrantObject {
    pub kind: String,
    pub id: String,
}

#[non_exhaustive]
#[derive(Debug, Deserialize)]
pub struct GrantBody {
    pub principal: String,
    /// `role:<role>` or `action:<permission>`.
    pub policy: String,
    pub object: Option<GrantObject>,
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let me = caller(&headers, &ctx, &keys, Access::Member).await?;
            let grants = console_store(&ctx)?
                .org_grants(&me.tenant_id)
                .await
                .map_err(|e| internal("list grants", e))?;
            let out: Vec<_> = grants
                .iter()
                .map(|g| json!({ "principal": g.principal, "scope": g.scope, "policy": g.policy }))
                .collect();
            Ok(Json(json!({ "grants": out })).into_response())
        }
        .await,
    )
}

/// Every policy a grant can name: each role bundle with the actions it
/// holds, and each single action with the least role holding it.
pub async fn policies(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    match caller(&headers, &ctx, &keys, Access::Member).await {
        Ok(_) => Json(catalogue()).into_response(),
        Err(denied) => *denied,
    }
}

fn catalogue() -> serde_json::Value {
    let roles: Vec<_> = [Role::Owner, Role::Admin, Role::Member, Role::Viewer]
        .into_iter()
        .map(|r| json!({ "policy": role_policy(r), "actions": policy_actions(&role_policy(r)) }))
        .collect();
    let actions: Vec<_> = ACTIONS
        .iter()
        .map(|(a, least)| json!({ "policy": format!("action:{a}"), "least_role": least.as_str() }))
        .collect();
    json!({ "roles": roles, "actions": actions })
}

/// The grant `body` names in the caller's Org. The caller must itself hold
/// every permission the policy carries there, so no one grants past itself.
async fn named(ctx: &AuthCtx, me: &Caller, body: &GrantBody) -> Fallible<Grant> {
    let bad = |msg: &str| fail(StatusCode::BAD_REQUEST, msg);
    if body.principal.trim().is_empty() {
        return Err(bad("principal is required"));
    }
    let object = match &body.object {
        Some(o)
            if [&o.kind, &o.id]
                .iter()
                .any(|p| p.is_empty() || p.contains('/')) =>
        {
            return Err(bad("object kind and id are non-empty and hold no '/'"));
        }
        Some(o) => Some((o.kind.as_str(), o.id.as_str())),
        None => None,
    };
    let actions = policy_actions(&body.policy);
    if actions.is_empty() {
        return Err(bad("policy is role:<role> or action:<permission>"));
    }
    super::gate::holds_all(ctx, me, &body.policy, object).await?;
    Ok(Grant::new(
        &body.principal,
        &me.tenant_id,
        &scope_of(&me.tenant_id, object),
        &body.policy,
    ))
}

async fn grant_event(ctx: &AuthCtx, me: &Caller, action: &str, grant: &Grant) {
    let event = Event::new(&me.tenant_id, "authz", action, &me.actor()).detail(json!({
        "principal": grant.principal, "scope": grant.scope, "policy": grant.policy,
    }));
    record(ctx, event).await;
}

/// Grant (`add`) or revoke the grant `body` names.
async fn change(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: &GrantBody,
    add: bool,
) -> Fallible<Response> {
    let me = caller(headers, ctx, keys, Access::Owner).await?;
    let grant = named(ctx, &me, body).await?;
    let store = console_store(ctx)?;
    let changed = if add {
        store.put_grant(&grant, &me.user_id, now_secs()).await
    } else {
        store.delete_grant(&grant).await
    }
    .map_err(|e| match e.downcast_ref::<LastOwner>() {
        Some(last) => fail(StatusCode::CONFLICT, &last.to_string()),
        None => internal("change grant", e),
    })?;
    if changed {
        let action = if add {
            "authz.granted"
        } else {
            "authz.revoked"
        };
        grant_event(ctx, &me, action, &grant).await;
    }
    Ok(match (add, changed) {
        (true, true) => {
            (StatusCode::CREATED, Json(json!({ "scope": grant.scope }))).into_response()
        }
        (true, false) => Json(json!({ "scope": grant.scope })).into_response(),
        (false, true) => StatusCode::NO_CONTENT.into_response(),
        (false, false) => *fail(StatusCode::NOT_FOUND, "no such grant"),
    })
}

pub async fn change_handler(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    method: Method,
    headers: HeaderMap,
    Json(body): Json<GrantBody>,
) -> Response {
    flatten(change(&ctx, &keys, &headers, &body, method != Method::DELETE).await)
}
