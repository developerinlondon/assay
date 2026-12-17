//! HTTP surface for the vault module — Phase 1 ships KV + transit.
//!
//! Plan 17 §S1 (KV v2) and §S2 (transit). Mounted by the engine under
//! `/api/v1/vault/*`.
//!
//! Auth at the router boundary is **typechecked-mandatory**:
//! [`vault_router`] takes a `gate: FnOnce(Router) -> Router` argument
//! that the caller MUST supply. Failing to supply a gate is a compile
//! error — you cannot construct an unauthenticated vault router.
//!
//! The engine's gate is admin-bearer + (optional) JWT-from-trusted-
//! issuer via [`assay_auth::gate::require_admin_or_jwt`]. The handlers
//! themselves carry no per-handler auth — the gate is the single
//! enforcement point.
//!
//! Share-redeem (`GET /share/{token}`) verifies the biscuit token in
//! the handler itself. Callers must either include a path-prefix
//! bypass in their gate (the engine does this) OR accept that
//! share-redeem also requires bearer auth in their deployment.

use axum::Router;
use axum::extract::FromRef;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::ctx::VaultCtx;

#[cfg(feature = "vault-kv")]
mod byok;
#[cfg(feature = "vault-collections")]
mod collections;
#[cfg(any(
    feature = "vault-dynamic-postgres",
    feature = "vault-dynamic-aws",
    feature = "vault-dynamic-gcp",
    feature = "vault-dynamic-kubernetes",
))]
mod dynamic;
#[cfg(feature = "vault-kv")]
mod kv;
#[cfg(feature = "vault-share")]
mod share;
mod sys;
#[cfg(feature = "vault-transit")]
mod transit;

/// Compose the vault HTTP router. Generic over a parent state from
/// which [`VaultCtx`] is extractable via `FromRef`. The engine binary's
/// `EngineState<S>` satisfies this; tests can use a thin parent state.
///
/// The `gate` argument is the wire-boundary auth layer; the embedder
/// supplies it as a closure that wraps the composed router (typically
/// `|r| r.layer(my_auth_middleware)`). The type signature makes the
/// gate **non-optional** — you cannot construct an unauthenticated
/// vault router. Tests that want no gating can pass a pass-through
/// closure `|r| r`.
pub fn vault_router<S, F>(gate: F) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    VaultCtx: FromRef<S>,
    F: FnOnce(Router<S>) -> Router<S>,
{
    let mut r = Router::new().merge(sys::router::<S>());
    // BW-compat shim mounts at /identity/* + /api/* (unprefixed); the
    // engine nests THIS router under /api/v1/vault/*. The BW-compat
    // routes therefore appear under /api/v1/vault/identity/* and
    // /api/v1/vault/api/*. The engine's lib.rs additionally mounts
    // the compat router at the top level so stock BW clients (which
    // hardcode /identity and /api) can talk directly.
    #[cfg(feature = "vault-kv")]
    {
        r = r.merge(kv::router::<S>());
    }
    #[cfg(feature = "vault-transit")]
    {
        r = r.merge(transit::router::<S>());
    }
    #[cfg(feature = "vault-collections")]
    {
        r = r.merge(collections::router::<S>());
    }
    #[cfg(feature = "vault-kv")]
    {
        r = r.merge(byok::router::<S>());
    }
    #[cfg(feature = "vault-share")]
    {
        r = r.merge(share::router::<S>());
    }
    #[cfg(any(
        feature = "vault-dynamic-postgres",
        feature = "vault-dynamic-aws",
        feature = "vault-dynamic-gcp",
        feature = "vault-dynamic-kubernetes",
    ))]
    {
        r = r.merge(dynamic::router::<S>());
    }
    gate(r)
}

pub(crate) async fn audit(
    vault: &crate::ctx::VaultCtx,
    caller: Option<axum::extract::Extension<crate::ctx::VaultCaller>>,
    event: &str,
    fields: Vec<(&str, serde_json::Value)>,
) {
    let mut ev = crate::audit::AuditEvent::now(event.to_string());
    ev.actor = match caller {
        Some(axum::extract::Extension(crate::ctx::VaultCaller::User(u))) => Some(u),
        Some(axum::extract::Extension(crate::ctx::VaultCaller::Admin)) => Some("admin".to_string()),
        None => None,
    };
    for (k, v) in fields {
        ev.fields.insert(k.to_string(), v);
    }
    vault.audit.dispatch(&ev).await;
}

pub(crate) fn require_admin(
    caller: Option<axum::extract::Extension<crate::ctx::VaultCaller>>,
) -> Result<(), Box<Response>> {
    match caller {
        Some(axum::extract::Extension(crate::ctx::VaultCaller::User(_))) => Err(Box::new(
            vault_err_to_response(crate::error::VaultError::Forbidden),
        )),
        _ => Ok(()),
    }
}

pub(crate) fn kv_tenant_of(
    caller: Option<axum::extract::Extension<crate::ctx::VaultCaller>>,
) -> String {
    caller
        .map(|e| e.0.kv_tenant().to_string())
        .unwrap_or_else(|| crate::ctx::LEGACY_TENANT_ID.to_string())
}

/// Map a [`crate::error::VaultError`] to an HTTP response. Centralised
/// so KV and transit handlers stay terse.
pub(crate) fn vault_err_to_response(e: crate::error::VaultError) -> Response {
    use crate::error::VaultError as E;
    let (status, code) = match &e {
        E::NotFound => (StatusCode::NOT_FOUND, "not_found"),
        E::Forbidden => (StatusCode::FORBIDDEN, "forbidden"),
        E::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
        E::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid"),
        E::Crypto(_) => (StatusCode::INTERNAL_SERVER_ERROR, "crypto_error"),
        E::Sealed => (StatusCode::SERVICE_UNAVAILABLE, "sealed"),
        E::Backend(_) => (StatusCode::INTERNAL_SERVER_ERROR, "backend_error"),
    };
    (
        status,
        axum::Json(serde_json::json!({
            "error": code,
            "error_description": e.to_string(),
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Extension;
    use axum::http::StatusCode;

    #[test]
    fn require_admin_rejects_jwt_user_only() {
        let user = require_admin(Some(Extension(crate::ctx::VaultCaller::User(
            "mallory".into(),
        ))));
        assert_eq!(user.unwrap_err().status(), StatusCode::FORBIDDEN);
        assert!(require_admin(Some(Extension(crate::ctx::VaultCaller::Admin))).is_ok());
        assert!(require_admin(None).is_ok());
    }
}
