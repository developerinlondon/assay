//! HTTP server wiring — composes the workflow API + dashboard + auth
//! routers into one axum `Router`. URL surface:
//!
//! - `/auth/*`                   OIDC spec (discovery, authorize, token, …)
//! - `/api/v1/engine/core/*`     engine-core admin (admin-bearer-gated)
//! - `/api/v1/engine/workflow/*` workflow API (admin-bearer-gated)
//! - `/api/v1/engine/auth/*`     engine-internal auth + admin
//! - `/api/v1/vault/*`           vault module (admin-bearer-gated)
//! - `/v1/*`                     Vault/OpenBao KV2 read facade (opt-in)
//! - `/healthz`                  redirect to `/api/v1/engine/core/health`
//!
//! Per the decoupled-modules architecture: each module accepts ONLY
//! an admin bearer token at its HTTP boundary. Per-user authentication
//! and policy decisions live upstream of the engine — typically in a
//! dashboard / BFF / API gateway that validates the user session, asks
//! zanzibar if they're allowed, and then forwards the call to the
//! engine using its own admin bearer. The engine itself does not
//! resolve sessions or check zanzibar at request time.
//!
//! Share-redeem (`GET /api/v1/vault/share/{token}`) is the one route
//! that bypasses admin bearer — the biscuit token in the URL is its
//! own auth, verified inside the handler.

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use std::sync::Arc;
use tracing::info;

use assay_domain::events::EngineEventBus;
use assay_workflow::events::WorkflowEventBus;
use assay_workflow::{WorkflowCtx, WorkflowStore};

use crate::state::EngineState;

/// Compose the full `axum::Router` for the engine.
///
/// The workflow crate returns a `Router` that already embeds its state,
/// and the dashboard crate returns a `Router<Arc<DashboardCtx>>` that we
/// `.with_state()` here. Both are merged into a single stateless `Router`
/// ready for `axum::serve`. When the `auth` feature is on AND the
/// engine boot constructed an `AuthCtx`, the OIDC spec router (mounted
/// at `/auth/`) and the engine-internal auth router (mounted under
/// `/api/v1/engine/auth/`) join the composition.
fn cors_layer(origins: &[String]) -> tower_http::cors::CorsLayer {
    use axum::http::{HeaderValue, Method, header};
    let mut parsed = Vec::new();
    for origin in origins {
        match origin.parse::<HeaderValue>() {
            Ok(value) => parsed.push(value),
            Err(_) => tracing::warn!(origin, "ignoring invalid CORS origin in config"),
        }
    }
    tower_http::cors::CorsLayer::new()
        .allow_origin(parsed)
        .allow_credentials(true)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION])
}

