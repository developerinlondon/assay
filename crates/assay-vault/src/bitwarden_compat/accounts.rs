//! `/api/accounts/*` — registration + prelogin endpoints BW clients
//! call before `/identity/connect/token`. Needed for stock `bw login`
//! to work end-to-end.
//!
//! - `POST /api/accounts/prelogin` — given an email, return the user's
//!   KDF posture so the client can derive the master-key hash with the
//!   right parameters.
//! - `POST /api/accounts/register` — create a new BW account.
//! - `POST /api/accounts/register/finish` — BW v2024+ split-register
//!   alias the older clients still hit.
//!
//! Ride on assay-auth's existing UserStore + PasswordHasher.

use axum::Router;
use axum::extract::{Extension, FromRef, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::{Deserialize, Serialize};

use assay_auth::AuthCtx;
use assay_auth::state::AdminApiKeys;

use crate::ctx::VaultCaller;

fn register_allowed(caller: Option<&VaultCaller>) -> bool {
    // This router mounts at the engine root with no gate middleware,
    // so an absent identity must fail closed here.
    matches!(caller, Some(VaultCaller::Admin))
}

pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    AuthCtx: FromRef<S>,
    AdminApiKeys: FromRef<S>,
{
    Router::new()
        .route("/api/accounts/prelogin", post(prelogin::<S>))
        .route("/api/accounts/register", post(register::<S>))
        .route("/api/accounts/register/finish", post(register::<S>))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreloginBody {
    email: String,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct PreloginResponse {
    /// 0 = PBKDF2-SHA256, 1 = Argon2id.
    kdf: i32,
    kdf_iterations: u32,
    kdf_memory: Option<u32>,
    kdf_parallelism: Option<u32>,
}

async fn prelogin<S>(
    State(auth): State<AuthCtx>,
    axum::Json(body): axum::Json<PreloginBody>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    AuthCtx: FromRef<S>,
{
    // Plan §"Open questions" #1: Argon2id default for new accounts.
    // We don't store BW-specific KDF rows yet — every user gets the
    // assay-auth Argon2id default. (A per-user override row lands in
    // v0.3.x when imported PBKDF2 BW vaults need their own stamp.)
    let _ = body.email; // present-but-unused; assay-auth doesn't gate prelogin on user existence
    let _ = auth;
    axum::Json(PreloginResponse {
        kdf: 1, // Argon2id
        kdf_iterations: 3,
        kdf_memory: Some(64),
        kdf_parallelism: Some(4),
    })
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RegisterBody {
    email: String,
    name: Option<String>,
    /// BW client sends a base64 hash derived locally from the master
    /// password; we apply assay-auth's Argon2id round on top before
    /// storing.
    master_password_hash: String,
    /// Encrypted symmetric key the client sends as part of register.
    /// Stored as-is for client to round-trip on /sync; the server
    /// never decrypts.
    #[allow(dead_code)]
    key: Option<String>,
    #[allow(dead_code)]
    keys: Option<serde_json::Value>,
}

async fn register<S>(
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    caller: Option<Extension<VaultCaller>>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<RegisterBody>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    AuthCtx: FromRef<S>,
    AdminApiKeys: FromRef<S>,
{
    let bearer_is_admin = assay_auth::gate::require_admin_bearer(&headers, &keys).is_ok();
    if !bearer_is_admin && !register_allowed(caller.as_ref().map(|e| &e.0)) {
        return error_resp(
            StatusCode::FORBIDDEN,
            "forbidden",
            "registration is operator-only; accounts are provisioned by an administrator",
        );
    }
    // Conflict: user already exists.
    if let Ok(Some(_)) = auth.users.get_user_by_email(&body.email).await {
        return error_resp(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Email is already taken.",
        );
    }
    // Hash the BW-derived password input via assay-auth's Argon2id.
    let hasher = assay_auth::password::PasswordHasher::default();
    let phc = match hasher.hash(&body.master_password_hash) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(target: "assay-vault.bw", ?e, "register: hash failed");
            return error_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "hash failed",
            );
        }
    };
    let user_id = uuid::Uuid::now_v7().to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    // assay-auth's User shape: build it via the store's create_user.
    let user = assay_auth::store::User {
        id: user_id.clone(),
        email: Some(body.email.clone()),
        email_verified: false,
        display_name: body.name.clone(),
        created_at: now,
        did_slug: None,
    };
    if let Err(e) = auth.users.create_user(&user).await {
        tracing::warn!(target: "assay-vault.bw", ?e, "register: create_user failed");
        return error_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "create_user failed",
        );
    }
    if let Err(e) = auth.users.set_password_hash(&user_id, &phc).await {
        tracing::warn!(target: "assay-vault.bw", ?e, "register: set_password_hash failed");
        return error_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "set_password_hash failed",
        );
    }
    StatusCode::OK.into_response()
}

fn error_resp(status: StatusCode, code: &'static str, message: &'static str) -> Response {
    (
        status,
        axum::Json(serde_json::json!({
            "error": code,
            "error_description": message,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_requires_admin_caller() {
        assert!(register_allowed(Some(&VaultCaller::Admin)));
        assert!(!register_allowed(Some(&VaultCaller::User(
            "mallory".into()
        ))));
        assert!(!register_allowed(None));
    }
}
