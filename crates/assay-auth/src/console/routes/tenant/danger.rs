//! Danger zone: rotate every agent key, revoke every agent, transfer
//! ownership, delete the tenant. Each is two calls by an owner's session:
//! the first returns a confirm token bound to the action, tenant and user,
//! valid five minutes; the second spends it once and acts. Deletion is soft:
//! the tenant is suspended for a grace period the owner can cancel, then
//! purged.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::audit::{Event, record};
use super::super::groups::purge_group;
use super::super::{
    Access, Caller, Reply, caller, console_store, fail, flatten, internal, now_secs,
};
use crate::agent_lifecycle::proof::sha256_hex;
use crate::console::tenancy::{Role, effective_role};
use crate::console::tenancy_store::RoleChange;
use crate::console::tenancy_store::{
    Confirmation, TENANT_DELETED, TENANT_PENDING_DELETION, TenantState,
};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;
use crate::store::CUSTODY_ENGINE;

pub const CONFIRM_PREFIX: &str = "aid_cfm_";
pub const CONFIRM_TTL_SECS: f64 = 300.0;
const DEFAULT_GRACE_DAYS: u64 = 7;
const MAX_GRACE_DAYS: u64 = 30;

pub const ROTATE_KEYS: &str = "rotate-keys";
pub const REVOKE_AGENTS: &str = "revoke-agents";
pub const TRANSFER: &str = "transfer-ownership";
pub const DELETE: &str = "delete-tenant";
const ACTIONS: [&str; 4] = [ROTATE_KEYS, REVOKE_AGENTS, TRANSFER, DELETE];

fn bad(msg: &str) -> Box<Response> {
    fail(StatusCode::BAD_REQUEST, msg)
}

/// Check the action's parameters as the tenant is now; returns what the
/// confirmation stores.
async fn validate(
    ctx: &AuthCtx,
    owner: &Caller,
    action: &str,
    body: &Value,
) -> Result<Value, Box<Response>> {
    match action {
        ROTATE_KEYS | REVOKE_AGENTS => Ok(json!({})),
        TRANSFER => {
            let to = body["to_user_id"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string();
            if to.is_empty() || to == owner.user_id {
                return Err(bad("to_user_id must name another member"));
            }
            let role = effective_role(console_store(ctx)?.as_ref(), &owner.tenant_id, &to)
                .await
                .map_err(|e| internal("role", e))?;
            if role.is_none() {
                return Err(bad("to_user_id must name another member"));
            }
            Ok(json!({ "to_user_id": to }))
        }
        DELETE => {
            if owner.user_id != owner.tenant_id
                && !owner
                    .tenant_id
                    .starts_with(crate::console::orgs::ORG_PREFIX)
            {
                return Err(fail(
                    StatusCode::FORBIDDEN,
                    "only the founder can delete a personal tenant",
                ));
            }
            let days = body["grace_days"].as_u64().unwrap_or(DEFAULT_GRACE_DAYS);
            if !(1..=MAX_GRACE_DAYS).contains(&days) {
                return Err(bad("grace_days must be 1 to 30"));
            }
            Ok(json!({ "grace_days": days }))
        }
        _ => Err(fail(StatusCode::NOT_FOUND, "unknown action")),
    }
}

pub async fn request(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(action): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map(|Json(v)| v).unwrap_or(Value::Null);
    flatten(request_inner(&ctx, &keys, &headers, &action, body).await)
}

pub(crate) async fn request_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    action: &str,
    body: Value,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Owner).await?;
    if !ACTIONS.contains(&action) {
        return Err(fail(StatusCode::NOT_FOUND, "unknown action"));
    }
    let params = validate(ctx, &owner, action, &body).await?;
    let token = format!(
        "{CONFIRM_PREFIX}{}",
        data_encoding::BASE64URL_NOPAD.encode(&crate::agent_identity::random_bytes::<24>())
    );
    let now = now_secs();
    console_store(ctx)?
        .create_confirmation(&Confirmation {
            token_hash: sha256_hex(&token),
            tenant_id: owner.tenant_id.clone(),
            user_id: owner.user_id.clone(),
            action: action.to_string(),
            params: params.clone(),
            created_at: now,
            expires_at: now + CONFIRM_TTL_SECS,
        })
        .await
        .map_err(|e| internal("store confirmation", e))?;
    danger_event(ctx, &owner, "danger.request", action, params).await;
    let mut r = Json(json!({
        "action": action,
        "confirm_token": token,
        "expires_at": now + CONFIRM_TTL_SECS,
    }))
    .into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(r)
}

/// A user named by the action goes in the subject, which an erasure can
/// redact; the detail never carries a user id.
async fn danger_event(ctx: &AuthCtx, owner: &Caller, action: &str, which: &str, mut detail: Value) {
    let named = ["to_user_id", "owner"]
        .iter()
        .find_map(|k| detail.as_object_mut().and_then(|d| d.remove(*k)))
        .and_then(|v| v.as_str().map(|u| format!("user:{u}")));
    if named.is_some()
        && let Some(d) = detail.as_object_mut()
    {
        d.insert("action".into(), json!(which));
    }
    record(
        ctx,
        Event::new(&owner.tenant_id, "danger", action, &owner.actor())
            .subject(named.as_deref().unwrap_or(which))
            .detail(detail),
    )
    .await;
}