pub fn build_app<S: WorkflowStore + Clone + 'static>(state: EngineState<S>) -> Router {
    let operator_ui_enabled = state.engine_config.dashboard.operator_enabled();
    let auth_ui_enabled = state.engine_config.dashboard.auth_ui_enabled();
    // Workflow router takes a non-optional gate closure (typechecked).
    // We supply admin_bearer_middleware as the gate; the workflow
    // crate applies it to only the authed portion of the router so
    // /health, /version, /openapi.json, /docs stay public for probes.
    let state_for_workflow = state.clone();
    let workflow_router = assay_workflow::api::router(Arc::clone(&state.workflow), |r| {
        r.layer(axum::middleware::from_fn_with_state(
            state_for_workflow,
            admin_bearer_middleware::<S>,
        ))
    });

    // `/healthz` is kept as a 1-line redirect to the new engine-core
    // health endpoint for backward-compatible k8s probes. The real
    // health response is served by the engine-core router under
    // `/api/v1/engine/core/health` (see `engine_api.rs`).
    let healthz = Router::new().route(
        "/healthz",
        get(|| async { Redirect::permanent("/api/v1/engine/core/health") }),
    );

    // Engine-core admin API. The handlers require an admin api-key
    // bearer; when `admin_api_keys` is empty every admin route returns
    // 401, so mounting unconditionally is safe for no-auth builds.
    let engine_api_router = crate::engine_api::router::<S>().with_state(state.clone());

    let mut app = workflow_router.merge(healthz).merge(engine_api_router);

    // Built-in operator SPAs. The engine ships its own browser UI —
    // auth console, vault console, workflow dashboard, engine console —
    // so a stand-alone deployment (no sysops in front) is usable from
    // a browser. SPAs prompt for an admin api-key and store it in
    // localStorage, then call the engine API with that bearer.
    // Deployments fronting the engine with sysops/gondor (or any
    // other dashboard) toggle this off at runtime with
    // `[dashboard] enabled = false` in engine.toml.
    if operator_ui_enabled {
        let dashboard_router =
            assay_dashboard::workflow_router().with_state(Arc::clone(&state.dashboard));
        let engine_console_router = assay_dashboard::engine_router();
        app = app.merge(dashboard_router).merge(engine_console_router);
    }

    // Mount the auth routers when AuthCtx is present. We bind state to
    // each router *before* nesting so the merged tree remains
    // `Router<()>` (every other sub-router has its state baked in
    // similarly). This avoids the axum requirement that all merged
    // routers share a common state parameter.
    //
    // The routers are generic over a parent state from which both
    // `AuthCtx` and `AdminApiKeys` are extractable via `FromRef`;
    // `EngineState<S>` implements both impls (see `state.rs`), so the
    // engine threads its full state in once and the auth handlers
    // pluck what they need.
    if state.auth.is_some() {
        // OIDC spec endpoints — mounted at `auth.oidc_mount` (default `/auth`). Discovery doc,
        // JWKS, authorize/token/userinfo/revoke/introspect/logout,
        // federation upstream callbacks. Stable surface that downstream
        // OIDC clients depend on.
        let spec_router =
            assay_auth::oidc_spec_router::<EngineState<S>>().with_state(state.clone());
        let mount = state.engine_config.auth.oidc_mount();
        app = if mount.is_empty() {
            app.merge(spec_router)
        } else {
            app.nest(&mount, spec_router)
        };

        // Engine-internal auth — login, logout (DELETE), whoami,
        // passkey ceremonies, admin (users/sessions/biscuit/jwks/
        // zanzibar/audit + OIDC clients/upstream CRUD). Mounted under
        // `/api/v1/engine/auth/...` so the operator-facing surface
        // sits beside the engine-core + workflow APIs.
        let mut engine_auth_router =
            assay_auth::engine_auth_router::<EngineState<S>>().with_state(state.clone());
        if !state.engine_config.auth.cors_allowed_origins.is_empty() {
            engine_auth_router = engine_auth_router
                .layer(cors_layer(&state.engine_config.auth.cors_allowed_origins));
        }
        app = app.nest("/api/v1/engine/auth", engine_auth_router);

        // Browser sign-in/recovery and the operator auth console are
        // independently gated so a public issuer does not need to expose
        // administrative HTML.
        if auth_ui_enabled {
            app = app.merge(assay_dashboard::auth_public_router_at(
                &state.engine_config.auth.oidc_mount(),
            ));
        }
        if operator_ui_enabled {
            app = app.merge(assay_dashboard::auth_console_router());
        }
    }

    // Vault module — plan 17 / v0.3.0. Mounted under /api/v1/vault when
    // both the Cargo feature is on AND a VaultCtx was composed at boot
    // (i.e. engine.modules.vault.enabled was TRUE). Phase 1 routes are
    // admin-key-gated; Phase 3+ adds biscuit-share and Phase 7 the
    // BW-compat shim's per-user session auth.
    #[cfg(feature = "vault")]
    if state.vault.is_some() {
        // Vault router requires a non-optional gate closure
        // (typechecked). We supply admin_bearer_middleware, which has
        // the share-redeem path bypass built in so /share/{token}
        // stays public (biscuit verifies in the handler).
        let state_for_vault = state.clone();
        let vault = assay_vault::router::vault_router::<EngineState<S>, _>(|r| {
            r.layer(axum::middleware::from_fn_with_state(
                state_for_vault,
                admin_bearer_middleware::<S>,
            ))
        })
        .with_state(state.clone());
        app = app.nest("/api/v1/vault", vault);

        // Vault console SPA at /vault, /vault/console, /vault/console/*.
        // Runtime-gated on the dashboard flag, same as the other SPAs.
        if operator_ui_enabled {
            app = app.merge(assay_dashboard::vault_router());
        }
    }

    #[cfg(all(feature = "vault", feature = "vault-hashicorp-compat"))]
    if state.vault.is_some() && state.engine_config.vault.hashicorp_compat.enabled {
        app = app.merge(hashicorp_compat_router(&state));
    }

    // BW-compat shim (Phase 7). Stock BW mobile / browser / CLI
    // clients hardcode /identity/* and /api/* — mount the compat
    // router at root so those clients work without a reverse-proxy
    // rewrite. Only reachable when both vault + bitwarden-compat
    // features are on AND VaultCtx + AuthCtx are composed.
    #[cfg(all(feature = "vault", feature = "vault-bitwarden-compat"))]
    if state.vault.is_some() && state.auth.is_some() {
        let bw =
            assay_vault::bitwarden_compat::router::<EngineState<S>>().with_state(state.clone());
        app = app.merge(bw);
    }

    if state.auth.is_some() {
        app = app.merge(auth_origin_router(&state.engine_config));
    }
    protect(app, &state.engine_config.server.allowed_hosts)
}

