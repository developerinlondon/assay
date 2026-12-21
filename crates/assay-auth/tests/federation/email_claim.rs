//! An upstream sign-in whose email a local account already holds.

use assay_auth::store::{PasskeyCred, Session, User};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt;

use super::callback::{
    Harness, Idp, RETURN_TO, Reply, assert_signed_in, harness, harness_with, sign_in, sign_in_split,
};

const EMAIL: &str = "owner@example.com";
const PASSWORD: &str = "squatter-chose-this";

fn google(email_verified: bool) -> serde_json::Value {
    google_as(EMAIL, email_verified)
}

fn google_as(email: &str, email_verified: bool) -> serde_json::Value {
    serde_json::json!({"sub": "google-1001", "email": email,
                       "email_verified": email_verified, "name": "Owner"})
}

/// An account holding EMAIL with a password, a session, a passkey, a
/// recovery token and a link to another upstream: every way in that someone
/// who registered the address first could hold.
async fn seed_account(h: &Harness, email_verified: bool) -> String {
    let id = "usr_squatted".to_string();
    let users = &h.ctx.users;
    users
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
    users.set_password_hash(&id, &hash).await.unwrap();
    users
        .link_upstream(&id, "legacy-idp", "squatter-sub")
        .await
        .unwrap();
    h.ctx
        .sessions
        .create(&Session {
            id: "sess_squatter".into(),
            user_id: id.clone(),
            csrf_token: "csrf".into(),
            created_at: 1.0,
            expires_at: 4_000_000_000.0,
            ip_hash: None,
            user_agent_hash: None,
        })
        .await
        .unwrap();
    users
        .add_passkey(
            &id,
            &PasskeyCred {
                credential_id: vec![1, 2, 3],
                public_key: vec![4, 5, 6],
                sign_count: 0,
                transports: vec![],
                created_at: 1.0,
                passkey_json: None,
            },
        )
        .await
        .unwrap();
    sql(
        h,
        "INSERT INTO auth.password_recovery_tokens (token_hash, user_id, created_at, expires_at)
         VALUES ('h', ?, 1.0, 4000000000.0)",
        &id,
    )
    .await;
    id
}

pub(super) async fn sql(h: &Harness, statement: &str, id: &str) {
    sqlx::query(statement)
        .bind(id)
        .execute(&h.pool)
        .await
        .unwrap();
}

async fn password_login(h: &Harness) -> StatusCode {
    let req = Request::post("/api/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"email": EMAIL, "password": PASSWORD}).to_string(),
        ))
        .unwrap();
    h.app.clone().oneshot(req).await.unwrap().status()
}

async fn recovery_tokens(h: &Harness, id: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM auth.password_recovery_tokens WHERE user_id = ?")
        .bind(id)
        .fetch_one(&h.pool)
        .await
        .unwrap()
}

pub(super) async fn linked(h: &Harness, provider: &str, subject: &str) -> Option<User> {
    h.ctx
        .users
        .get_user_by_upstream(provider, subject)
        .await
        .unwrap()
}

async fn google_user(h: &Harness) -> Option<User> {
    linked(h, "google", "google-1001").await
}

pub(super) async fn user_count(h: &Harness) -> i64 {
    h.ctx.users.count_users(None).await.unwrap()
}

/// A refusal leaves the account exactly as it was.
async fn assert_refused(h: &Harness, reply: &Reply, says: &str) {
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    assert!(reply.body.contains(says), "{}", reply.body);
    assert!(reply.cookie("assay_session").is_none());
    assert_eq!(user_count(h).await, 1);
    assert_eq!(password_login(h).await, StatusCode::OK);
    assert!(google_user(h).await.is_none());
    assert!(linked(h, "legacy-idp", "squatter-sub").await.is_some());
}

