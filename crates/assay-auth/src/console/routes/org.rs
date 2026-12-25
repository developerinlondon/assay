//! The name of the Org the signed-in account founded. Google sign-up lands
//! here to name it; the password form sets it up front.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use super::{Access, caller, fail, flatten, internal};
use crate::ctx::AuthCtx;
use crate::session::MAX_ORG_NAME_CHARS;
use crate::state::AdminApiKeys;

pub async fn get_name(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Account).await?;
            if ctx.organisation_only() {
                return Err(fail(StatusCode::NOT_FOUND, "Select an organisation."));
            }
            let name = ctx
                .users
                .get_tenant_name(&owner.user_id)
                .await
                .map_err(|e| internal("get Org name", e))?;
            Ok(Json(json!({ "org_name": name })).into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
pub struct NameBody {
    pub name: String,
}

pub async fn set_name(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<NameBody>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Account).await?;
            if ctx.organisation_only() {
                return Err(fail(StatusCode::NOT_FOUND, "Select an organisation."));
            }
            crate::authz::gate::require(&ctx, &owner, "org.rename").await?;
            let name = body.name.trim();
            if name.is_empty() || name.chars().count() > MAX_ORG_NAME_CHARS {
                return Err(fail(
                    StatusCode::BAD_REQUEST,
                    "the Org name must be 1 to 100 characters",
                ));
            }
            ctx.users
                .set_tenant_name(&owner.user_id, name)
                .await
                .map_err(|e| internal("set Org name", e))?;
            Ok(Json(json!({ "org_name": name })).into_response())
        }
        .await,
    )
}
