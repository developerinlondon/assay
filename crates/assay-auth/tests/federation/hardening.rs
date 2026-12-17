//! Server errors carry a logged reference; invite-only linking, new-account
//! emails, the auth epoch and the password-login limits.

use assay_auth::session::SessionManager;
use assay_auth::store::{ClaimOutcome, User};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt;

use super::callback::{Harness, Idp, RETURN_TO, assert_signed_in, harness_opts, sign_in};
use super::email_claim::{auth_epoch, linked};

const EMAIL: &str = "member@example.com";
const PASSWORD: &str = "member-password-1";

fn claims(email: &str, email_verified: bool) -> serde_json::Value {
    serde_json::json!({"sub": "google-2002", "email": email,
                       "email_verified": email_verified, "name": "Member"})
}

async fn account(h: &Harness, email_verified: bool) -> String {
    let id = "usr_member".to_string();
    h.ctx
        .users
        .create_user(&User {
            id: id.clone(),
            email: Some(EMAIL.into()),
            email_verified,
            display_name: None,
            created_at: 1.0,
            did_slug: None,
        })
        .await
        .unwrap();
    let hash = assay_auth::password::PasswordHasher::default()
        .hash(PASSWORD)
        .unwrap();
    h.ctx.users.set_password_hash(&id, &hash).await.unwrap();
    id
}

async fn google_user(h: &Harness) -> Option<User> {
    linked(h, "google", "google-2002").await
}

#[tokio::test]
async fn a_server_error_page_shows_a_logged_reference_and_hides_the_cause() {
    let idp = Idp::start().await;
    let h = harness_opts(&idp, true, true).await;
    sqlx::query("DROP TABLE auth.sessions")
        .execute(&h.pool)
        .await
        .unwrap();
    let (logs, _guard) = super::logs::capture();

    let reply = sign_in(&h.app, &idp, RETURN_TO, claims(EMAIL, true)).await;

    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let reference = reply
        .headers
        .get(assay_auth::error::FAULT_REFERENCE_HEADER)
        .expect("reference header")
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        reply.body.contains(&format!("Reference: {reference}")),
        "{}",
        reply.body
    );
    for internal in ["sessions", "no such table", "insert"] {
        assert!(
            !reply.body.contains(internal),
            "leaks {internal}: {}",
            reply.body
        );
    }
    let logged = logs.text();
    assert!(
        logged.contains("ERROR") && logged.contains(&reference) && logged.contains("no such table"),
        "{logged}"
    );
}

/// Invite-only links an upstream to an invited account by email, so the
/// upstream must be trusted to vouch for emails, as in open sign-up.
#[tokio::test]
async fn invite_only_links_by_email_only_from_a_trusted_upstream() {
    let idp = Idp::start().await;
    let h = harness_opts(&idp, false, false).await;
    account(&h, true).await;
    let reply = sign_in(&h.app, &idp, RETURN_TO, claims(EMAIL, true)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    assert!(
        reply
            .body
            .contains("Sign in the way you created that account"),
        "{}",
        reply.body
    );
    assert!(reply.cookie("assay_session").is_none());
    assert!(google_user(&h).await.is_none());

    let idp = Idp::start().await;
    let h = harness_opts(&idp, true, false).await;
    let id = account(&h, true).await;
    assert_signed_in(&sign_in(&h.app, &idp, RETURN_TO, claims(EMAIL, true)).await);
    assert_eq!(google_user(&h).await.map(|u| u.id), Some(id));
}

/// A new account holds the upstream's email only when that upstream is
/// trusted and verified it, and never an empty one.
#[tokio::test]
async fn a_new_account_holds_only_a_vouched_for_email() {
    for (trust, email, verified, held) in [
        (false, EMAIL, true, None),
        (true, "", true, None),
        (true, EMAIL, false, None),
        (true, EMAIL, true, Some(EMAIL)),
    ] {
        let idp = Idp::start().await;
        let h = harness_opts(&idp, trust, true).await;
        assert_signed_in(&sign_in(&h.app, &idp, RETURN_TO, claims(email, verified)).await);
        let user = google_user(&h).await.expect("account created");
        assert_eq!(
            user.email.as_deref(),
            held,
            "trust={trust} email={email:?} verified={verified}"
        );
        assert_eq!(user.email_verified, held.is_some());
    }
}

/// A login reads the epoch, checks the password, and is overtaken by a
/// claim before it inserts its session: no session may survive.
#[tokio::test]
async fn a_login_overtaken_by_a_claim_mints_no_session() {
    let idp = Idp::start().await;
    let h = harness_opts(&idp, true, true).await;
    let id = account(&h, false).await;
    let epoch = auth_epoch(&h, &id).await;

    let outcome = h
        .ctx
        .users
        .claim_unverified_account(&id, 2.0)
        .await
        .unwrap();
    assert!(matches!(outcome, ClaimOutcome::Claimed(_)), "{outcome:?}");

    let mgr = SessionManager::with_default_duration(h.ctx.sessions.clone());
    assert!(mgr.create_at_epoch(&id, epoch).await.unwrap().is_none());
    assert!(h.ctx.sessions.list_for_user(&id).await.unwrap().is_empty());
    let current = auth_epoch(&h, &id).await;
    assert_eq!(current, epoch + 1);
    assert!(mgr.create_at_epoch(&id, current).await.unwrap().is_some());
    assert!(
        mgr.create_at_epoch("usr_missing", 0)
            .await
            .unwrap()
            .is_none()
    );
}

const OWNER_AT: &str = "198.51.100.1:40000";
const STRANGER_AT: &str = "203.0.113.7:40000";

async fn login(h: &Harness, from: Option<&str>, password: &str) -> axum::response::Response {
    let mut req = Request::post("/api/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"email": EMAIL, "password": password}).to_string(),
        ))
        .unwrap();
    if let Some(addr) = from {
        let addr: std::net::SocketAddr = addr.parse().unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
    }
    h.app.clone().oneshot(req).await.unwrap()
}