/// Redirect the public sign-in host only when no operator UI owns its root.
pub fn auth_origin_router(config: &crate::EngineConfig) -> Router {
    if !config.dashboard.auth_ui_enabled() || config.dashboard.operator_enabled() {
        return Router::new();
    }
    let origin = config
        .auth
        .public_url
        .as_ref()
        .unwrap_or(&config.server.public_url);
    let auth_host = url::Url::parse(origin)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    Router::new()
        .route("/", get(auth_origin_root))
        .with_state(auth_host)
}

/// Apply the same host checks and panic handling to an embedder's routes.
pub fn protect(mut app: Router, allowed_hosts: &[String]) -> Router {
    if !allowed_hosts.is_empty() {
        app = app.layer(axum::middleware::from_fn_with_state(
            Arc::<[String]>::from(allowed_hosts),
            allowed_host_middleware,
        ));
    }
    with_panic_guard(app)
}

fn with_panic_guard(app: Router) -> Router {
    app.layer(tower_http::catch_panic::CatchPanicLayer::custom(
        |_: Box<dyn std::any::Any + Send>| handler_panicked(),
    ))
}

/// A panicking handler answers 500 and the server keeps serving every other
/// request. The panic hook logs where it happened; the payload is not logged
/// here because it can carry request data. Only effective when the binary is
/// built with `panic = "unwind"` (the `server` profile).
fn handler_panicked() -> Response {
    tracing::error!("request handler panicked; answered 500");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
}

/// Vault / OpenBao KV2 read facade, mounted at the router root because Vault
/// clients (ESO, ansible, curl) hardcode `/v1/…` and cannot be told to use a
/// prefix. It carries the same admin-bearer gate every other module surface
/// does, translating `X-Vault-Token` into that bearer on the way in.
#[cfg(all(feature = "vault", feature = "vault-hashicorp-compat"))]
fn hashicorp_compat_router<S: WorkflowStore + Clone + 'static>(state: &EngineState<S>) -> Router {
    let compat = &state.engine_config.vault.hashicorp_compat;
    let mount = assay_vault::hashicorp_compat::Mount::new(&compat.mount);
    let state_for_gate = state.clone();
    assay_vault::hashicorp_compat::router::<EngineState<S>, _>(mount, |r| {
        r.layer(axum::middleware::from_fn_with_state(
            state_for_gate,
            admin_bearer_middleware::<S>,
        ))
    })
    .with_state(state.clone())
}

