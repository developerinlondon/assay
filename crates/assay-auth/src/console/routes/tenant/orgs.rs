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

/// What the "+" menu offers: admins and owners add everything, everyone
/// else only starts a new Org.
pub fn capabilities(role: Role) -> Vec<&'static str> {
    let mut caps = vec!["org.create"];
    if role >= Role::Admin {
        caps.extend([
            "agent.add",
            "human.invite",
            "service.add",
            "org_link.create",
        ]);
    }
    if role == Role::Owner {
        caps.extend(["org.rename", "org.delete"]);
    }
    caps
}

/// The caller's role in `tenant`; 404 when it has none or the Org is gone.
async fn member_role(store: &dyn ConsoleStore, tenant: &str, user: &str) -> Fallible<Role> {
    let role = effective_role(store, tenant, user)
        .await
        .map_err(|e| internal("role", e))?;
    let deleted = lifecycle_block(store, tenant)
        .await
        .map_err(|e| internal("tenant state", e))?
        .is_some_and(|s| s == TENANT_DELETED);
    match role {
        Some(r) if !deleted => Ok(r),
        _ => Err(fail(StatusCode::NOT_FOUND, "no such Org")),
    }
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
    let deleted = lifecycle_block(store, tenant)
        .await
        .map_err(|e| internal("tenant state", e))?
        .is_some_and(|s| s == TENANT_DELETED);
    Ok((!deleted).then(|| json!({ "id": tenant, "name": name, "did": did })))
}

async fn org_json(
    ctx: &AuthCtx,
    tenant: &str,
    user: &str,
    role: Role,
    current: &str,
) -> Fallible<Value> {
    let store = console_store(ctx)?;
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
        "role": role.as_str(),
        "title": title,
        "member_count": member_count,
        "agent_count": agent_count,
        "is_current": tenant == current,
        "status": status,
        "capabilities": capabilities(role),
        "created_at": created_at,
    }))
}

async fn account(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap) -> Fallible<Caller> {
    caller(headers, ctx, keys, Access::Account).await
}

/// The signed-in caller and its role in Org `id`, which must be at least
/// `needed`: 404 without a role, 403 below `needed`.
async fn caller_in(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
    needed: Role,
) -> Fallible<(Caller, Arc<dyn ConsoleStore>, Role)> {
    let me = org_caller(headers, ctx, keys).await?;
    let store = console_store(ctx)?;
    let role = member_role(store.as_ref(), id, &me.user_id).await?;
    if role < needed {
        return Err(fail(
            StatusCode::FORBIDDEN,
            &format!("this needs the {} role", needed.as_str()),
        ));
    }
    Ok((me, store, role))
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
            let me = account(&ctx, &keys, &headers).await?;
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
            let body = org_json(&ctx, &id, &me.user_id, Role::Owner, &current).await?;
            Ok((StatusCode::CREATED, Json(body)).into_response())
        }
        .await,
    )
}

/// Every Org the caller holds a role in, its own personal tenant included.
pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let me = account(&ctx, &keys, &headers).await?;
            let store = console_store(&ctx)?;
            let mut tenants = vec![me.user_id.clone()];
            for m in store
                .memberships(&me.user_id)
                .await
                .map_err(|e| internal("memberships", e))?
            {
                if !tenants.contains(&m.tenant_id) {
                    tenants.push(m.tenant_id);
                }
            }
            let current = selected_tenant(&headers, &me.user_id);
            let mut out = Vec::with_capacity(tenants.len());
            for tenant in tenants {
                if let Ok(role) = member_role(store.as_ref(), &tenant, &me.user_id).await {
                    out.push(org_json(&ctx, &tenant, &me.user_id, role, &current).await?);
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
            let (me, _, role) = caller_in(&ctx, &keys, &headers, &id, Role::Viewer).await?;
            let current = selected_tenant(&headers, &me.user_id);
            Ok(Json(org_json(&ctx, &id, &me.user_id, role, &current).await?).into_response())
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
            let (me, store, role) = caller_in(&ctx, &keys, &headers, &id, Role::Owner).await?;
            let name = valid_name(&body.name)?;
            store
                .rename_org(&id, &name, now_secs())
                .await
                .map_err(|e| internal("rename org", e))?;
            org_event(&ctx, &id, &me, "org.rename", json!({ "name": name })).await;
            let current = selected_tenant(&headers, &me.user_id);
            Ok(Json(org_json(&ctx, &id, &me.user_id, role, &current).await?).into_response())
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
            caller_in(&ctx, &keys, &headers, &id, Role::Owner).await?;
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
            let (me, store, role) = caller_in(&ctx, &keys, &headers, &id, Role::Viewer).await?;
            keep_an_owner(store.as_ref(), &id, &me.user_id, None).await?;
            org_event(
                &ctx,
                &id,
                &me,
                "org.leave",
                json!({ "role": role.as_str() }),
            )
            .await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}
