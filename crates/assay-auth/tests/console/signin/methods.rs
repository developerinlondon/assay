//! Sign-in methods: the account lists its ways in, never loses its last one,
//! and changes them only from a session signed in within the last ten
//! minutes.

use assay_auth::console::signin::{SignInStore, UpstreamLink};
use assay_auth::password::PasswordHasher;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::harness::console_lab_on;
use super::lab::{Auth, Lab, OWNER, STRANGER};
use super::passkey;

const PASSWORD: &str = "correct horse battery staple";

async fn set_password(l: &Lab, user: &str) {
    let hash = PasswordHasher::default().hash(PASSWORD).unwrap();
    l.ctx.users.set_password_hash(user, &hash).await.unwrap();
}

async fn link(l: &Lab, user: &str, subject: &str) -> bool {
    l.ctx
        .console
        .as_ref()
        .unwrap()
        .link_upstream_once(
            user,
            &UpstreamLink {
                provider: "google".into(),
                subject: subject.into(),
                email: Some(format!("{user}@gmail.example")),
                linked_at: Some(1_700_000_000.0),
            },
        )
        .await
        .unwrap()
}

async fn stale(l: &Lab, user: &str) {
    l.exec(
        "UPDATE auth.sessions SET created_at = 1 WHERE id = ?",
        &[&format!("sess_{user}")],
    )
    .await;
}

async fn passkey_ids(l: &Lab) -> Vec<String> {
    let r = l
        .call("GET", "/api/me/passkeys", Auth::Session(OWNER), None)
        .await;
    r.body["passkeys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap().to_string())
        .collect()
}

async fn unlink(l: &Lab) -> (StatusCode, Value) {
    let r = l
        .call(
            "DELETE",
            "/api/me/sign-in-methods/google",
            Auth::Session(OWNER),
            None,
        )
        .await;
    (r.status, r.body)
}

async fn remove_passkey(l: &Lab, id: &str) -> (StatusCode, Value) {
    let r = l
        .call(
            "DELETE",
            &format!("/api/me/passkeys/{id}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    (r.status, r.body)
}

async fn the_methods_are_listed_without_the_upstream_subject(pg: bool) {
    let Some(l) = console_lab_on(pg).await else {
        return;
    };
    set_password(&l, OWNER).await;
    l.ctx.users.add_passkey(OWNER, &passkey(7)).await.unwrap();
    assert!(link(&l, OWNER, "google-sub-owner").await);
    let r = l
        .call("GET", "/api/me/sign-in-methods", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["password"]["set"], json!(true));
    assert_eq!(r.body["passkeys"].as_array().unwrap().len(), 1);
    assert_eq!(r.body["linked"][0]["provider"], "google");
    assert_eq!(
        r.body["linked"][0]["email"],
        format!("{OWNER}@gmail.example")
    );
    assert_eq!(r.body["linked"][0]["linked_at"], json!(1_700_000_000.0));
    assert!(r.body["recent_until"].as_f64().unwrap() > 0.0);
    assert!(
        !r.body.to_string().contains("google-sub-owner"),
        "the upstream subject is never shown"
    );
    let r = l
        .call(
            "GET",
            "/api/me/sign-in-methods",
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(r.body["password"]["set"], json!(false));
    assert!(r.body["linked"].as_array().unwrap().is_empty());
    l.finish().await;
}

#[tokio::test]
async fn the_methods_are_listed_without_the_upstream_subject_sqlite() {
    the_methods_are_listed_without_the_upstream_subject(false).await;
}

#[tokio::test]
async fn the_methods_are_listed_without_the_upstream_subject_pg() {
    the_methods_are_listed_without_the_upstream_subject(true).await;
}

async fn the_last_method_of_each_kind_stays(pg: bool) {
    let Some(l) = console_lab_on(pg).await else {
        return;
    };
    assert!(link(&l, OWNER, "google-sub-owner").await);
    let (status, body) = unlink(&l).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a lone linked identity stays: {body}"
    );
    assert_eq!(body["code"], "last_sign_in_method");

    l.ctx.users.add_passkey(OWNER, &passkey(7)).await.unwrap();
    let ids = passkey_ids(&l).await;
    let (status, _) = remove_passkey(&l, &ids[0]).await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a passkey goes while the linked identity remains"
    );
    let (status, body) = unlink(&l).await;
    assert_eq!(status, StatusCode::CONFLICT, "and then the identity stays");
    assert_eq!(body["code"], "last_sign_in_method");

    set_password(&l, OWNER).await;
    let (status, _) = unlink(&l).await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a password is a way in, so the identity may go"
    );
    let (status, _) = unlink(&l).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "nothing left to unlink");
    l.finish().await;
}