async fn auth_origin_root(
    axum::extract::State(auth_host): axum::extract::State<Option<String>>,
    headers: HeaderMap,
) -> Response {
    let request_host = request_host(&headers);
    if auth_host
        .as_deref()
        .zip(request_host.as_deref())
        .is_some_and(|(expected, actual)| expected.eq_ignore_ascii_case(actual))
    {
        return Redirect::temporary("/auth/landing").into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

async fn allowed_host_middleware(
    axum::extract::State(allowed_hosts): axum::extract::State<Arc<[String]>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request.uri().path() == "/api/v1/engine/core/health"
        || host_is_allowed(request.headers(), &allowed_hosts)
    {
        return next.run(request).await;
    }
    StatusCode::MISDIRECTED_REQUEST.into_response()
}

fn host_is_allowed(headers: &HeaderMap, allowed_hosts: &[String]) -> bool {
    if allowed_hosts.is_empty() {
        return true;
    }
    let Some(host) = request_host(headers) else {
        return false;
    };
    allowed_hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&host))
}

fn request_host(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::HOST)?.to_str().ok()?;
    value
        .parse::<axum::http::uri::Authority>()
        .ok()
        .map(|authority| authority.host().to_owned())
}

/// Validate a bearer token when the host owns authentication. Install with
/// `axum::Extension(Arc::new(verifier) as Arc<dyn BearerVerifier>)` on the
/// embedded engine router. Verify the signed token, audience and any live
/// revocation state before returning a subject. Never trust a subject header.
/// This interface cannot grant operator privileges.
#[async_trait::async_trait]
pub trait BearerVerifier: Send + Sync + 'static {
    async fn verify(&self, headers: &HeaderMap) -> Result<String, Box<Response>>;
}

async fn resource_caller(
    headers: &HeaderMap,
    extensions: &axum::http::Extensions,
    auth: Option<&assay_auth::AuthCtx>,
    keys: &crate::state::AdminApiKeys,
) -> Result<assay_vault::ctx::VaultCaller, Box<Response>> {
    use assay_vault::ctx::VaultCaller;
    if let Some(auth) = auth {
        return Ok(
            match assay_auth::gate::require_admin_or_jwt(headers, auth, keys).await? {
                None => VaultCaller::Admin,
                Some(sub) => VaultCaller::User(sub),
            },
        );
    }
    let Err(refusal) = assay_auth::gate::require_admin_bearer(headers, keys) else {
        return Ok(VaultCaller::Admin);
    };
    let Some(verifier) = extensions.get::<Arc<dyn BearerVerifier>>() else {
        return Err(refusal);
    };
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .is_some_and(|(scheme, token)| {
            scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty()
        });
    if !bearer {
        return Err(refusal);
    }
    let subject = verifier.verify(headers).await?;
    if subject.trim().is_empty() {
        return Err(refusal);
    }
    Ok(VaultCaller::User(subject))
}

/// Resource-server middleware applied to every engine module router.
/// Accepts EITHER the operator admin api-key (service-to-service /
/// break-glass) OR a JWT from a configured trusted issuer (per-user
/// resource-server pattern). No session, no zanzibar — policy lives
/// upstream.
///
/// The one bypass: vault share-redeem (`GET /share/{token}` —
/// path-relative because this middleware runs INSIDE the nested
/// `/api/v1/vault` router, after axum has stripped the prefix).
/// `/share/revoke` is excluded — it's an admin operation that mints
/// or revokes tokens. The biscuit token in the share-redeem URL is
/// its own authentication.
async fn admin_bearer_middleware<S: WorkflowStore + Clone + 'static>(
    axum::extract::State(state): axum::extract::State<EngineState<S>>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path();
    if (path.starts_with("/share/") && path != "/share/revoke")
        || (path.starts_with("/api/v1/vault/share/") && path != "/api/v1/vault/share/revoke")
    {
        return next.run(request).await;
    }
    let keys = crate::state::AdminApiKeys(Arc::clone(&state.admin_api_keys));
    let caller = match resource_caller(
        request.headers(),
        request.extensions(),
        state.auth.as_ref(),
        &keys,
    )
    .await
    {
        Ok(caller) => caller,
        Err(r) => return *r,
    };
    request.extensions_mut().insert(caller);
    next.run(request).await
}