#[derive(Debug, Deserialize)]
pub struct ConfirmBody {
    pub confirm_token: String,
}

pub async fn confirm(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(action): Path<String>,
    Json(body): Json<ConfirmBody>,
) -> Response {
    flatten(confirm_inner(&ctx, &keys, &headers, &action, body).await)
}

async fn confirm_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    action: &str,
    body: ConfirmBody,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Owner).await?;
    let spent = console_store(ctx)?
        .consume_confirmation(
            &sha256_hex(body.confirm_token.trim()),
            &owner.tenant_id,
            &owner.user_id,
            action,
            now_secs(),
        )
        .await
        .map_err(|e| internal("consume confirmation", e))?
        .ok_or_else(|| {
            fail(
                StatusCode::FORBIDDEN,
                "confirm token invalid, expired, used, or issued for another action",
            )
        })?;
    let params = validate(ctx, &owner, action, &spent.params).await?;
    let outcome = match action {
        ROTATE_KEYS => rotate_keys(ctx, &owner.tenant_id, &owner.actor()).await?,
        REVOKE_AGENTS => json!({ "revoked": revoke_agents(ctx, &owner.tenant_id).await? }),
        TRANSFER => transfer(ctx, &owner, &params).await?,
        DELETE => schedule_delete(ctx, &owner, &params).await?,
        _ => return Err(fail(StatusCode::NOT_FOUND, "unknown action")),
    };
    danger_event(
        ctx,
        &owner,
        &format!("danger.{action}"),
        action,
        outcome.clone(),
    )
    .await;
    Ok(Json(json!({ "action": action, "done": outcome })).into_response())
}

/// Revoke every active key of every key-held agent. Their tokens die at
/// once; each agent then needs a re-enrol code from the owner.
async fn rotate_keys(ctx: &AuthCtx, tenant: &str, actor: &str) -> Result<Value, Box<Response>> {
    let store = crate::agent_identity::identity_store(ctx)?;
    let now = now_secs();
    let (mut agents, mut keys) = (0, 0);
    for i in store
        .list_instances(tenant, None)
        .await
        .map_err(|e| internal("list agents", e))?
    {
        if i.status != "active" || i.custody == CUSTODY_ENGINE {
            continue;
        }
        agents += 1;
        for k in store
            .list_keys(&i.id)
            .await
            .map_err(|e| internal("list keys", e))?
        {
            if k.is_active()
                && store
                    .revoke_key(tenant, &i.id, &k.key_id, now)
                    .await
                    .map_err(|e| internal("revoke key", e))?
            {
                keys += 1;
                crate::agent_lifecycle::record_event(
                    store.as_ref(),
                    &i,
                    "key.revoked",
                    actor,
                    json!({ "key_id": k.key_id, "reason": ROTATE_KEYS }),
                )
                .await;
            }
        }
    }
    Ok(json!({ "agents": agents, "keys_revoked": keys }))
}

/// Revoke every active agent and the OAuth refresh tokens held for them.
pub(crate) async fn revoke_agents(ctx: &AuthCtx, tenant: &str) -> Result<usize, Box<Response>> {
    let store = crate::agent_identity::identity_store(ctx)?;
    let mut revoked = 0;
    for i in store
        .list_instances(tenant, None)
        .await
        .map_err(|e| internal("list agents", e))?
    {
        if i.status != "active" {
            continue;
        }
        if store
            .update_instance(tenant, &i.id, None, Some("revoked"), None)
            .await
            .map_err(|e| internal("revoke agent", e))?
        {
            revoked += 1;
        }
        if let Some(p) = ctx.oidc_provider.as_ref() {
            p.refresh
                .revoke_for_user(&i.did)
                .await
                .map_err(|e| internal("revoke refresh tokens", e))?;
        }
    }
    Ok(revoked)
}

async fn transfer(ctx: &AuthCtx, owner: &Caller, params: &Value) -> Result<Value, Box<Response>> {
    let to = params["to_user_id"].as_str().unwrap_or_default();
    let store = console_store(ctx)?;
    let changes = [
        RoleChange {
            user_id: to.to_string(),
            role: Some(Role::Owner.as_str().to_string()),
        },
        RoleChange {
            user_id: owner.user_id.clone(),
            role: Some(Role::Admin.as_str().to_string()),
        },
    ];
    let applied = store
        .change_roles(&owner.tenant_id, &changes, now_secs())
        .await
        .map_err(|e| internal("transfer", e))?;
    if !applied {
        return Err(fail(
            StatusCode::CONFLICT,
            "the tenant must keep an owner, and only members change role",
        ));
    }
    super::members::revoke_overreaching_invites(
        store.as_ref(),
        &owner.tenant_id,
        &owner.user_id,
        Some(Role::Admin),
    )
    .await?;
    Ok(json!({ "owner": to, "previous_owner_role": Role::Admin.as_str() }))
}