#[tokio::test]
async fn the_last_method_of_each_kind_stays_sqlite() {
    the_last_method_of_each_kind_stays(false).await;
}

#[tokio::test]
async fn the_last_method_of_each_kind_stays_pg() {
    the_last_method_of_each_kind_stays(true).await;
}

async fn a_lone_passkey_stays(pg: bool) {
    let Some(l) = console_lab_on(pg).await else {
        return;
    };
    l.ctx.users.add_passkey(OWNER, &passkey(7)).await.unwrap();
    let ids = passkey_ids(&l).await;
    let (status, body) = remove_passkey(&l, &ids[0]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "last_sign_in_method");
    assert_eq!(passkey_ids(&l).await.len(), 1);
    l.finish().await;
}

#[tokio::test]
async fn a_lone_passkey_stays_sqlite() {
    a_lone_passkey_stays(false).await;
}

#[tokio::test]
async fn a_lone_passkey_stays_pg() {
    a_lone_passkey_stays(true).await;
}

async fn racing_removals_leave_a_way_in(pg: bool) {
    let Some(l) = console_lab_on(pg).await else {
        return;
    };
    for round in 0..5u8 {
        l.ctx
            .users
            .add_passkey(OWNER, &passkey(20 + round))
            .await
            .unwrap();
        assert!(link(&l, OWNER, &format!("google-sub-{round}")).await);
        let id = passkey_ids(&l).await.remove(0);
        let ((passkey, _), (identity, _)) = tokio::join!(remove_passkey(&l, &id), unlink(&l));
        let mut outcomes = [passkey, identity];
        outcomes.sort();
        assert_eq!(
            outcomes,
            [StatusCode::NO_CONTENT, StatusCode::CONFLICT],
            "round {round}: one removal wins, the other is the last way in"
        );
        let left = passkey_ids(&l).await.len()
            + l.ctx
                .console
                .as_ref()
                .unwrap()
                .upstream_links(OWNER)
                .await
                .unwrap()
                .len();
        assert_eq!(left, 1, "round {round}");
        l.exec("DELETE FROM auth.passkeys WHERE user_id = ?", &[OWNER])
            .await;
        l.exec("DELETE FROM auth.user_upstream WHERE user_id = ?", &[OWNER])
            .await;
    }
    l.finish().await;
}

#[tokio::test]
async fn racing_removals_leave_a_way_in_sqlite() {
    racing_removals_leave_a_way_in(false).await;
}

#[tokio::test]
async fn racing_removals_leave_a_way_in_pg() {
    racing_removals_leave_a_way_in(true).await;
}

struct Raw {
    status: StatusCode,
    session: Option<String>,
}

async fn raw(l: &Lab, method: &str, uri: &str, session: &str, body: Option<Value>) -> Raw {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("assay_session={session}"))
        .header(header::CONTENT_TYPE, "application/json");
    let req = req
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let resp = l.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let session = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| c.strip_prefix("assay_session="))
        .and_then(|c| c.split(';').next())
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let _ = to_bytes(resp.into_body(), 1 << 20).await;
    Raw { status, session }
}