/// Bind a TCP listener on `bind_addr` and serve the composed app.
///
/// Convenience wrapper that composes [`EngineState`] into an
/// [`axum::Router`] via [`build_app`] and hands off to
/// [`bind_and_serve`]. Used by the standalone `assay-engine` binary.
pub async fn serve<S: WorkflowStore + Clone + 'static>(
    bind_addr: &str,
    state: EngineState<S>,
) -> anyhow::Result<()> {
    let app = build_app(state);
    bind_and_serve(bind_addr, app).await
}

/// Bind a TCP listener on `bind_addr` and serve a pre-built
/// [`axum::Router`].
///
/// Used by [`crate::run`] (after `embedded::build` returns the
/// composed router) and by downstream embedders who want to add
/// their own middleware / merge with their own router before
/// serving.
///
/// Routes an embedder merges or nests after [`build_app`] sit outside
/// its panic guard: wrap them in `tower_http::catch_panic` too, or one
/// panicking handler still drops its connection without a response.
pub async fn bind_and_serve(bind_addr: &str, app: axum::Router) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .map_err(|e| anyhow::anyhow!("bind {bind_addr}: {e}"))?;
    let actual = listener.local_addr()?;
    info!(target: "assay-engine", %actual, "listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// Start a `WorkflowCtx` around the given store. Authentication +
/// authorization are no longer the workflow's concern — the engine
/// wraps the workflow router with a gate middleware ([`build_app`])
/// that handles all of that.
pub fn build_workflow_ctx<S: WorkflowStore + 'static>(store: S) -> Arc<WorkflowCtx<S>> {
    let ctx = WorkflowCtx::start(Arc::new(store)).with_binary_version(env!("CARGO_PKG_VERSION"));
    Arc::new(ctx)
}

/// Like [`build_workflow_ctx`] but also wires the engine-wide event
/// bus into the workflow context so SSE + the dispatch-wakeup loop see
/// state transitions.
pub fn build_workflow_ctx_with_bus<S: WorkflowStore + 'static>(
    store: S,
    bus: Arc<dyn EngineEventBus>,
) -> Arc<WorkflowCtx<S>> {
    let ctx = WorkflowCtx::start(Arc::new(store))
        .with_binary_version(env!("CARGO_PKG_VERSION"))
        .with_event_bus(WorkflowEventBus::new(bus));
    Arc::new(ctx)
}

#[cfg(test)]
mod embedded_verifier_tests {
    use super::*;
    use crate::state::AdminApiKeys;
    use assay_vault::ctx::VaultCaller;
    use axum::http::Extensions;

    struct Verifier;

