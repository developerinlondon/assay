//! Sign-up invite codes an Org admin mints: three per Org, mailed with the
//! inviter's name, redeemed once, refused with a reason that fits the code,
//! and a redeemed code leaves the new Org subscribed to Peg with its founder
//! as consumer.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-oidc-provider",
    feature = "auth-zanzibar",
    feature = "auth-recovery"
))]

mod common;
#[path = "console/harness.rs"]
mod harness;
#[path = "lifecycle/lab.rs"]
mod lab;

use std::sync::{Arc, Mutex};

use assay_auth::signup::{InviteMail, InviteMailer, SignupService};
use assay_auth::zanzibar::{CheckResult, Consistency, ObjectRef, SubjectRef};
use axum::http::StatusCode;
use harness::*;
use lab::{ADMIN_KEY, Auth, Lab, OWNER, STRANGER};
use serde_json::{Value, json};

#[derive(Default, Clone)]
struct Sent {
    recipient: String,
    inviter: String,
    code: String,
    url: String,
    note: Option<String>,
}

#[derive(Default)]
struct Outbox(Mutex<Vec<Sent>>);

#[async_trait::async_trait]
impl InviteMailer for Outbox {
    async fn send(&self, m: &InviteMail<'_>) -> anyhow::Result<()> {
        self.0.lock().unwrap().push(Sent {
            recipient: m.recipient.to_string(),
            inviter: m.inviter.to_string(),
            code: m.code.to_string(),
            url: m.signup_url.to_string(),
            note: m.note.map(str::to_string),
        });
        Ok(())
    }
}

struct World {
    lab: Lab,
    outbox: Arc<Outbox>,
    peg_did: String,
}

/// A deployment where `OWNER` runs the Peg service, every new Org gets it,
/// and `STRANGER` is a second Org.
async fn world() -> World {
    let outbox = Arc::new(Outbox::default());
    let mailer = outbox.clone();
    let lab = console_lab_configured(
        |s| s,
        move |ctx| {
            ctx.with_signup(
                Some(mailer as Arc<dyn InviteMailer>),
                "https://agentid.example/signup".to_string(),
                vec![SignupService {
                    tenant: OWNER.to_string(),
                    slug: "peg".to_string(),
                }],
            )
        },
    )
    .await;
    let peg = lab.agent(OWNER, "peg", 7).await;
    let made = lab
        .call(
            "PATCH",
            &format!("/api/agent-instances/{}", peg.id),
            Auth::Session(OWNER),
            Some(json!({ "kind": "service" })),
        )
        .await;
    assert_eq!(made.status, StatusCode::OK, "{:?}", made.body);
    sqlx::query("UPDATE auth.agent_instances SET slug = 'peg' WHERE id = ?")
        .bind(&peg.id)
        .execute(&lab.pool)
        .await
        .unwrap();
    World {
        peg_did: peg.did,
        lab,
        outbox,
    }
}

impl World {
    async fn mint(&self, who: &str, body: Value) -> lab::Reply {
        self.lab
            .call(
                "POST",
                "/api/signup-invites",
                Auth::Session(who),
                Some(body),
            )
            .await
    }

    async fn list(&self, who: &str) -> Value {
        let r = self
            .lab
            .call("GET", "/api/signup-invites", Auth::Session(who), None)
            .await;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
        r.body
    }

    async fn signup(&self, code: &str, name: &str, email: &str) -> lab::Reply {
        self.signup_org(code, name, email, None).await
    }

    async fn signup_org(
        &self,
        code: &str,
        name: &str,
        email: &str,
        org: Option<&str>,
    ) -> lab::Reply {
        self.lab
            .call(
                "POST",
                "/api/signup/start",
                Auth::None,
                Some(json!({
                    "invite_code": code, "display_name": name, "email": email, "org_name": org
                })),
            )
            .await
    }

    async fn minted_code(&self, who: &str) -> String {
        let r = self.mint(who, json!({})).await;
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
        r.body["code"].as_str().unwrap().to_string()
    }

    async fn status_of(&self, who: &str, id: &str) -> String {
        let body = self.list(who).await;
        let row = body["invites"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id)
            .unwrap_or_else(|| panic!("invite {id} not listed"));
        row["status"].as_str().unwrap().to_string()
    }
}

fn hash(code: &str) -> String {
    use sha2::Digest;
    data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(code.as_bytes()))
}

