//! The one place a console or mail route asks [`authz_check`], and the
//! audit trail of what it answered.

use axum::http::StatusCode;
use axum::response::Response;
use serde_json::json;

use super::catalogue::role_policy;
use super::need::Need;
use super::{Grant, Verdict, authz_check, scope_of};
use crate::agent_lifecycle::proof::is_agent_did;
use crate::console::ConsoleStore;
use crate::console::routes::audit::{Event, record};
use crate::console::routes::{Caller, console_store, fail, internal};
use crate::console::tenancy::Role;
use crate::ctx::AuthCtx;

/// What one check asks: a permission in an Org, maybe on one object.
#[derive(Clone, Debug)]
pub(crate) struct Ask {
    pub action: &'static str,
    pub object: Option<(&'static str, String)>,
}

impl Ask {
    pub(crate) fn from_need(need: &Need) -> Self {
        Self {
            action: need.action,
            object: need.object.clone(),
        }
    }
}

/// `principal`'s grants that bear on `org`. A founder with no member row
/// in its own tenant owns it, as it did before grants.
pub(crate) async fn grants_of(
    store: &dyn ConsoleStore,
    principal: &str,
    org: &str,
) -> Result<Vec<Grant>, Box<Response>> {
    let mut grants = store
        .principal_grants(principal)
        .await
        .map_err(|e| internal("read grants", e))?;
    if org == principal
        && store
            .get_member(org, principal)
            .await
            .map_err(|e| internal("get founder", e))?
            .is_none()
    {
        grants.push(Grant::new(
            principal,
            org,
            &scope_of(org, None),
            &role_policy(Role::Owner),
        ));
    }
    Ok(grants)
}

/// Decide `ask` for `principal` in `org`, auditing every deny. Hidden is 404,
/// Forbidden 403.
pub(crate) async fn decide(
    ctx: &AuthCtx,
    principal: &str,
    org: &str,
    ask: &Ask,
) -> Result<(), Box<Response>> {
    let store = console_store(ctx)?;
    let grants = grants_of(store.as_ref(), principal, org).await?;
    let object = ask.object.as_ref().map(|(k, v)| (*k, v.as_str()));
    let verdict = authz_check(&grants, principal, ask.action, org, object);
    if verdict != Verdict::Allow {
        audit(ctx, principal, org, ask, verdict).await;
    }
    match verdict {
        Verdict::Allow => Ok(()),
        Verdict::Hidden => Err(fail(StatusCode::NOT_FOUND, "no such Org")),
        _ => Err(fail(
            StatusCode::FORBIDDEN,
            &format!("this needs the {} permission", ask.action),
        )),
    }
}

/// [`decide`] for a further permission a handler needs once its route's
/// own check passed, in the caller's Org.
pub(crate) async fn require(
    ctx: &AuthCtx,
    caller: &Caller,
    action: &'static str,
) -> Result<(), Box<Response>> {
    let ask = Ask {
        action,
        object: None,
    };
    decide(ctx, &caller.user_id, &caller.tenant_id, &ask).await
}

/// 403 unless the caller holds every permission `policy` carries at
/// `object` in its Org, so no one confers more than it holds.
pub(crate) async fn holds_all(
    ctx: &AuthCtx,
    caller: &Caller,
    policy: &str,
    object: Option<(&str, &str)>,
) -> Result<(), Box<Response>> {
    let store = console_store(ctx)?;
    let held = grants_of(store.as_ref(), &caller.user_id, &caller.tenant_id).await?;
    match super::catalogue::policy_actions(policy).iter().find(|a| {
        authz_check(&held, &caller.user_id, a, &caller.tenant_id, object) != Verdict::Allow
    }) {
        Some(over) => Err(fail(
            StatusCode::FORBIDDEN,
            &format!("you cannot grant {over}, which you do not hold"),
        )),
        None => Ok(()),
    }
}

/// Whether the caller holds `action` in its Org, unaudited: for what a
/// reply shows, never for what a route does.
pub(crate) async fn allows(
    ctx: &AuthCtx,
    caller: &Caller,
    action: &str,
) -> Result<bool, Box<Response>> {
    let store = console_store(ctx)?;
    let grants = grants_of(store.as_ref(), &caller.user_id, &caller.tenant_id).await?;
    Ok(authz_check(&grants, &caller.user_id, action, &caller.tenant_id, None) == Verdict::Allow)
}

async fn audit(ctx: &AuthCtx, principal: &str, org: &str, ask: &Ask, verdict: Verdict) {
    let verdict_name = match verdict {
        Verdict::Allow => "allow",
        Verdict::Forbidden => "forbidden",
        _ => "hidden",
    };
    let agent = is_agent_did(principal);
    let actor = if agent {
        principal.to_string()
    } else {
        format!("user:{principal}")
    };
    let mut event = Event::new(org, "authz", ask.action, &actor).detail(json!({
        "principal": principal,
        "permission": ask.action,
        "verdict": verdict_name,
        "object": ask.object.as_ref().map(|(k, v)| format!("{k}/{v}")),
    }));
    if verdict != Verdict::Allow {
        event = event.denied();
    }
    if agent {
        event = event.agent(principal);
    }
    record(ctx, event).await;
}