    #[async_trait::async_trait]
    impl BearerVerifier for Verifier {
        async fn verify(&self, headers: &HeaderMap) -> Result<String, Box<Response>> {
            match headers[header::AUTHORIZATION].to_str() {
                Ok("Bearer valid") => Ok("user-1".to_string()),
                Ok("Bearer blank") => Ok(" ".to_string()),
                _ => Err(Box::new(StatusCode::FORBIDDEN.into_response())),
            }
        }
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn an_extension_cannot_override_the_builtin_verifier() {
        use assay_auth::store::{SqliteSessionStore, SqliteUserStore};
        let pool = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let auth = assay_auth::AuthCtx::new(
            Arc::new(SqliteUserStore::new(pool.clone())),
            Arc::new(SqliteSessionStore::new(pool)),
        );
        let keys = AdminApiKeys::empty();
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer valid".parse().unwrap());
        let mut ext = Extensions::new();
        ext.insert(Arc::new(Verifier) as Arc<dyn BearerVerifier>);
        let denied = resource_caller(&headers, &ext, Some(&auth), &keys)
            .await
            .unwrap_err();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn only_an_installed_verifier_can_supply_a_user() {
        let keys = AdminApiKeys::from_keys(["operator"]);
        let mut headers = HeaderMap::new();
        headers.insert("x-subject", "untrusted".parse().unwrap());
        headers.insert(header::AUTHORIZATION, "Bearer valid".parse().unwrap());
        let mut ext = Extensions::new();
        let denied = resource_caller(&headers, &ext, None, &keys)
            .await
            .unwrap_err();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        ext.insert(Arc::new(Verifier) as Arc<dyn BearerVerifier>);
        let caller = resource_caller(&headers, &ext, None, &keys).await.unwrap();
        assert_eq!(caller.user_id(), Some("user-1"));
        headers.insert(header::AUTHORIZATION, "Bearer operator".parse().unwrap());
        let admin = resource_caller(&headers, &ext, None, &keys).await.unwrap();
        assert!(matches!(admin, VaultCaller::Admin));

        headers.insert(header::AUTHORIZATION, "Bearer invalid".parse().unwrap());
        let invalid = resource_caller(&headers, &ext, None, &keys)
            .await
            .unwrap_err();
        assert_eq!(invalid.status(), StatusCode::FORBIDDEN);
        headers.insert(header::AUTHORIZATION, "Bearer blank".parse().unwrap());
        let blank = resource_caller(&headers, &ext, None, &keys)
            .await
            .unwrap_err();
        assert_eq!(blank.status(), StatusCode::UNAUTHORIZED);
        headers.insert(header::AUTHORIZATION, "Basic valid".parse().unwrap());
        let other = resource_caller(&headers, &ext, None, &keys)
            .await
            .unwrap_err();
        assert_eq!(other.status(), StatusCode::UNAUTHORIZED);
        headers.remove(header::AUTHORIZATION);
        let missing = resource_caller(&headers, &ext, None, &keys)
            .await
            .unwrap_err();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    }
}

#[cfg(test)]
mod host_boundary_tests {
    use axum::extract::State;
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};

    use super::{auth_origin_root, host_is_allowed};

    #[tokio::test]
    async fn auth_origin_root_enters_public_auth_while_engine_root_stays_hidden() {
        let mut auth_headers = HeaderMap::new();
        auth_headers.insert(header::HOST, HeaderValue::from_static("auth.assay.rs"));
        let auth = auth_origin_root(State(Some("auth.assay.rs".to_string())), auth_headers).await;
        assert_eq!(auth.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(auth.headers()[header::LOCATION], "/auth/landing");

        let mut engine_headers = HeaderMap::new();
        engine_headers.insert(header::HOST, HeaderValue::from_static("engine.assay.rs"));
        let engine =
            auth_origin_root(State(Some("auth.assay.rs".to_string())), engine_headers).await;
        assert_eq!(engine.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn configured_hosts_are_case_insensitive_and_port_agnostic() {
        let allowed = vec!["auth.assay.rs".to_string(), "engine.assay.rs".to_string()];
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("AUTH.ASSAY.RS:443"));

        assert!(host_is_allowed(&headers, &allowed));
    }

    #[test]
    fn unknown_and_missing_hosts_are_rejected_when_the_allowlist_is_configured() {
        let allowed = vec!["auth.assay.rs".to_string(), "engine.assay.rs".to_string()];
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("assay-auth.fly.dev"));

        assert!(!host_is_allowed(&headers, &allowed));
        assert!(!host_is_allowed(&HeaderMap::new(), &allowed));
    }

    #[test]
    fn an_empty_allowlist_preserves_embedded_and_local_callers() {
        assert!(host_is_allowed(&HeaderMap::new(), &[]));
    }
}

#[cfg(test)]
mod panic_guard_tests {
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;

    use super::with_panic_guard;

    #[tokio::test]
    async fn a_panicking_handler_fails_its_request_and_the_server_keeps_serving() {
        let app = with_panic_guard(
            Router::new()
                .route(
                    "/boom",
                    get(|| async {
                        if true {
                            panic!("handler bug");
                        }
                        "unreachable"
                    }),
                )
                .route("/ok", get(|| async { "ok" })),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let http = reqwest::Client::new();
        let boom = http.get(format!("{base}/boom")).send().await.unwrap();
        assert_eq!(boom.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let ok = http.get(format!("{base}/ok")).send().await.unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.text().await.unwrap(), "ok");
    }
}
