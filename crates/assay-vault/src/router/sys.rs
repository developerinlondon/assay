//! Sys-routes for sealing — seal-status / init / unseal / seal.
//!
//! Plan 17 §S7. Mounted under `/api/v1/vault/sys/*`. Admin-key gated
//! for Phase 2; the init / seal / unseal endpoints are operator-level
//! actions that bypass the per-request seal gate (you can't unseal a
//! sealed vault if every endpoint refuses sealed access).

use axum::Router;
use axum::extract::{Extension, FromRef, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};

use crate::ctx::{VaultCaller, VaultCtx};
use crate::error::VaultError;
use crate::router::{require_admin, vault_err_to_response};

pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
{
    Router::new()
        .route("/sys/seal-status", get(seal_status::<S>))
        .route("/sys/seal", post(seal_op::<S>))
        .route("/sys/unseal", post(unseal_op::<S>))
        .route("/sys/init", post(init_op::<S>))
}

#[derive(Deserialize)]
struct InitBody {
    /// Number of shares operators receive.
    shares_count: u8,
    /// Threshold needed to unseal — must be ≥ 1 and ≤ shares_count.
    threshold: u8,
}

#[derive(Serialize)]
struct InitResponse {
    kid: String,
    /// One base64-encoded share per entry. Operators MUST store these
    /// — the engine will not return them again.
    shares_b64: Vec<String>,
    threshold: u8,
    shares_count: u8,
}

async fn init_op<S>(
    State(vault): State<VaultCtx>,
    caller: Option<Extension<VaultCaller>>,
    axum::Json(body): axum::Json<InitBody>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
{
    if let Err(r) = require_admin(caller.clone()) {
        return *r;
    }
    let store = match vault.seal_store.as_ref() {
        Some(s) => s.clone(),
        None => {
            return vault_err_to_response(VaultError::Invalid(
                "sealing backend not configured on this engine".into(),
            ));
        }
    };
    match store.init_shamir(body.threshold, body.shares_count).await {
        Ok((kid, shares)) => {
            // Re-prime the runtime SealState so subsequent /sys/unseal
            // calls accumulate against the just-initialised KEK.
            vault.seal_state.seal().ok();
            // The engine continues to hold the prior KEK in memory
            // until the first reboot — by design: callers are
            // expected to seal explicitly after init when migrating
            // from plaintext to shamir, and reboot when ready to
            // require quorum unseal.
            let resp = InitResponse {
                kid,
                shares_b64: shares
                    .into_iter()
                    .map(|s| data_encoding::BASE64.encode(&s))
                    .collect(),
                threshold: body.threshold,
                shares_count: body.shares_count,
            };
            crate::router::audit(
                &vault,
                caller.clone(),
                "vault.sys.init",
                vec![
                    ("threshold", serde_json::json!(body.threshold)),
                    ("shares_count", serde_json::json!(body.shares_count)),
                ],
            )
            .await;
            (StatusCode::CREATED, axum::Json(resp)).into_response()
        }
        Err(e) => vault_err_to_response(e),
    }
}

#[derive(Serialize)]
struct SealStatusResponse {
    sealed: bool,
    method: String,
    kid: Option<String>,
    shares_progress: u8,
    share_threshold: Option<u8>,
    share_count: Option<u8>,
}

async fn seal_status<S>(
    State(vault): State<VaultCtx>,
    caller: Option<Extension<VaultCaller>>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
{
    if let Err(r) = require_admin(caller) {
        return *r;
    }
    let st = vault.seal_state.status();
    axum::Json(SealStatusResponse {
        sealed: st.sealed,
        method: st.method.as_column().to_string(),
        kid: st.kid,
        shares_progress: st.shares_progress,
        share_threshold: st.share_threshold,
        share_count: st.share_count,
    })
    .into_response()
}

async fn seal_op<S>(
    State(vault): State<VaultCtx>,
    caller: Option<Extension<VaultCaller>>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
{
    if let Err(r) = require_admin(caller.clone()) {
        return *r;
    }
    if let Err(e) = vault.seal_state.seal() {
        return vault_err_to_response(e);
    }
    crate::router::audit(&vault, caller, "vault.sys.seal", vec![]).await;
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
#[cfg_attr(not(feature = "vault-sealing-shamir"), allow(dead_code))]
struct UnsealBody {
    /// Base64-encoded share bytes — exactly the shape returned by an
    /// init ceremony (each share is one entry from the
    /// `crypto::sealing::shamir::Share` collection).
    share_b64: String,
}

async fn unseal_op<S>(
    #[cfg_attr(not(feature = "vault-sealing-shamir"), allow(unused_variables))] State(vault): State<
        VaultCtx,
    >,
    caller: Option<Extension<VaultCaller>>,
    axum::Json(body): axum::Json<UnsealBody>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
{
    if let Err(r) = require_admin(caller.clone()) {
        return *r;
    }
    #[cfg(feature = "vault-sealing-shamir")]
    {
        let share_bytes = match data_encoding::BASE64.decode(body.share_b64.as_bytes()) {
            Ok(b) => b,
            Err(_) => {
                return vault_err_to_response(VaultError::Invalid(
                    "share_b64 is not valid base64".into(),
                ));
            }
        };
        match vault.seal_state.submit_shamir_share(share_bytes) {
            Ok(st) => {
                crate::router::audit(&vault, caller.clone(), "vault.sys.unseal", vec![]).await;
                axum::Json(SealStatusResponse {
                    sealed: st.sealed,
                    method: st.method.as_column().to_string(),
                    kid: st.kid,
                    shares_progress: st.shares_progress,
                    share_threshold: st.share_threshold,
                    share_count: st.share_count,
                })
                .into_response()
            }
            Err(e) => vault_err_to_response(e),
        }
    }
    #[cfg(not(feature = "vault-sealing-shamir"))]
    {
        let _ = body;
        vault_err_to_response(VaultError::Invalid(
            "vault-sealing-shamir feature is not enabled in this build".into(),
        ))
    }
}