async fn schedule_delete(
    ctx: &AuthCtx,
    owner: &Caller,
    params: &Value,
) -> Result<Value, Box<Response>> {
    let days = params["grace_days"].as_u64().unwrap_or(DEFAULT_GRACE_DAYS);
    let now = now_secs();
    let state = TenantState {
        tenant_id: owner.tenant_id.clone(),
        status: TENANT_PENDING_DELETION.to_string(),
        delete_after: Some(now + days as f64 * 86_400.0),
        requested_by: owner.user_id.clone(),
        updated_at: now,
    };
    console_store(ctx)?
        .put_tenant_state(&state)
        .await
        .map_err(|e| internal("schedule deletion", e))?;
    Ok(json!({ "status": state.status, "delete_after": state.delete_after }))
}

pub async fn cancel_delete(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Owner).await?;
            let cleared = console_store(&ctx)?
                .clear_tenant_state(&owner.tenant_id, TENANT_PENDING_DELETION)
                .await
                .map_err(|e| internal("cancel deletion", e))?;
            if !cleared {
                return Err(fail(StatusCode::CONFLICT, "no deletion is pending"));
            }
            danger_event(&ctx, &owner, "danger.delete-cancel", DELETE, json!({})).await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

pub async fn state(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Owner).await?;
            let store = console_store(&ctx)?;
            let state = store
                .tenant_state(&owner.tenant_id)
                .await
                .map_err(|e| internal("tenant state", e))?;
            let impact = impact(&ctx, store.as_ref(), &owner.tenant_id).await?;
            Ok(
                Json(json!({ "tenant_id": owner.tenant_id, "state": state, "impact": impact }))
                    .into_response(),
            )
        }
        .await,
    )
}

/// What each action would touch, so the console can show it before the
/// owner confirms: active agents, their active keys, and members.
async fn impact(
    ctx: &AuthCtx,
    store: &dyn crate::console::ConsoleStore,
    tenant: &str,
) -> Result<Value, Box<Response>> {
    let identity = crate::agent_identity::identity_store(ctx)?;
    let agents = identity
        .list_instances(tenant, None)
        .await
        .map_err(|e| internal("list agents", e))?
        .iter()
        .filter(|i| i.status == "active")
        .count();
    let keys = identity
        .list_tenant_keys(tenant)
        .await
        .map_err(|e| internal("list keys", e))?
        .iter()
        .filter(|k| k.is_active())
        .count();
    let members = store
        .list_members(tenant)
        .await
        .map_err(|e| internal("list members", e))?
        .iter()
        .filter(|m| m.role != crate::console::tenancy::ROLE_NONE)
        .count();
    Ok(json!({ "active_agents": agents, "active_keys": keys, "members": members }))
}

/// Purge tenants whose grace period has passed. Each is claimed first, so
/// a cancel that lands after the due list was read wins, and two purgers
/// never purge one tenant twice.
pub async fn purge_due(ctx: &AuthCtx) -> anyhow::Result<usize> {
    let Some(store) = ctx.console.clone() else {
        return Ok(0);
    };
    let mut purged = 0;
    for due in store.due_deletions(now_secs()).await? {
        if purge_tenant(ctx, due).await? {
            purged += 1;
        }
    }
    Ok(purged)
}

/// Revoke the tenant's agents, drop its groups and their tuples, its
/// Org links and join codes, and its
/// messaging policy, close invites, and mark it deleted. Accounts stay.
/// `false` when the claim fails: the deletion was cancelled or someone else
/// is purging it.
pub async fn purge_tenant(ctx: &AuthCtx, due: TenantState) -> anyhow::Result<bool> {
    let Some(store) = ctx.console.clone() else {
        return Ok(false);
    };
    let now = now_secs();
    let tenant = due.tenant_id.clone();
    if !store.claim_deletion(&tenant, now).await? {
        return Ok(false);
    }
    let flat = |r: Box<Response>| anyhow::anyhow!("purge {tenant}: status {}", r.status());
    revoke_agents(ctx, &tenant).await.map_err(flat)?;
    for g in store.list_groups(&tenant).await? {
        purge_group(ctx, &g).await.map_err(flat)?;
    }
    super::super::perm::messaging_policy::purge(ctx, &tenant)
        .await
        .map_err(flat)?;
    for i in store.list_invites(&tenant).await? {
        store.revoke_invite(&tenant, &i.id, now).await?;
    }
    if let Some(orgs) = store.org_screens() {
        orgs.purge_org(&tenant, now).await?;
    }
    store
        .put_tenant_state(&TenantState {
            status: TENANT_DELETED.to_string(),
            updated_at: now,
            ..due
        })
        .await?;
    record(
        ctx,
        Event::new(&tenant, "danger", "danger.purge", "engine").subject(DELETE),
    )
    .await;
    Ok(true)
}
