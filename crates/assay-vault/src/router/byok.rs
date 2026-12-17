//! BYOK HTTP handlers under `/api/v1/vault/byok` (register, status,
//! unlock, lock, unregister). The realm is always the caller's own
//! user id; admin callers have no user realm and are refused.

use axum::Router;
use axum::extract::{Extension, FromRef, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde::{Deserialize, Serialize};

use crate::byok::UNLOCK_TTL_SECS;
use crate::ctx::{VaultCaller, VaultCtx};
use crate::error::VaultError;
use crate::router::vault_err_to_response;

pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
{
    Router::new()
        .route("/byok/register", post(register::<S>))
        .route("/byok/status", get(status::<S>))
        .route("/byok/unlock", post(unlock::<S>))
        .route("/byok/lock", post(lock::<S>))
        .route("/byok", delete(unregister::<S>))
}

fn user_realm(caller: &Option<Extension<VaultCaller>>) -> Result<String, Box<Response>> {
    match caller {
        Some(Extension(VaultCaller::User(u))) => Ok(u.clone()),
        _ => Err(Box::new(vault_err_to_response(VaultError::Invalid(
            "BYOK requires a user session caller".into(),
        )))),
    }
}

fn decode_b64(name: &str, value: &str) -> Result<Vec<u8>, Box<Response>> {
    data_encoding::BASE64
        .decode(value.trim().as_bytes())
        .map_err(|_| {
            Box::new(vault_err_to_response(VaultError::Invalid(format!(
                "{name} is not valid base64"
            ))))
        })
}

#[derive(Deserialize)]
struct RegisterBody {
    wrapped_kek_b64: String,
    probe_b64: String,
}

#[derive(Serialize)]
struct RegisterResponse {
    registered: bool,
    kek_kid: String,
}

#[derive(Serialize)]
struct StatusResponse {
    registered: bool,
    unlocked: bool,
}

#[derive(Deserialize)]
struct UnlockBody {
    kek_b64: String,
}

#[derive(Serialize)]
struct UnlockResponse {
    unlocked: bool,
    ttl_secs: u64,
}

#[derive(Serialize)]
struct LockResponse {
    unlocked: bool,
}

#[derive(Serialize)]
struct UnregisterResponse {
    registered: bool,
}

fn kv_or_503(
    vault: &VaultCtx,
) -> Result<&crate::kv::KvService<crate::ctx::DynKvStore>, Box<Response>> {
    vault
        .kv
        .as_ref()
        .ok_or_else(|| Box::new(vault_err_to_response(VaultError::Sealed)))
}

async fn register<S>(
    State(vault): State<VaultCtx>,
    caller: Option<Extension<VaultCaller>>,
    axum::Json(body): axum::Json<RegisterBody>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
{
    let tenant = match user_realm(&caller) {
        Ok(t) => t,
        Err(r) => return *r,
    };
    let kv = match kv_or_503(&vault) {
        Ok(k) => k,
        Err(r) => return *r,
    };
    let wrapped = match decode_b64("wrapped_kek_b64", &body.wrapped_kek_b64) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let probe = match decode_b64("probe_b64", &body.probe_b64) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    match kv.register_byok(&tenant, &wrapped, &probe).await {
        Ok(kek_kid) => {
            crate::router::audit(
                &vault,
                caller,
                "vault.byok.register",
                vec![("tenant_id", serde_json::json!(tenant))],
            )
            .await;
            (
                StatusCode::CREATED,
                axum::Json(RegisterResponse {
                    registered: true,
                    kek_kid,
                }),
            )
                .into_response()
        }
        Err(e) => vault_err_to_response(e),
    }
}

async fn status<S>(
    State(vault): State<VaultCtx>,
    caller: Option<Extension<VaultCaller>>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
{
    let tenant = match user_realm(&caller) {
        Ok(t) => t,
        Err(r) => return *r,
    };
    let kv = match kv_or_503(&vault) {
        Ok(k) => k,
        Err(r) => return *r,
    };
    match kv.byok_status(&tenant).await {
        Ok((registered, unlocked)) => (
            StatusCode::OK,
            axum::Json(StatusResponse {
                registered,
                unlocked,
            }),
        )
            .into_response(),
        Err(e) => vault_err_to_response(e),
    }
}

async fn unlock<S>(
    State(vault): State<VaultCtx>,
    caller: Option<Extension<VaultCaller>>,
    axum::Json(body): axum::Json<UnlockBody>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
{
    let tenant = match user_realm(&caller) {
        Ok(t) => t,
        Err(r) => return *r,
    };
    let kv = match kv_or_503(&vault) {
        Ok(k) => k,
        Err(r) => return *r,
    };
    let raw = match decode_b64("kek_b64", &body.kek_b64) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let kek: [u8; 32] = match raw.as_slice().try_into() {
        Ok(k) => k,
        Err(_) => {
            return vault_err_to_response(VaultError::Invalid(
                "kek_b64 must decode to exactly 32 bytes".into(),
            ));
        }
    };
    match kv.unlock_byok(&tenant, &kek).await {
        Ok(()) => {
            crate::router::audit(
                &vault,
                caller,
                "vault.byok.unlock",
                vec![("tenant_id", serde_json::json!(tenant))],
            )
            .await;
            (
                StatusCode::OK,
                axum::Json(UnlockResponse {
                    unlocked: true,
                    ttl_secs: UNLOCK_TTL_SECS,
                }),
            )
                .into_response()
        }
        Err(e) => vault_err_to_response(e),
    }
}

async fn lock<S>(State(vault): State<VaultCtx>, caller: Option<Extension<VaultCaller>>) -> Response
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
{
    let tenant = match user_realm(&caller) {
        Ok(t) => t,
        Err(r) => return *r,
    };
    let kv = match kv_or_503(&vault) {
        Ok(k) => k,
        Err(r) => return *r,
    };
    match kv.lock_byok(&tenant) {
        Ok(()) => (StatusCode::OK, axum::Json(LockResponse { unlocked: false })).into_response(),
        Err(e) => vault_err_to_response(e),
    }
}

async fn unregister<S>(
    State(vault): State<VaultCtx>,
    caller: Option<Extension<VaultCaller>>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
{
    let tenant = match user_realm(&caller) {
        Ok(t) => t,
        Err(r) => return *r,
    };
    let kv = match kv_or_503(&vault) {
        Ok(k) => k,
        Err(r) => return *r,
    };
    match kv.unregister_byok(&tenant).await {
        Ok(true) => {
            crate::router::audit(
                &vault,
                caller,
                "vault.byok.unregister",
                vec![("tenant_id", serde_json::json!(tenant))],
            )
            .await;
            (
                StatusCode::OK,
                axum::Json(UnregisterResponse { registered: false }),
            )
                .into_response()
        }
        Ok(false) => vault_err_to_response(VaultError::NotFound),
        Err(e) => vault_err_to_response(e),
    }
}