async fn changes_need_a_recent_sign_in(pg: bool) {
    let Some(l) = console_lab_on(pg).await else {
        return;
    };
    set_password(&l, OWNER).await;
    l.ctx.users.add_passkey(OWNER, &passkey(7)).await.unwrap();
    l.ctx.users.add_passkey(OWNER, &passkey(8)).await.unwrap();
    assert!(link(&l, OWNER, "google-sub-owner").await);
    let ids = passkey_ids(&l).await;
    stale(&l, OWNER).await;

    let passkey_path = format!("/api/me/passkeys/{}", ids[0]);
    let attempts: [(&str, &str, Option<Value>); 6] = [
        ("PATCH", &passkey_path, Some(json!({ "name": "Laptop" }))),
        ("DELETE", &passkey_path, None),
        ("DELETE", "/api/me/sign-in-methods/google", None),
        ("POST", "/api/me/sign-in-methods/google", None),
        (
            "PUT",
            "/api/password",
            Some(json!({ "password": "a new long password", "current_password": PASSWORD })),
        ),
        ("POST", "/api/passkey/register/start", Some(json!({}))),
    ];
    for (method, uri, body) in attempts {
        let r = l.call(method, uri, Auth::Session(OWNER), body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_eq!(r.body["code"], "recent_login_required", "{method} {uri}");
    }
    assert_eq!(passkey_ids(&l).await.len(), 2, "nothing was removed");
    let r = l
        .call("GET", "/api/me/sign-in-methods", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "reading needs no recent sign-in");
    assert_eq!(r.body["linked"].as_array().unwrap().len(), 1);

    let old = format!("sess_{OWNER}");
    let wrong = raw(
        &l,
        "POST",
        "/api/me/reauth",
        &old,
        Some(json!({ "method": "password", "password": "not it" })),
    )
    .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert!(wrong.session.is_none());
    assert!(l.ctx.sessions.get(&old).await.unwrap().is_some());

    let fresh = raw(
        &l,
        "POST",
        "/api/me/reauth",
        &old,
        Some(json!({ "method": "password", "password": PASSWORD })),
    )
    .await;
    assert_eq!(fresh.status, StatusCode::OK);
    let fresh = fresh.session.expect("a new session cookie");
    assert_ne!(fresh, old);
    assert!(
        l.ctx.sessions.get(&old).await.unwrap().is_none(),
        "the stale session is replaced"
    );
    let r = raw(&l, "DELETE", &passkey_path, &fresh, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "the fresh session may");
    l.finish().await;
}

#[tokio::test]
async fn changes_need_a_recent_sign_in_sqlite() {
    changes_need_a_recent_sign_in(false).await;
}

#[tokio::test]
async fn changes_need_a_recent_sign_in_pg() {
    changes_need_a_recent_sign_in(true).await;
}

async fn reauth_through_an_upstream_needs_it_linked(pg: bool) {
    let Some(l) = console_lab_on(pg).await else {
        return;
    };
    let body = json!({ "method": "upstream", "provider": "google" });
    let r = l
        .call(
            "POST",
            "/api/me/reauth",
            Auth::Session(OWNER),
            Some(body.clone()),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(link(&l, OWNER, "google-sub-owner").await);
    let r = l
        .call("POST", "/api/me/reauth", Auth::Session(OWNER), Some(body))
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(
        r.body["redirect_url"]
            .as_str()
            .unwrap()
            .ends_with("/oidc/upstream/google/start")
    );
    l.finish().await;
}

#[tokio::test]
async fn reauth_through_an_upstream_needs_it_linked_sqlite() {
    reauth_through_an_upstream_needs_it_linked(false).await;
}

#[tokio::test]
async fn reauth_through_an_upstream_needs_it_linked_pg() {
    reauth_through_an_upstream_needs_it_linked(true).await;
}

async fn one_identity_links_to_one_account(pg: bool) {
    let Some(l) = console_lab_on(pg).await else {
        return;
    };
    assert!(link(&l, OWNER, "google-sub-shared").await);
    assert!(
        !link(&l, STRANGER, "google-sub-shared").await,
        "an identity already linked elsewhere is refused"
    );
    let store = l.ctx.console.as_ref().unwrap();
    assert!(store.upstream_links(STRANGER).await.unwrap().is_empty());
    assert_eq!(store.upstream_links(OWNER).await.unwrap().len(), 1);
    l.finish().await;
}

#[tokio::test]
async fn one_identity_links_to_one_account_sqlite() {
    one_identity_links_to_one_account(false).await;
}

#[tokio::test]
async fn one_identity_links_to_one_account_pg() {
    one_identity_links_to_one_account(true).await;
}