/// Someone registers the victim's address first. When the victim signs in
/// with a verified Google identity they take the account over, and every way
/// the squatter had into it stops working, including another upstream.
#[tokio::test]
async fn a_verified_trusted_email_takes_over_a_bare_unverified_account() {
    let idp = Idp::start().await;
    let h = harness(&idp).await;
    let id = seed_account(&h, false).await;
    assert_eq!(password_login(&h).await, StatusCode::OK);

    let reply = sign_in(&h.app, &idp, RETURN_TO, google(true)).await;
    assert_signed_in(&reply);

    assert_eq!(
        user_count(&h).await,
        1,
        "no second account for the same email"
    );
    assert_eq!(
        password_login(&h).await,
        StatusCode::UNAUTHORIZED,
        "the squatter's password must stop working"
    );
    assert!(
        linked(&h, "legacy-idp", "squatter-sub").await.is_none(),
        "the squatter's upstream must no longer sign in"
    );
    let sessions = h.ctx.sessions.list_for_user(&id).await.unwrap();
    assert!(sessions.iter().all(|s| s.id != "sess_squatter"));
    assert_eq!(sessions.len(), 1, "only the new sign-in's session remains");
    assert!(h.ctx.users.list_passkeys(&id).await.unwrap().is_empty());
    assert_eq!(recovery_tokens(&h, &id).await, 0);
    let user = h.ctx.users.get_user_by_id(&id).await.unwrap().unwrap();
    assert!(user.email_verified);
    assert_eq!(google_user(&h).await.expect("linked").id, id);
    assert_claim_chained(&h, &id).await;
}

/// The takeover is a chained row in the account's own audit, naming the
/// provider and how many of each credential went. The account appears only
/// as actor and subject, which erasure pseudonymises; the detail is kept.
async fn assert_claim_chained(h: &Harness, id: &str) {
    use assay_auth::console::chain::{GENESIS, verify_rows};
    let store = h.ctx.console.as_ref().unwrap();
    let chain = store.audit_chain(id, 0, 50).await.unwrap();
    assert!(verify_rows(0, GENESIS.into(), &chain).ok);
    let row = chain
        .iter()
        .find(|r| r.action == "account.claimed")
        .expect("a chained account.claimed row");
    let user = format!("user:{id}");
    assert_eq!(row.kind, "account");
    assert_eq!(row.actor, user);
    assert_eq!(row.subject.as_deref(), Some(user.as_str()));
    assert_eq!(row.source, "system");
    assert!(
        !row.detail.to_string().contains(id),
        "actor and subject name the account; the detail must not: {}",
        row.detail
    );
    assert_eq!(row.detail["provider"], "google");
    let revoked = &row.detail["revoked"];
    for (kind, n) in [
        ("password", 1),
        ("passkeys", 1),
        ("upstream links", 1),
        ("recovery tokens", 1),
        ("refresh tokens", 0),
        ("sessions", 2),
    ] {
        assert_eq!(revoked[kind], n, "{kind}: {revoked}");
    }
}

/// The same verified address on both sides is the same person: link, and
/// leave the account's own credentials alone.
#[tokio::test]
async fn a_verified_trusted_email_links_to_a_verified_account_and_keeps_its_credentials() {
    let idp = Idp::start().await;
    let h = harness(&idp).await;
    let id = seed_account(&h, true).await;

    assert_signed_in(&sign_in(&h.app, &idp, RETURN_TO, google(true)).await);

    assert_eq!(user_count(&h).await, 1);
    assert_eq!(password_login(&h).await, StatusCode::OK);
    assert_eq!(h.ctx.users.list_passkeys(&id).await.unwrap().len(), 1);
    assert_eq!(recovery_tokens(&h, &id).await, 1);
    assert_eq!(google_user(&h).await.expect("linked").id, id);
}

#[tokio::test]
async fn an_unverified_upstream_email_is_refused_when_an_account_holds_it() {
    let idp = Idp::start().await;
    let h = harness(&idp).await;
    seed_account(&h, false).await;
    let reply = sign_in(&h.app, &idp, RETURN_TO, google(false)).await;
    assert_refused(&h, &reply, "has not verified").await;
}

/// An upstream not trusted to verify addresses could assert any email, so
/// its verified flag claims nothing.
#[tokio::test]
async fn an_untrusted_upstream_never_links_by_email() {
    let idp = Idp::start().await;
    let h = harness_with(&idp, false).await;
    seed_account(&h, false).await;
    let reply = sign_in(&h.app, &idp, RETURN_TO, google(true)).await;
    assert_refused(&h, &reply, "Sign in the way you created that account").await;
}

