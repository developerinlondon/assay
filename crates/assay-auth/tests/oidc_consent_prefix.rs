//! The consent form must post to the route it was served from, whatever
//! prefix the spec router is nested under.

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

const ISSUER: &str = "https://auth.example.com/auth";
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

async fn send(app: &Router, mut req: Request<Body>) -> axum::response::Response {
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    app.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
async fn consent_form_posts_inside_the_mount_prefix() {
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
    let app = Router::new()
        .nest("/auth", assay_auth::oidc_provider::spec_router::<State>())
        .with_state(State { auth: ctx });

    let session_cookie = format!("assay_session=sess_{OWNER}");
    let page_url = url::Url::parse(&format!(
        "{ISSUER}/authorize?response_type=code&client_id=example-app&redirect_uri={CB}\
         &scope=openid&state=st1"
    ))
    .unwrap();
    let page_req = Request::get(format!("{}?{}", page_url.path(), page_url.query().unwrap()))
        .header(header::COOKIE, &session_cookie)
        .body(Body::empty())
        .unwrap();
    let page = send(&app, page_req).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(page.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(page.headers()[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(
        page.headers()[header::CONTENT_SECURITY_POLICY],
        assay_auth::oidc_provider::mcp::pages::content_security_policy()
    );
    let resume_cookie = page
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| v.split(';').next().filter(|c| c.contains("resume")))
        .expect("resume cookie")
        .to_string();
    let resume_token = resume_cookie.split_once('=').unwrap().1.to_string();
    let html =
        String::from_utf8(to_bytes(page.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap();
    assert!(html.contains("Signed in as"));
    assert!(html.contains(&format!(r#"href="{ISSUER}/logout""#)));
    assert!(html.contains("Sign you in"));
    assert!(!html.contains("Selected organisation"));

    let action = html
        .split("action=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("form action");
    let target = page_url.join(action).unwrap();

    let form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("csrf_token", format!("csrf_{OWNER}").as_str()),
            ("resume_token", resume_token.as_str()),
            ("decision", "deny"),
        ])
        .finish();
    let post = Request::post(target.path())
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("{session_cookie}; {resume_cookie}"))
        .body(Body::from(form))
        .unwrap();
    let resp = send(&app, post).await;
    assert_ne!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "form action {action} resolved to {} which is not routed",
        target.path()
    );
    assert!(resp.status().is_redirection(), "got {}", resp.status());
}
