//! With the spec router at the host root the issuer is the bare origin, and
//! every endpoint the discovery document advertises must be a real route
//! that coexists with the other root-mounted auth surfaces.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-oidc-provider",
    feature = "auth-jwt",
    feature = "auth-session"
))]

mod common;
#[path = "lifecycle/lab.rs"]
mod lab;

use std::net::SocketAddr;
use std::sync::Arc;

use assay_auth::AuthCtx;
use assay_auth::jwt::{JwtConfig, generate_ephemeral_ed25519};
use assay_auth::oidc_provider::OidcProviderConfig;
use assay_auth::oidc_provider::store::*;
use assay_auth::oidc_provider::types::OidcClient;
use assay_auth::store::{SqliteSessionStore, SqliteUserStore};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, FromRef};
use axum::http::{Request, StatusCode, header};
use lab::{OWNER, add_user};
use tower::ServiceExt;

const ISSUER: &str = "https://auth.example.com";
const CB: &str = "https://app.example.com/callback";

#[derive(Clone)]
struct State {
    auth: AuthCtx,
}

impl FromRef<State> for AuthCtx {
    fn from_ref(s: &State) -> Self {
        s.auth.clone()
    }
}

impl FromRef<State> for assay_auth::state::AdminApiKeys {
    fn from_ref(_: &State) -> Self {
        assay_auth::state::AdminApiKeys::empty()
    }
}

async fn send(app: &Router, mut req: Request<Body>) -> axum::response::Response {
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    app.clone().oneshot(req).await.unwrap()
}

async fn body_string(resp: axum::response::Response) -> String {
    String::from_utf8(to_bytes(resp.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap()
}

async fn root_app() -> Router {
    let pool = common::setup_sqlite().await;
    let jwt = JwtConfig::new(ISSUER.to_string(), vec!["engine".to_string()]);
    jwt.set_active(generate_ephemeral_ed25519("k1").unwrap(), Vec::new());
    let clients = SqliteOidcClientStore::new(pool.clone()).into_dyn();
    let mut client = OidcClient::new("example-app", "Example App", 1.0);
    client.redirect_uris = vec![CB.to_string()];
    client.pkce_required = false;
    clients.create(&client).await.unwrap();
    let provider = OidcProviderConfig::new(
        ISSUER,
        url::Url::parse(ISSUER).unwrap(),
        clients,
        SqliteOidcUpstreamStore::new(pool.clone()).into_dyn(),
        SqliteOidcCodeStore::new(pool.clone()).into_dyn(),
        SqliteOidcRefreshStore::new(pool.clone()).into_dyn(),
        SqliteOidcSessionStore::new(pool.clone()).into_dyn(),
        SqliteOidcConsentStore::new(pool.clone()).into_dyn(),
        SqliteOidcUpstreamStateStore::new(pool.clone()).into_dyn(),
    );
    let users = Arc::new(SqliteUserStore::new(pool.clone()));
    let sessions = Arc::new(SqliteSessionStore::new(pool.clone()));
    add_user(users.as_ref(), sessions.as_ref(), OWNER).await;
    let ctx = AuthCtx::new(users, sessions)
        .with_jwt(jwt)
        .with_oidc_provider(provider);
    // The same merge order the engine uses; axum panics on a route overlap.
    Router::new()
        .merge(assay_auth::oidc_spec_router::<State>())
        .merge(assay_auth::oidc_provider::mcp::root_routes::<State>())
        .nest(
            "/api/v1/engine/auth",
            assay_auth::engine_auth_router::<State>(),
        )
        .merge(assay_auth::agent_identity::publisher_router::<State>())
        .with_state(State { auth: ctx })
}

#[tokio::test]
async fn discovery_at_the_root_advertises_only_routed_endpoints() {
    let app = root_app().await;
    let resp = send(
        &app,
        Request::get("/.well-known/openid-configuration")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let doc: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(doc["issuer"], ISSUER);

    for key in [
        "authorization_endpoint",
        "token_endpoint",
        "userinfo_endpoint",
        "jwks_uri",
        "revocation_endpoint",
        "introspection_endpoint",
        "end_session_endpoint",
    ] {
        let url = url::Url::parse(doc[key].as_str().unwrap()).unwrap();
        assert!(
            !url.path().starts_with("/auth/"),
            "{key} still under /auth: {url}"
        );
        let resp = send(&app, Request::get(url.path()).body(Body::empty()).unwrap()).await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND, "{key} {url} unrouted");
    }

    let upstream = send(
        &app,
        Request::get("/oidc/upstream/google/callback")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_ne!(upstream.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        assay_auth::oidc_provider::upstream_callback_url(
            &url::Url::parse(ISSUER).unwrap(),
            "google"
        ),
        "https://auth.example.com/oidc/upstream/google/callback"
    );
}

#[tokio::test]
async fn consent_form_posts_to_the_root_mount() {
    let app = root_app().await;
    let page = send(
        &app,
        Request::get(format!(
            "/authorize?response_type=code&client_id=example-app&redirect_uri={CB}\
             &scope=openid&state=st1"
        ))
        .header(header::COOKIE, format!("assay_session=sess_{OWNER}"))
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert_eq!(page.status(), StatusCode::OK);
    let html = body_string(page).await;
    assert!(
        html.contains(r#"action="https://auth.example.com/authorize/consent""#),
        "{html}"
    );
}