/// An account that owns more than its sign-in credentials is not taken over
/// automatically: the operator decides.
#[tokio::test]
async fn an_unverified_account_that_owns_a_token_is_not_taken_over() {
    let idp = Idp::start().await;
    let h = harness(&idp).await;
    let id = seed_account(&h, false).await;
    sql(
        &h,
        "INSERT INTO auth.personal_tokens
             (id, user_id, tenant_id, name, token_hash, prefix, scopes, created_at, expires_at)
         VALUES ('pat_1', ?1, ?1, 'ci', 'pat-hash', 'pat', '[]', 1.0, 4000000000.0)",
        &id,
    )
    .await;
    let reply = sign_in(&h.app, &idp, RETURN_TO, google(true)).await;
    assert_refused(&h, &reply, "Contact the operator").await;
}

/// An unverified upstream email must not be held by the account it creates,
/// or that account could squat the address.
#[tokio::test]
async fn an_unverified_upstream_creates_an_account_without_the_email() {
    let idp = Idp::start().await;
    let h = harness(&idp).await;
    assert_signed_in(&sign_in(&h.app, &idp, RETURN_TO, google(false)).await);
    let user = google_user(&h).await.expect("created and linked");
    assert_eq!(user.email, None);
    assert!(
        h.ctx
            .users
            .get_user_by_email(EMAIL)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn emails_match_regardless_of_case() {
    let idp = Idp::start().await;
    let h = harness(&idp).await;
    let id = seed_account(&h, true).await;
    assert_signed_in(
        &sign_in(
            &h.app,
            &idp,
            RETURN_TO,
            google_as("Owner@Example.COM", true),
        )
        .await,
    );
    assert_eq!(user_count(&h).await, 1);
    assert_eq!(google_user(&h).await.expect("linked").id, id);
}

/// userinfo's verified flag vouches for userinfo's address, not for a
/// different one in the id_token.
#[tokio::test]
async fn a_userinfo_verified_flag_for_another_address_verifies_nothing() {
    let idp = Idp::start().await;
    let h = harness(&idp).await;
    seed_account(&h, false).await;
    let reply = sign_in_split(
        &h.app,
        &idp,
        RETURN_TO,
        google(false),
        google_as("someone-else@example.com", true),
    )
    .await;
    assert_refused(&h, &reply, "has not verified").await;
}

/// The reported failure: an existing row with the email made upstream
/// sign-up hit the email UNIQUE constraint and answer 500.
#[tokio::test]
async fn an_existing_email_never_makes_upstream_sign_in_a_server_error() {
    for trust in [true, false] {
        for (account_verified, upstream_verified) in
            [(false, true), (true, true), (false, false), (true, false)]
        {
            let idp = Idp::start().await;
            let h = harness_with(&idp, trust).await;
            seed_account(&h, account_verified).await;
            let reply = sign_in(&h.app, &idp, RETURN_TO, google(upstream_verified)).await;
            assert!(
                !reply.status.is_server_error(),
                "trust={trust} account_verified={account_verified} \
                 upstream_verified={upstream_verified}: {} {}",
                reply.status,
                reply.body
            );
        }
    }
}

pub(super) async fn auth_epoch(h: &Harness, id: &str) -> i64 {
    h.ctx
        .users
        .auth_epoch(id)
        .await
        .unwrap()
        .expect("account exists")
}

/// A verified account that has never signed in any way: no password, no
/// passkey, no upstream link, no session. A trusted Google identity for the
/// same verified address links to it and signs in; nothing is revoked.
#[tokio::test]
async fn a_verified_account_without_credentials_is_linked_not_claimed() {
    let idp = Idp::start().await;
    let h = harness(&idp).await;
    let id = "usr_verified_bare".to_string();
    h.ctx
        .users
        .create_user(&User {
            id: id.clone(),
            email: Some(EMAIL.into()),
            email_verified: true,
            display_name: Some("Owner".into()),
            created_at: 1.0,
            did_slug: None,
        })
        .await
        .unwrap();
    let (logs, _guard) = super::logs::capture();

    let reply = sign_in(&h.app, &idp, RETURN_TO, google(true)).await;
    assert_signed_in(&reply);

    assert_eq!(user_count(&h).await, 1);
    assert_eq!(google_user(&h).await.map(|u| u.id), Some(id.clone()));
    assert_eq!(
        auth_epoch(&h, &id).await,
        0,
        "a link must not run the claim"
    );
    let audit = logs.text();
    assert!(audit.contains("upstream_email_match"), "{audit}");
    assert!(audit.contains("linked"), "{audit}");
    assert!(!audit.contains("claimed"), "{audit}");
    let sessions = h.ctx.sessions.list_for_user(&id).await.unwrap();
    assert_eq!(sessions.len(), 1, "the new sign-in's session");
}

/// Grants made to the account's DID, or to an agent DID under it, belong to
/// the account as much as grants to its id: the claim refuses.
#[tokio::test]
async fn an_unverified_account_holding_a_grant_on_its_did_is_not_taken_over() {
    let agent = "'did:web:identity.example.test:' || ? || ':k7x2q9m4t8zz'";
    let tenant = "'did:web:identity.example.test:' || ?";
    for (object, subject) in [
        ("'d1'", agent),
        ("'d1'", tenant),
        (agent, "'usr_someone'"),
        (tenant, "'usr_someone'"),
    ] {
        let idp = Idp::start().await;
        let h = harness(&idp).await;
        let id = seed_account(&h, false).await;
        grant(&h, object, subject, &id).await;
        let reply = sign_in(&h.app, &idp, RETURN_TO, google(true)).await;
        assert_eq!(
            reply.status,
            StatusCode::FORBIDDEN,
            "{object} {subject}: {}",
            reply.body
        );
        assert_eq!(
            auth_epoch(&h, &id).await,
            0,
            "a refusal rolls the epoch back"
        );
    }
}

/// `_` in an account id is a literal there, not a LIKE wildcard: a grant to
/// another tenant's agent does not hold up the claim.
#[tokio::test]
async fn a_grant_on_a_lookalike_did_does_not_block_the_claim() {
    let idp = Idp::start().await;
    let h = harness(&idp).await;
    let id = seed_account(&h, false).await;
    let lookalike = id.replace('_', "X");
    grant(
        &h,
        "'d1'",
        "'did:web:identity.example.test:' || ? || ':k7x2q9m4t8zz'",
        &lookalike,
    )
    .await;
    assert_signed_in(&sign_in(&h.app, &idp, RETURN_TO, google(true)).await);
    assert_eq!(auth_epoch(&h, &id).await, 1);
}

async fn grant(h: &Harness, object: &str, subject: &str, id: &str) {
    let statement = format!(
        "INSERT INTO auth.zanzibar_tuples
             (object_type, object_id, relation, subject_type, subject_id, subject_rel, created_at)
         VALUES ('doc', {object}, 'viewer', 'agent', {subject}, '', 1.0)"
    );
    let mut query = sqlx::query(&statement);
    for _ in 0..statement.matches('?').count() {
        query = query.bind(id);
    }
    query.execute(&h.pool).await.unwrap();
}

/// The taken-over account's DID is derived from the claimed email, not kept
/// from the account the squatter made.
#[tokio::test]
async fn a_claim_resets_the_did_slug() {
    let idp = Idp::start().await;
    let h = harness(&idp).await;
    let id = seed_account(&h, false).await;
    sql(
        &h,
        "UPDATE auth.users SET did_slug = 'squatter-pick' WHERE id = ?",
        &id,
    )
    .await;

    assert_signed_in(&sign_in(&h.app, &idp, RETURN_TO, google(true)).await);

    let user = h.ctx.users.get_user_by_id(&id).await.unwrap().unwrap();
    assert_eq!(user.did_slug(), "owner");
    assert_eq!(auth_epoch(&h, &id).await, 1, "the claim moves the epoch");
}
