//! A member's profile as the Org sees it, the caller's own Org memberships
//! and whether its DID document lists them, and the invite preview shown
//! before someone signs in to accept.

use crate::console::orgs::screens::OrgScreensStore;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::profile::photo_url;
use super::super::{Access, Reply, caller, console_store, fail, flatten, internal, now_secs};
use super::orgs::org_label;
use crate::agent_lifecycle::proof::sha256_hex;
use crate::console::tenancy::effective_role;
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

/// Members only; anyone without a role in the selected Org gets 404.
pub async fn member(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(user_id): Path<String>,
) -> Response {
    flatten(member_inner(&ctx, &keys, &headers, &user_id).await)
}

async fn member_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    user_id: &str,
) -> Reply {
    let me = caller(headers, ctx, keys, Access::Member).await?;
    let store = console_store(ctx)?;
    let not_found = || fail(StatusCode::NOT_FOUND, "no such member");
    let role = effective_role(store.as_ref(), &me.tenant_id, user_id)
        .await
        .map_err(|e| internal("role", e))?
        .ok_or_else(not_found)?;
    let row = store
        .get_member(&me.tenant_id, user_id)
        .await
        .map_err(|e| internal("get member", e))?;
    let title = crate::console::orgs::member_title(store.as_ref(), &me.tenant_id, user_id)
        .await
        .map_err(|e| internal("member title", e))?;
    let user = ctx
        .users
        .get_user_by_id(user_id)
        .await
        .map_err(|e| internal("look up member", e))?
        .ok_or_else(not_found)?;
    let photo = photo_url(ctx, user_id).await;
    Ok(Json(json!({
        "user_id": user.id,
        "display_name": user.display_name,
        "email": user.email,
        "role": role.as_str(),
        "title": title,
        "did": user.did(),
        "joined": row.map_or(0.0, |m| m.created_at),
        "has_photo": photo.is_some(),
        "photo": photo,
    }))
    .into_response())
}

async fn member_of_view(ctx: &AuthCtx, user_id: &str) -> Reply {
    let store = console_store(ctx)?;
    let publish = store
        .member_of_published(user_id)
        .await
        .map_err(|e| internal("member_of", e))?;
    let mut orgs = Vec::new();
    for m in store
        .memberships(user_id)
        .await
        .map_err(|e| internal("memberships", e))?
    {
        let Some(role) = effective_role(store.as_ref(), &m.tenant_id, user_id)
            .await
            .map_err(|e| internal("role", e))?
        else {
            continue;
        };
        if let Some(mut org) = org_label(ctx, store.as_ref(), &m.tenant_id).await? {
            org["role"] = json!(role.as_str());
            org["title"] = json!(
                crate::console::orgs::member_title(store.as_ref(), &m.tenant_id, user_id)
                    .await
                    .map_err(|e| internal("member title", e))?
            );
            orgs.push(org);
        }
    }
    Ok(Json(json!({ "publish": publish, "orgs": orgs })).into_response())
}

pub async fn get_member_of(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let me = caller(&headers, &ctx, &keys, Access::Account).await?;
            member_of_view(&ctx, &me.user_id).await
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
pub struct PublishBody {
    pub publish: bool,
}

pub async fn put_member_of(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<PublishBody>,
) -> Response {
    flatten(
        async {
            let me = caller(&headers, &ctx, &keys, Access::Account).await?;
            console_store(&ctx)?
                .set_member_of_published(&me.user_id, body.publish, now_secs())
                .await
                .map_err(|e| internal("set member_of", e))?;
            member_of_view(&ctx, &me.user_id).await
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
pub struct PreviewBody {
    pub code: String,
}

async fn person(ctx: &AuthCtx, user_id: &str) -> Value {
    let name = match ctx.users.get_user_by_id(user_id).await {
        Ok(Some(u)) => u.display_name.or(u.email),
        _ => None,
    };
    json!({ "user_id": user_id, "name": name })
}

/// Unauthenticated: what an invite code offers, or why it cannot be used.
pub async fn preview_invite(State(ctx): State<AuthCtx>, Json(body): Json<PreviewBody>) -> Response {
    flatten(
        async {
            let store = console_store(&ctx)?;
            let invite = store
                .invite_by_hash(&sha256_hex(body.code.trim()))
                .await
                .map_err(|e| internal("invite", e))?
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "this invite can no longer be used"))?;
            let org = org_label(&ctx, store.as_ref(), &invite.tenant_id).await?;
            let mut out = json!({
                "org": org,
                "inviter": person(&ctx, &invite.created_by).await,
                "role": invite.role,
                "expires_at": invite.expires_at,
                "email": invite.email,
            });
            let spent = invite.used_at.is_some() || invite.revoked_at.is_some();
            if spent || invite.expires_at <= now_secs() || org.is_none() {
                out["error"] = json!("this invite can no longer be used");
                return Ok((StatusCode::GONE, Json(out)).into_response());
            }
            Ok(Json(out).into_response())
        }
        .await,
    )
}
