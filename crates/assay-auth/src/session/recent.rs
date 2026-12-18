//! Changing how an account signs in needs a session that was itself signed
//! in within the last few minutes, so a stolen long-lived cookie cannot add
//! or remove a way in.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::ctx::AuthCtx;

pub const RECENT_SIGN_IN_SECS: f64 = 600.0;
pub const RECENT_LOGIN_REQUIRED: &str = "recent_login_required";

/// `Err` with a 403 `recent_login_required` unless `session_id` names a
/// live session created within [`RECENT_SIGN_IN_SECS`].
pub(crate) async fn require(ctx: &AuthCtx, session_id: Option<&str>) -> Result<(), Response> {
    let session = match session_id {
        Some(id) => ctx
            .sessions
            .get(id)
            .await
            .map_err(|e| super::server_error(&format!("load session: {e}")))?,
        None => None,
    };
    let now = super::now_secs();
    match session {
        Some(s) if s.expires_at > now && now - s.created_at <= RECENT_SIGN_IN_SECS => Ok(()),
        _ => Err(refused()),
    }
}

fn refused() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "sign in again to change how you sign in",
            "code": RECENT_LOGIN_REQUIRED,
            "max_age": RECENT_SIGN_IN_SECS,
        })),
    )
        .into_response()
}
