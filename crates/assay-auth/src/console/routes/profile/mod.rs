//! A person's profile photo, and renaming an agent. Both are audited in
//! the tenant chain.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use super::audit::{Event, record};
use super::{Access, caller, console_store, fail, flatten, internal, now_secs};
use crate::agent_lifecycle::persona::sniff_icon;
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

const MAX_NAME_CHARS: usize = 100;

/// The user's photo as an inline `data:` URL, when they set one.
pub async fn photo_url(ctx: &AuthCtx, user_id: &str) -> Option<String> {
    let (content_type, bytes) = ctx.console.as_ref()?.user_photo(user_id).await.ok()??;
    Some(format!(
        "data:{content_type};base64,{}",
        data_encoding::BASE64.encode(&bytes)
    ))
}

/// `PUT /me/photo`: a PNG, JPEG or WebP up to 16 KiB, checked by its magic
/// bytes like an agent icon. `DELETE /me/photo` removes it.
pub async fn put_photo(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Account).await?;
            let content_type = sniff_icon(&body)
                .map_err(|m| fail(StatusCode::BAD_REQUEST, &m.replace("icon", "photo")))?;
            console_store(&ctx)?
                .set_user_photo(&owner.user_id, Some((content_type, &body)), now_secs())
                .await
                .map_err(|e| internal("set photo", e))?;
            record(
                &ctx,
                Event::new(
                    &owner.user_id,
                    "account",
                    "account.photo_set",
                    &owner.actor(),
                ),
            )
            .await;
            Ok(Json(json!({ "photo": photo_url(&ctx, &owner.user_id).await })).into_response())
        }
        .await,
    )
}

pub async fn delete_photo(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Account).await?;
            let removed = console_store(&ctx)?
                .set_user_photo(&owner.user_id, None, now_secs())
                .await
                .map_err(|e| internal("remove photo", e))?;
            if !removed {
                return Err(fail(StatusCode::NOT_FOUND, "no photo set"));
            }
            record(
                &ctx,
                Event::new(
                    &owner.user_id,
                    "account",
                    "account.photo_removed",
                    &owner.actor(),
                ),
            )
            .await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameBody {
    pub display_name: String,
}

/// `PATCH /agent-instances/{id}/name` (admin or owner, session): the agent
/// signs its card again afterwards, as after any change to it.
pub async fn rename_agent(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<RenameBody>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Admin).await?;
            let name = body.display_name.trim();
            if name.is_empty()
                || name.chars().count() > MAX_NAME_CHARS
                || name.chars().any(char::is_control)
            {
                return Err(fail(
                    StatusCode::BAD_REQUEST,
                    "display_name must be 1 to 100 printable characters",
                ));
            }
            let store = crate::agent_identity::identity_store(&ctx)?;
            let before = store
                .get_instance(&owner.tenant_id, &id)
                .await
                .map_err(|e| internal("get instance", e))?
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "instance not found"))?;
            if before.display_name == name {
                return Ok(Json(before).into_response());
            }
            if !store
                .rename_instance(&owner.tenant_id, &id, name)
                .await
                .map_err(|e| internal("rename agent", e))?
            {
                return Err(fail(StatusCode::NOT_FOUND, "instance not found"));
            }
            let inst = store
                .get_instance(&owner.tenant_id, &id)
                .await
                .map_err(|e| internal("get instance", e))?
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "instance not found"))?;
            crate::agent_lifecycle::record_event(
                store.as_ref(),
                &inst,
                "agent.renamed",
                &owner.actor(),
                json!({ "display_name": name }),
            )
            .await;
            Ok(Json(inst).into_response())
        }
        .await,
    )
}