#[tokio::test]
async fn an_org_holds_three_codes_and_a_revoked_one_frees_a_slot() {
    let w = world().await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        let r = w.mint(OWNER, json!({})).await;
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
        ids.push(r.body["id"].as_str().unwrap().to_string());
    }
    let fourth = w.mint(OWNER, json!({})).await;
    assert_eq!(fourth.status, StatusCode::CONFLICT);
    assert_eq!(
        w.list(OWNER).await["quota"],
        json!({ "limit": 3, "used": 3 })
    );

    let other = w.mint(STRANGER, json!({})).await;
    assert_eq!(other.status, StatusCode::CREATED, "quota is per Org");

    let del = w
        .lab
        .call(
            "DELETE",
            &format!("/api/signup-invites/{}", ids[0]),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(del.status, StatusCode::NO_CONTENT);
    assert_eq!(w.mint(OWNER, json!({})).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_used_code_keeps_its_slot_and_an_expired_one_gives_it_back() {
    let w = world().await;
    let used = w.minted_code(OWNER).await;
    let lapsing = w.mint(OWNER, json!({})).await.body["id"]
        .as_str()
        .unwrap()
        .to_string();
    w.minted_code(OWNER).await;
    assert_eq!(w.mint(OWNER, json!({})).await.status, StatusCode::CONFLICT);

    assert_eq!(
        w.signup(&used, "Brother", "brother@example.com")
            .await
            .status,
        StatusCode::OK
    );
    sqlx::query("UPDATE auth.signup_invites SET expires_at = 1.0 WHERE code_hash = ?")
        .bind(hash(&used))
        .execute(&w.lab.pool)
        .await
        .unwrap();
    assert_eq!(
        w.mint(OWNER, json!({})).await.status,
        StatusCode::CONFLICT,
        "a redeemed code still counts, whatever its expiry"
    );

    sqlx::query("UPDATE auth.signup_invites SET expires_at = 1.0 WHERE code_hash = ?")
        .bind(&lapsing)
        .execute(&w.lab.pool)
        .await
        .unwrap();
    assert_eq!(
        w.mint(OWNER, json!({})).await.status,
        StatusCode::CREATED,
        "a lapsed code frees its slot"
    );
}

#[tokio::test]
async fn the_platform_admin_mints_without_a_limit() {
    let w = world().await;
    for _ in 0..5 {
        let r = w
            .lab
            .call(
                "POST",
                "/api/admin/signup-invites",
                Auth::Bearer(ADMIN_KEY),
                None,
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    assert_eq!(w.mint(OWNER, json!({})).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn codes_belong_to_the_account_and_no_account_touches_anothers() {
    let w = world().await;
    let anon = w
        .lab
        .call("POST", "/api/signup-invites", Auth::None, Some(json!({})))
        .await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED);
    let outsider = w
        .lab
        .call("GET", "/api/signup-invites", Auth::Session(STRANGER), None)
        .await;
    assert_eq!(
        outsider.status,
        StatusCode::OK,
        "every signed-in account has its own codes"
    );
    assert!(outsider.body["invites"].as_array().unwrap().is_empty());

    let code = w.minted_code(OWNER).await;
    let id = hash(&code);
    let revoke = w
        .lab
        .call(
            "DELETE",
            &format!("/api/signup-invites/{id}"),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(revoke.status, StatusCode::NOT_FOUND);
    let send = w
        .lab
        .call(
            "POST",
            "/api/signup-invites/send",
            Auth::Session(STRANGER),
            Some(json!({ "code": code, "email": "x@example.com" })),
        )
        .await;
    assert_eq!(send.status, StatusCode::NOT_FOUND);
    assert!(w.outbox.0.lock().unwrap().is_empty());
    assert_eq!(w.status_of(OWNER, &id).await, "unused");
}

#[tokio::test]
async fn mailing_a_code_names_the_inviter_and_links_to_sign_up() {
    let w = world().await;
    let code = w.minted_code(OWNER).await;
    let id = hash(&code);
    let sent = w
        .lab
        .call(
            "POST",
            "/api/signup-invites/send",
            Auth::Session(OWNER),
            Some(json!({ "code": code, "email": "brother@example.com" })),
        )
        .await;
    assert_eq!(sent.status, StatusCode::OK, "{:?}", sent.body);
    let mail = w.outbox.0.lock().unwrap().clone();
    assert_eq!(mail.len(), 1);
    assert_eq!(mail[0].recipient, "brother@example.com");
    assert_eq!(mail[0].inviter, OWNER, "the inviter's display name");
    assert_eq!(mail[0].code, code);
    assert_eq!(
        mail[0].url,
        format!("https://agentid.example/signup?code={code}")
    );
    assert_eq!(w.status_of(OWNER, &id).await, "sent");

    let again = w
        .lab
        .call(
            "POST",
            "/api/signup-invites/send",
            Auth::Session(OWNER),
            Some(json!({ "code": code, "email": "someone-else@example.com" })),
        )
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT, "one mailing per code");
    assert_eq!(w.outbox.0.lock().unwrap().len(), 1);

    let fresh = w.minted_code(OWNER).await;
    let bad = w
        .lab
        .call(
            "POST",
            "/api/signup-invites/send",
            Auth::Session(OWNER),
            Some(json!({ "code": fresh, "email": "not-an-email" })),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn minting_with_an_email_sends_it_in_one_step() {
    let w = world().await;
    let r = w
        .mint(
            OWNER,
            json!({ "email": "brother@example.com", "note": "Say hi when you are in." }),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.body["sent_to_email"], "brother@example.com");
    assert_eq!(r.body["status"], "sent");
    let mail = w.outbox.0.lock().unwrap().clone();
    assert_eq!(mail.len(), 1);
    assert_eq!(mail[0].note.as_deref(), Some("Say hi when you are in."));
    assert!(mail[0].code.starts_with("INV-"));
}

#[tokio::test]
async fn each_refusal_says_why() {
    let w = world().await;
    let said = |r: &lab::Reply| r.body["error"].as_str().unwrap_or_default().to_string();

    let unknown = w.signup("nope-nope-nope", "A", "a@example.com").await;
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);
    assert!(said(&unknown).contains("not valid"), "{}", said(&unknown));

    let used = w.minted_code(OWNER).await;
    assert_eq!(
        w.signup(&used, "A", "a@example.com").await.status,
        StatusCode::OK
    );
    let again = w.signup(&used, "B", "b@example.com").await;
    assert!(
        said(&again).contains("already been used"),
        "{}",
        said(&again)
    );

    let revoked = w.minted_code(OWNER).await;
    w.lab
        .call(
            "DELETE",
            &format!("/api/signup-invites/{}", hash(&revoked)),
            Auth::Session(OWNER),
            None,
        )
        .await;
    let r = w.signup(&revoked, "C", "c@example.com").await;
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "a revoked code never redeems"
    );
    assert!(said(&r).contains("revoked"), "{}", said(&r));

    let lapsed = w.minted_code(OWNER).await;
    sqlx::query("UPDATE auth.signup_invites SET expires_at = 1.0 WHERE code_hash = ?")
        .bind(hash(&lapsed))
        .execute(&w.lab.pool)
        .await
        .unwrap();
    let r = w.signup(&lapsed, "D", "d@example.com").await;
    assert!(said(&r).contains("expired"), "{}", said(&r));
    assert_eq!(w.status_of(OWNER, &hash(&lapsed)).await, "expired");
}

#[tokio::test]
async fn a_redeemed_code_creates_an_org_that_has_peg() {
    let w = world().await;
    let code = w.minted_code(OWNER).await;
    let id = hash(&code);
    let r = w
        .signup_org(&code, "Brother", "brother@example.com", Some("Brother Org"))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);

    let listed = w.list(OWNER).await;
    let row = listed["invites"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id.as_str())
        .unwrap();
    assert_eq!(row["status"], "used");
    assert_eq!(row["used_by_org"], "Brother Org");

    let brother = w
        .lab
        .ctx
        .users
        .get_user_by_email("brother@example.com")
        .await
        .unwrap()
        .expect("the account exists");
    let subs = w
        .lab
        .ctx
        .agent_identity
        .as_ref()
        .unwrap()
        .list_subscriptions(&brother.id)
        .await
        .unwrap();
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].service_did, w.peg_did);
    assert_eq!(subs[0].status, "active");
    assert!(
        peg_consumer(&w, &brother.id).await,
        "founder holds consumer"
    );
    assert!(
        !peg_consumer(&w, STRANGER).await,
        "nobody else gains Peg access"
    );
}

async fn peg_consumer(w: &World, user: &str) -> bool {
    let z = w.lab.ctx.zanzibar.as_ref().unwrap();
    matches!(
        z.check(
            &ObjectRef::new("agentid_service", &w.peg_did),
            "consumer",
            &SubjectRef::direct("user", user),
            Consistency::Minimum,
        )
        .await
        .unwrap(),
        CheckResult::Allowed { .. }
    )
}

#[tokio::test]
async fn provisioning_twice_leaves_one_subscription_and_one_grant() {
    let w = world().await;
    let code = w.minted_code(OWNER).await;
    w.signup(&code, "Brother Org", "brother@example.com").await;
    let brother = w
        .lab
        .ctx
        .users
        .get_user_by_email("brother@example.com")
        .await
        .unwrap()
        .unwrap();
    assay_auth::signup::provision_new_org(&w.lab.ctx, &brother.id).await;
    assay_auth::signup::provision_new_org(&w.lab.ctx, &brother.id).await;
    let subs = w
        .lab
        .ctx
        .agent_identity
        .as_ref()
        .unwrap()
        .list_subscriptions(&brother.id)
        .await
        .unwrap();
    assert_eq!(subs.len(), 1);
    assert!(peg_consumer(&w, &brother.id).await);
}

#[tokio::test]
async fn a_missing_service_does_not_block_the_sign_up() {
    let w = world().await;
    sqlx::query("UPDATE auth.agent_instances SET slug = 'gone' WHERE slug = 'peg'")
        .execute(&w.lab.pool)
        .await
        .unwrap();
    let code = w.minted_code(OWNER).await;
    let r = w.signup(&code, "Brother Org", "brother@example.com").await;
    assert_eq!(r.status, StatusCode::OK, "the account is still created");
}

#[tokio::test]
async fn mint_and_revoke_cannot_be_looped_past_the_daily_cap() {
    let w = world().await;
    let mut refused = None;
    for n in 0..12 {
        let r = w.mint(OWNER, json!({})).await;
        if r.status == StatusCode::CREATED {
            let id = r.body["id"].as_str().unwrap().to_string();
            w.lab
                .call(
                    "DELETE",
                    &format!("/api/signup-invites/{id}"),
                    Auth::Session(OWNER),
                    None,
                )
                .await;
        } else {
            refused = Some((n, r.status));
            break;
        }
    }
    assert_eq!(refused, Some((10, StatusCode::TOO_MANY_REQUESTS)));
}

#[tokio::test]
async fn sign_up_stores_the_org_name_and_defaults_it_from_the_person() {
    let w = world().await;
    let named = w.minted_code(OWNER).await;
    let r = w
        .signup_org(
            &named,
            "Ada Lovelace",
            "ada@example.com",
            Some("Analytical Co"),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let stored = |r: &lab::Reply| {
        let id = r.body["user_id"].as_str().unwrap().to_string();
        let users = w.lab.ctx.users.clone();
        async move { users.get_tenant_name(&id).await.unwrap() }
    };
    assert_eq!(stored(&r).await.as_deref(), Some("Analytical Co"));
    let plain = w.minted_code(OWNER).await;
    let r = w.signup(&plain, "Sam", "sam@example.com").await;
    assert_eq!(stored(&r).await.as_deref(), Some("Sam\u{2019}s Org"));
    let listed = w.list(OWNER).await;
    let orgs: Vec<&str> = listed["invites"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["used_by_org"].as_str())
        .collect();
    assert!(orgs.contains(&"Analytical Co"), "{orgs:?}");
    let long = w.minted_code(OWNER).await;
    let too_long = "x".repeat(101);
    let r = w
        .signup_org(&long, "Zed", "zed@example.com", Some(&too_long))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_account_without_an_org_name_names_it_after_sign_in() {
    let w = world().await;
    let before = w
        .lab
        .call("GET", "/api/me/org", Auth::Session(STRANGER), None)
        .await;
    assert_eq!(before.body["org_name"], Value::Null);
    let set = w
        .lab
        .call(
            "PUT",
            "/api/me/org",
            Auth::Session(STRANGER),
            Some(json!({ "name": "  Harbour Co  " })),
        )
        .await;
    assert_eq!(set.status, StatusCode::OK);
    let whoami = w
        .lab
        .call("GET", "/api/whoami", Auth::Session(STRANGER), None)
        .await;
    assert_eq!(whoami.body["org_name"], "Harbour Co");
    let owners = w
        .lab
        .call("GET", "/api/me/org", Auth::Session(OWNER), None)
        .await;
    assert_eq!(
        owners.body["org_name"],
        Value::Null,
        "only the caller's own Org"
    );
    for bad in ["", "   "] {
        let r = w
            .lab
            .call(
                "PUT",
                "/api/me/org",
                Auth::Session(STRANGER),
                Some(json!({ "name": bad })),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
    }
    let r = w
        .lab
        .call(
            "PUT",
            "/api/me/org",
            Auth::None,
            Some(json!({ "name": "x" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}
