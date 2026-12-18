//! Orgs a person belongs to: create, list, read, rename, delete, leave.
//! Someone without a role in an Org gets 404 for it, never its data.

use crate::console::orgs::OrgStore;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::audit::{Event, record};
use super::super::owner::org_caller;
use super::super::{
    Access, Caller, caller, console_store, fail, flatten, internal, new_id, now_secs,
};
use super::danger::{DELETE, request_inner};
use super::members::keep_an_owner;
use crate::console::orgs::{MAX_ORG_NAME_CHARS, ORG_PREFIX, Org, org_did};
use crate::console::store::ConsoleStore;
use crate::authz::gate;
use crate::authz::{Grant, Verdict, authz_check};
use crate::console::tenancy::{
    Role, TENANT_HEADER, effective_role, lifecycle_block, selected_tenant,
};
use crate::console::tenancy_store::TENANT_DELETED;
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

type Fallible<T> = Result<T, Box<Response>>;

#[derive(Debug, Deserialize)]
pub struct NameBody {
    pub name: String,
}

fn valid_name(raw: &str) -> Fallible<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > MAX_ORG_NAME_CHARS {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "the Org name must be 1 to 100 characters",
        ));
    }
    Ok(name.to_string())
}

/// What the "+" menu offers, by `principal`'s grants in `org`. Anyone
/// signed in starts a new Org.
pub fn capabilities(grants: &[Grant], principal: &str, org: &str) -> Vec<&'static str> {
    const OFFERS: [(&str, &str); 6] = [
        ("agent.add", "joins.manage"),
        ("human.invite", "invites.manage"),
        ("service.add", "services.add"),
        ("org_link.create", "org_links.manage"),
        ("org.rename", "org.rename"),
        ("org.delete", "org.delete"),
    ];
    let mut caps = vec!["org.create"];
    caps.extend(
        OFFERS
            .iter()
            .filter(|(_, action)| {
                authz_check(grants, principal, action, org, None) == Verdict::Allow
            })
            .map(|(cap, _)| *cap),
    );
    caps
}

async fn is_deleted(store: &dyn ConsoleStore, tenant: &str) -> Fallible<bool> {
    Ok(lifecycle_block(store, tenant)
        .await
        .map_err(|e| internal("tenant state", e))?
        .is_some_and(|s| s == TENANT_DELETED))
}

/// A personal tenant with no `auth.tenants` row is named after its founder.
pub(crate) async fn fallback_name(ctx: &AuthCtx, tenant: &str) -> String {
    match ctx.users.get_user_by_id(tenant).await {
        Ok(Some(u)) => u
            .display_name
            .filter(|n| !n.trim().is_empty())
            .or_else(|| {
                u.email
                    .and_then(|e| e.split('@').next().map(str::to_string))
            })
            .unwrap_or_else(|| tenant.to_string()),
        _ => tenant.to_string(),
    }
}

/// `{id, name, did}` of a tenant, or `None` when it does not exist or is
/// deleted.
pub(crate) async fn org_label(
    ctx: &AuthCtx,
    store: &dyn ConsoleStore,
    tenant: &str,
) -> Fallible<Option<Value>> {
    let org = store
        .get_org(tenant)
        .await
        .map_err(|e| internal("get org", e))?;
    let (name, did) = match org {
        Some(o) => (o.name, o.did),
        None => match ctx.users.get_user_by_id(tenant).await {
            Ok(Some(_)) => (fallback_name(ctx, tenant).await, org_did(tenant)),
            Ok(None) => return Ok(None),
            Err(e) => return Err(internal("look up tenant", e)),
        },
    };
    let deleted = is_deleted(store, tenant).await?;
    Ok((!deleted).then(|| json!({ "id": tenant, "name": name, "did": did })))
}

async fn org_json(
    ctx: &AuthCtx,
    tenant: &str,
    user: &str,
    current: &str,
) -> Fallible<Value> {
    let store = console_store(ctx)?;
    let role = effective_role(store.as_ref(), tenant, user)
        .await
        .map_err(|e| internal("role", e))?;
    let grants = gate::grants_of(store.as_ref(), user, tenant).await?;
    let org = store
        .get_org(tenant)
        .await
        .map_err(|e| internal("get org", e))?;
    let (name, did, created_at) = match org {
        Some(o) => (o.name, o.did, o.created_at),
        None => (fallback_name(ctx, tenant).await, org_did(tenant), 0.0),
    };
    let members = store
        .list_members(tenant)
        .await
        .map_err(|e| internal("list members", e))?;
    let title = crate::console::orgs::member_title(store.as_ref(), tenant, user)
        .await
        .map_err(|e| internal("member title", e))?;
    let member_count = members
        .iter()
        .filter(|m| Role::parse(&m.role).is_some())
        .count();
    let agent_count = match ctx.agent_identity.as_ref() {
        Some(identity) => identity
            .list_instances(tenant, None)
            .await
            .map_err(|e| internal("list agents", e))?
            .len(),
        None => 0,
    };
    let status = lifecycle_block(store.as_ref(), tenant)
        .await
        .map_err(|e| internal("tenant state", e))?;
    Ok(json!({
        "id": tenant,
        "name": name,
        "did": did,
        "role": role.map(Role::as_str),
        "title": title,
        "member_count": member_count,
        "agent_count": agent_count,
        "is_current": tenant == current,
        "status": status,
        "capabilities": capabilities(&grants, user, tenant),
        "created_at": created_at,
    }))
}