/// A stranger guessing at an email holds up only their own address; the
/// owner signing in from elsewhere is never refused.
#[tokio::test]
async fn a_strangers_failed_logins_do_not_lock_out_the_owner() {
    let idp = Idp::start().await;
    let h = harness_opts(&idp, true, true).await;
    account(&h, true).await;
    for _ in 0..10 {
        let r = login(&h, Some(STRANGER_AT), "wrong-guess-0000").await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
    let held = login(&h, Some(STRANGER_AT), PASSWORD).await;
    assert_eq!(held.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = held.headers()[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=900).contains(&wait), "{wait}");
    assert_eq!(
        login(&h, Some(OWNER_AT), PASSWORD).await.status(),
        StatusCode::OK
    );
}

/// Behind a proxy with no client-IP header every caller shares the proxy's
/// address, so address-keyed limits would lock everyone out together.
#[tokio::test]
async fn failures_from_a_private_or_unknown_address_never_refuse_a_login() {
    let idp = Idp::start().await;
    let h = harness_opts(&idp, true, true).await;
    account(&h, true).await;
    for from in [None, Some("10.0.0.5:40000"), Some("127.0.0.1:40000")] {
        for _ in 0..10 {
            let r = login(&h, from, "wrong-guess-0000").await;
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        }
        assert_eq!(
            login(&h, from, PASSWORD).await.status(),
            StatusCode::OK,
            "{from:?}"
        );
    }
}

/// A password or passkey written for a session from before a takeover does
/// not land on the taken-over account.
#[tokio::test]
async fn credential_writes_are_refused_once_the_epoch_moves() {
    let idp = Idp::start().await;
    let h = harness_opts(&idp, true, true).await;
    let id = account(&h, false).await;
    let epoch = auth_epoch(&h, &id).await;
    let users = &h.ctx.users;
    let cred = assay_auth::store::PasskeyCred {
        credential_id: vec![7; 16],
        public_key: vec![1; 32],
        sign_count: 0,
        transports: vec![],
        created_at: 1.0,
        passkey_json: None,
    };
    users.claim_unverified_account(&id, 2.0).await.unwrap();

    assert!(
        !users
            .set_password_hash_at_epoch(&id, "squatter-hash", epoch)
            .await
            .unwrap()
    );
    assert!(!users.add_passkey_at_epoch(&id, &cred, epoch).await.unwrap());
    assert_eq!(users.get_password_hash(&id).await.unwrap(), None);
    assert!(users.list_passkeys(&id).await.unwrap().is_empty());

    let current = auth_epoch(&h, &id).await;
    assert!(
        users
            .set_password_hash_at_epoch(&id, "owner-hash", current)
            .await
            .unwrap()
    );
    assert!(
        users
            .add_passkey_at_epoch(&id, &cred, current)
            .await
            .unwrap()
    );
    assert_eq!(users.list_passkeys(&id).await.unwrap().len(), 1);
}
