//! Linking a Google identity to the signed-in account: the callback binds
//! the identity to the session that started the flow, signs nobody in, and
//! refuses an identity that already signs in to another account.

use std::collections::HashMap;

use assay_auth::AuthCtx;
use assay_auth::console::signin::{SignInStore, UpstreamLink};
use assay_auth::store::{Session, User};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::FromRef;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;
use url::Url;

use super::callback::{Harness, Idp, Reply, get, harness, sign_in};

#[derive(Clone)]
struct LinkState {
    auth: AuthCtx,
}

impl FromRef<LinkState> for AuthCtx {
    fn from_ref(s: &LinkState) -> Self {
        s.auth.clone()
    }
}

impl FromRef<LinkState> for assay_auth::state::AdminApiKeys {
    fn from_ref(_: &LinkState) -> Self {
        assay_auth::state::AdminApiKeys::empty()
    }
}

const ADA: &str = "usr_ada";
const BOB: &str = "usr_bob";
const BACK: &str = "/account/sign-in";

fn router(h: &Harness) -> Router {
    Router::new()
        .nest(
            "/auth",
            assay_auth::oidc_provider::spec_router::<LinkState>(),
        )
        .nest(
            "/api",
            assay_auth::router::engine_auth_router::<LinkState>(),
        )
        .with_state(LinkState {
            auth: h.ctx.clone(),
        })
}

async fn account(h: &Harness, id: &str, signed_in_at: f64) {
    h.ctx
        .users
        .create_user(&User {
            id: id.into(),
            email: Some(format!("{id}@example.com")),
            email_verified: true,
            display_name: Some(id.into()),
            created_at: 1.0,
            did_slug: None,
        })
        .await
        .unwrap();
    h.ctx
        .sessions
        .create(&Session {
            id: format!("sess_{id}"),
            user_id: id.into(),
            csrf_token: format!("csrf_{id}"),
            created_at: signed_in_at,
            expires_at: now() + 3600.0,
            ip_hash: None,
            user_agent_hash: None,
        })
        .await
        .unwrap();
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn claims(email: &str) -> Value {
    json!({"sub": "g-1001", "email": email, "email_verified": true, "name": "Ada"})
}

struct Begun {
    status: StatusCode,
    body: Value,
    cookies: Vec<String>,
}

async fn begin(app: &Router, user: &str) -> Begun {
    let req = Request::post("/api/me/sign-in-methods/google")
        .header(header::COOKIE, format!("assay_session=sess_{user}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "return_to": BACK }).to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let cookies = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap().to_string())
        .collect();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    Begun {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        cookies,
    }
}

/// Start linking as `starter`, then return to the callback carrying the
/// session cookie of `returning`.
async fn link_as(app: &Router, idp: &Idp, starter: &str, returning: &str, email: &str) -> Reply {
    let begun = begin(app, starter).await;
    assert_eq!(begun.status, StatusCode::OK, "{}", begun.body);
    let authorize = Url::parse(begun.body["redirect_url"].as_str().unwrap()).unwrap();
    let q: HashMap<String, String> = authorize.query_pairs().into_owned().collect();
    idp.reissue(&q["nonce"], claims(email)).await;
    let mut cookies = begun.cookies;
    cookies.push(format!("assay_session=sess_{returning}"));
    let callback = format!(
        "/auth/oidc/upstream/google/callback?state={}&iss={}&code=c-1",
        q["state"],
        url::form_urlencoded::byte_serialize(idp.issuer().as_bytes()).collect::<String>()
    );
    get(app, &callback, Some(&cookies.join("; "))).await
}

async fn rig(users: &[&str]) -> (Idp, Harness, Router) {
    let idp = Idp::start().await;
    let h = harness(&idp).await;
    let app = router(&h);
    for user in users {
        account(&h, user, now()).await;
    }
    (idp, h, app)
}

async fn links(h: &Harness, user: &str) -> Vec<UpstreamLink> {
    h.ctx
        .console
        .as_ref()
        .unwrap()
        .upstream_links(user)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_linked_identity_joins_the_signed_in_account() {
    let (idp, h, app) = rig(&[ADA]).await;
    let reply = link_as(&app, &idp, ADA, ADA, "ada@gmail.example").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(reply.location(), BACK);
    assert!(
        reply.cookie("assay_session").is_none(),
        "linking signs nobody in"
    );
    let linked = links(&h, ADA).await;
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].subject, "g-1001");
    assert_eq!(linked[0].email.as_deref(), Some("ada@gmail.example"));
    assert!(linked[0].linked_at.is_some());
}

#[tokio::test]
async fn an_identity_already_on_another_account_is_refused() {
    let (idp, h, app) = rig(&[ADA, BOB]).await;
    let first = link_as(&app, &idp, ADA, ADA, "ada@gmail.example").await;
    assert_eq!(first.status, StatusCode::SEE_OTHER, "{}", first.body);
    let second = link_as(&app, &idp, BOB, BOB, "ada@gmail.example").await;
    assert_eq!(second.status, StatusCode::CONFLICT, "{}", second.body);
    assert!(links(&h, BOB).await.is_empty(), "nothing was linked");
    assert_eq!(links(&h, ADA).await.len(), 1, "the first link stands");
}

#[tokio::test]
async fn the_callback_must_return_to_the_session_that_began_it() {
    let (idp, h, app) = rig(&[ADA, BOB]).await;
    let reply = link_as(&app, &idp, ADA, BOB, "ada@gmail.example").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    assert!(links(&h, ADA).await.is_empty());
    assert!(links(&h, BOB).await.is_empty());
}

#[tokio::test]
async fn linking_needs_a_recent_sign_in() {
    let (_idp, h, app) = rig(&[]).await;
    account(&h, ADA, now() - 3600.0).await;
    let begun = begin(&app, ADA).await;
    assert_eq!(begun.status, StatusCode::FORBIDDEN);
    assert_eq!(begun.body["code"], "recent_login_required");
    assert!(begun.cookies.is_empty());
}

#[tokio::test]
async fn signing_in_through_a_link_refreshes_its_email() {
    let (idp, h, app) = rig(&[ADA]).await;
    let reply = link_as(&app, &idp, ADA, ADA, "ada@gmail.example").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    let signed_in = sign_in(&app, &idp, "/", claims("ada.new@gmail.example")).await;
    assert_eq!(
        signed_in.status,
        StatusCode::SEE_OTHER,
        "{}",
        signed_in.body
    );
    let session = signed_in.cookie("assay_session").expect("signed in");
    let user = h.ctx.sessions.get(&session).await.unwrap().unwrap().user_id;
    assert_eq!(user, ADA, "the link resolves to its account");
    let linked = links(&h, ADA).await;
    assert_eq!(linked[0].email.as_deref(), Some("ada.new@gmail.example"));
}