/// The caller, checked against the route's permission in Org `id`: 404
/// when it holds nothing there or the Org is gone, 403 when it holds too
/// little.
async fn caller_in(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
) -> Fallible<(Caller, Arc<dyn ConsoleStore>)> {
    let store = console_store(ctx)?;
    if is_deleted(store.as_ref(), id).await? {
        return Err(fail(StatusCode::NOT_FOUND, "no such Org"));
    }
    Ok((caller(headers, ctx, keys, Access::Member).await?, store))
}

async fn org_event(ctx: &AuthCtx, tenant: &str, me: &Caller, action: &str, detail: Value) {
    record(
        ctx,
        Event::new(tenant, "org", action, &me.actor()).detail(detail),
    )
    .await;
}

pub async fn create(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<NameBody>,
) -> Response {
    flatten(
        async {
            let me = org_caller(&headers, &ctx, &keys).await?;
            let name = valid_name(&body.name)?;
            let id = new_id(ORG_PREFIX.trim_end_matches('_'));
            let org = Org {
                did: org_did(&id),
                tenant_id: id.clone(),
                name: name.clone(),
                created_at: now_secs(),
            };
            console_store(&ctx)?
                .create_org(&org, &me.user_id)
                .await
                .map_err(|e| internal("create org", e))?;
            org_event(&ctx, &id, &me, "org.create", json!({ "name": name })).await;
            let current = selected_tenant(&headers, &me.user_id);
            let body = org_json(&ctx, &id, &me.user_id, &current).await?;
            Ok((StatusCode::CREATED, Json(body)).into_response())
        }
        .await,
    )
}

/// Every Org the caller holds a grant in, its own personal tenant included.
pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let me = org_caller(&headers, &ctx, &keys).await?;
            let store = console_store(&ctx)?;
            let mut tenants = vec![me.user_id.clone()];
            let held = store
                .principal_grants(&me.user_id)
                .await
                .map_err(|e| internal("read grants", e))?;
            for org in held.into_iter().map(|g| g.org) {
                if !tenants.contains(&org) {
                    tenants.push(org);
                }
            }
            let current = selected_tenant(&headers, &me.user_id);
            let mut out = Vec::with_capacity(tenants.len());
            for tenant in tenants {
                let grants = gate::grants_of(store.as_ref(), &me.user_id, &tenant).await?;
                let hidden = authz_check(&grants, &me.user_id, "", &tenant, None) == Verdict::Hidden;
                if !hidden && !is_deleted(store.as_ref(), &tenant).await? {
                    out.push(org_json(&ctx, &tenant, &me.user_id, &current).await?);
                }
            }
            Ok(Json(json!({ "orgs": out })).into_response())
        }
        .await,
    )
}

pub async fn get_one(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(
        async {
            let (me, _) = caller_in(&ctx, &keys, &headers, &id).await?;
            let current = selected_tenant(&headers, &me.user_id);
            Ok(Json(org_json(&ctx, &id, &me.user_id, &current).await?).into_response())
        }
        .await,
    )
}

pub async fn rename(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<NameBody>,
) -> Response {
    flatten(
        async {
            let (me, store) = caller_in(&ctx, &keys, &headers, &id).await?;
            let name = valid_name(&body.name)?;
            store
                .rename_org(&id, &name, now_secs())
                .await
                .map_err(|e| internal("rename org", e))?;
            org_event(&ctx, &id, &me, "org.rename", json!({ "name": name })).await;
            let current = selected_tenant(&headers, &me.user_id);
            Ok(Json(org_json(&ctx, &id, &me.user_id, &current).await?).into_response())
        }
        .await,
    )
}

/// Starts the danger-zone deletion of the Org: the reply carries the token
/// that `POST /danger/delete-tenant/confirm`, sent with the Org selected,
/// spends. Owners only; non-members get 404.
pub async fn remove(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    flatten(
        async {
            caller_in(&ctx, &keys, &headers, &id).await?;
            let mut selected = headers.clone();
            let value = HeaderValue::from_str(&id)
                .map_err(|_| fail(StatusCode::NOT_FOUND, "no such Org"))?;
            selected.insert(TENANT_HEADER, value);
            let body = body.map(|Json(v)| v).unwrap_or(Value::Null);
            request_inner(&ctx, &keys, &selected, DELETE, body).await
        }
        .await,
    )
}

/// The last owner cannot leave (409); hand ownership on first.
pub async fn leave(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(
        async {
            let (me, store) = caller_in(&ctx, &keys, &headers, &id).await?;
            let role = me.role.map(Role::as_str);
            keep_an_owner(store.as_ref(), &id, &me.user_id, None).await?;
            org_event(
                &ctx,
                &id,
                &me,
                "org.leave",
                json!({ "role": role }),
            )
            .await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}
