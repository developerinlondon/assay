//! Org links, services, member profiles, the `memberOf` opt-in and the
//! invite preview. A link needs both sides' terms; an Org's inbound policy
//! and blocks stop proposals; members read, admins act; nobody outside an
//! Org reaches any of it.

use super::agent_joins::{ask, code, exec, join_status};
use super::lab::{Auth, Lab, OWNER, Reply, STRANGER, TestState, public};
use super::orgs::{create, join_org};
use super::{THIRD, as_in, join_as, with_third_on};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use ed25519_dalek::SigningKey;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn propose(l: &Lab, user: &str, org: &str, peer: &str, who: &str) -> Reply {
    let body = json!({ "who": who, "reachable": ["Ops"], "ask": "Book meetings" });
    as_in(
        l,
        user,
        org,
        "PUT",
        &format!("/api/org-links/{peer}"),
        Some(body),
    )
    .await
}

async fn unlink(l: &Lab, user: &str, org: &str, peer: &str) -> Reply {
    let path = format!("/api/org-links/{peer}");
    as_in(l, user, org, "DELETE", &path, None).await
}

async fn links(l: &Lab, user: &str, org: &str) -> Value {
    let r = as_in(l, user, org, "GET", "/api/org-links", None).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    r.body
}

fn link_with<'a>(body: &'a Value, peer: &str) -> Option<&'a Value> {
    body["links"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["peer"]["id"] == peer)
}

async fn set_policy(l: &Lab, user: &str, org: &str, policy: &str) {
    let r = as_in(
        l,
        user,
        org,
        "PUT",
        "/api/org-links/policy",
        Some(json!({ "policy": policy })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
}

async fn a_link_needs_both_sides(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    let beta = create(&l, STRANGER, "Beta").await;

    let r = propose(&l, OWNER, &acme, &beta, "agents").await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    assert_eq!(r.body["status"], "waiting_for_them");
    let theirs = links(&l, STRANGER, &beta).await;
    let pending = link_with(&theirs, &acme).expect("beta sees the proposal");
    assert_eq!(pending["status"], "needs_your_answer");
    assert_eq!(pending["peer"]["name"], "Acme");
    assert_eq!(pending["you_may_message_them"]["who"], "agents");
    assert_eq!(pending["they_may_message_you"], Value::Null);

    let acme_did = format!("did:web:identity.example.test:{acme}");
    let r = propose(&l, STRANGER, &beta, &acme_did, "humans").await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    assert_eq!(r.body["status"], "active");
    let mine = links(&l, OWNER, &acme).await;
    let active = link_with(&mine, &beta).unwrap();
    assert_eq!(active["status"], "active");
    assert_eq!(active["they_may_message_you"]["who"], "agents");
    assert_eq!(active["you_may_message_them"]["who"], "humans");
    let r = propose(&l, OWNER, &acme, &beta, "both").await;
    assert_eq!(r.status, StatusCode::OK, "editing terms: {:?}", r.body);

    join_org(&l, OWNER, &acme, THIRD, "member").await;
    assert!(link_with(&links(&l, THIRD, &acme).await, &beta).is_some());
    let r = propose(&l, THIRD, &acme, &beta, "agents").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "a member edits terms");
    assert_eq!(
        unlink(&l, THIRD, &acme, &beta).await.status,
        StatusCode::FORBIDDEN,
        "a member revokes"
    );

    let r = unlink(&l, OWNER, &acme, &beta).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(link_with(&links(&l, STRANGER, &beta).await, &acme).is_none());
    let r = unlink(&l, OWNER, &acme, &beta).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    for (peer, who, status) in [
        (acme.as_str(), "robots", StatusCode::BAD_REQUEST),
        ("org_nosuchorg", "agents", StatusCode::NOT_FOUND),
    ] {
        assert_eq!(propose(&l, OWNER, &acme, peer, who).await.status, status);
    }
    let r = propose(&l, OWNER, &acme, &acme, "agents").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "an Org links to itself");
    l.finish().await;
}

async fn only_an_org_is_a_link_peer(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    let r = propose(&l, OWNER, &acme, STRANGER, "agents").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.body);
    assert!(
        !r.body.to_string().contains("usr_other02@"),
        "no name or email leaks: {:?}",
        r.body
    );
    l.finish().await;
}

#[tokio::test]
async fn only_an_org_is_a_link_peer_sqlite() {
    only_an_org_is_a_link_peer(false).await;
}

#[tokio::test]
async fn only_an_org_is_a_link_peer_pg() {
    only_an_org_is_a_link_peer(true).await;
}

#[tokio::test]
async fn a_link_needs_both_sides_sqlite() {
    a_link_needs_both_sides(false).await;
}

#[tokio::test]
async fn a_link_needs_both_sides_pg() {
    a_link_needs_both_sides(true).await;
}

async fn policy_and_blocks_stop_proposals(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let beta = create(&l, STRANGER, "Beta").await;
    let gamma = create(&l, THIRD, "Gamma").await;
    assert_eq!(links(&l, STRANGER, &beta).await["policy"], "ask");

    for policy in ["off", "linked_only"] {
        set_policy(&l, STRANGER, &beta, policy).await;
        let r = propose(&l, THIRD, &gamma, &beta, "agents").await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{policy}: {:?}", r.body);
    }
    set_policy(&l, STRANGER, &beta, "ask").await;
    let r = propose(&l, THIRD, &gamma, &beta, "agents").await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);

    let r = as_in(
        &l,
        STRANGER,
        &beta,
        "PUT",
        &format!("/api/org-links/{gamma}/block"),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    let after = links(&l, STRANGER, &beta).await;
    assert!(
        link_with(&after, &gamma).is_none(),
        "blocking drops the link"
    );
    assert_eq!(after["blocked"][0]["peer"]["id"], gamma.as_str());
    let r = propose(&l, THIRD, &gamma, &beta, "agents").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "a blocked Org proposes");
    let r = propose(&l, STRANGER, &beta, &gamma, "agents").await;
    assert_eq!(
        r.status,
        StatusCode::CONFLICT,
        "proposing to an Org you block"
    );

    let r = as_in(
        &l,
        STRANGER,
        &beta,
        "DELETE",
        &format!("/api/org-links/{gamma}/block"),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = propose(&l, THIRD, &gamma, &beta, "agents").await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    l.finish().await;
}

#[tokio::test]
async fn policy_and_blocks_stop_proposals_sqlite() {
    policy_and_blocks_stop_proposals(false).await;
}

#[tokio::test]
async fn policy_and_blocks_stop_proposals_pg() {
    policy_and_blocks_stop_proposals(true).await;
}

pub(super) async fn add_service(l: &Lab, user: &str, org: &str, slug: &str, seed: u8) -> Reply {
    let key = SigningKey::from_bytes(&[seed; 32]);
    let body = json!({ "name": "Board", "slug": slug, "public_key": public(&key) });
    as_in(l, user, org, "POST", "/api/org-services", Some(body)).await
}

fn has_did(list: &Value, did: &str) -> bool {
    list.as_array().unwrap().iter().any(|s| s["did"] == did)
}

async fn services_are_published_and_listed(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    let r = add_service(&l, OWNER, &acme, "board", 51).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let did = format!("did:web:identity.example.test:{acme}:board");
    assert_eq!(r.body["did"], did.as_str());
    let id = r.body["instance_id"].as_str().unwrap().to_string();
    assert_eq!(
        add_service(&l, OWNER, &acme, "board", 52).await.status,
        StatusCode::CONFLICT
    );
    assert_eq!(
        add_service(&l, OWNER, &acme, "9-bad", 53).await.status,
        StatusCode::BAD_REQUEST
    );

    let r = as_in(
        &l,
        STRANGER,
        STRANGER,
        "POST",
        &format!("/api/services/{acme}/board/install"),
        Some(json!({})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let r = as_in(&l, STRANGER, STRANGER, "GET", "/api/org-services", None).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["subscribed"][0]["service_did"], did.as_str());
    let r = as_in(
        &l,
        STRANGER,
        STRANGER,
        "GET",
        "/api/org-services/directory",
        None,
    )
    .await;
    let listed = r.body["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["did"] == did.as_str())
        .cloned();
    let listed = listed.expect("the directory lists the service");
    assert_eq!(
        (listed["own"].clone(), listed["subscribed"].clone()),
        (json!(false), json!(true))
    );
    let r = as_in(&l, OWNER, &acme, "GET", "/api/org-services", None).await;
    assert!(has_did(&r.body["published"], &did));
    assert_eq!(r.body["published"][0]["subscribers"], 1);

    join_org(&l, OWNER, &acme, THIRD, "admin").await;
    let r = as_in(
        &l,
        THIRD,
        &acme,
        "DELETE",
        &format!("/api/org-services/{id}"),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "an admin unpublishes");
    let r = as_in(
        &l,
        OWNER,
        &acme,
        "DELETE",
        &format!("/api/org-services/{id}"),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    let r = as_in(&l, OWNER, &acme, "GET", "/api/org-services/directory", None).await;
    assert!(!has_did(&r.body["services"], &did));
    l.finish().await;
}

#[tokio::test]
async fn services_are_published_and_listed_sqlite() {
    services_are_published_and_listed(false).await;
}

#[tokio::test]
async fn services_are_published_and_listed_pg() {
    services_are_published_and_listed(true).await;
}

async fn a_service_cannot_take_the_founders_did(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    l.exec(
        "UPDATE auth.users SET did_slug = 'alice' WHERE id = ?",
        &[OWNER],
    )
    .await;
    join_as(&l, OWNER, THIRD, "admin").await;
    let r = add_service(&l, THIRD, OWNER, "alice", 81).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{:?}", r.body);

    let r = add_service(&l, THIRD, OWNER, "board", 81).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let human = format!("did:web:identity.example.test:{OWNER}:alice");
    l.exec(
        "UPDATE auth.agent_instances SET slug = 'alice', did = ? WHERE did = ?",
        &[&human, r.body["did"].as_str().unwrap()],
    )
    .await;
    let doc = did_document(&l, &human).await;
    assert_eq!(
        doc["service"][0]["serviceEndpoint"],
        format!("https://identity.example.test/{OWNER}/alice"),
        "the founder's DID resolves to the human: {doc}"
    );
    let who = assay_auth::principal::resolve_did(&l.ctx, &human)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(who.kind, assay_auth::principal::PrincipalKind::Human);
    l.finish().await;
}

#[tokio::test]
async fn a_service_cannot_take_the_founders_did_sqlite() {
    a_service_cannot_take_the_founders_did(false).await;
}

#[tokio::test]
async fn a_service_cannot_take_the_founders_did_pg() {
    a_service_cannot_take_the_founders_did(true).await;
}

async fn resolve(l: &Lab, did: &str) -> (StatusCode, Vec<u8>) {
    let path = did
        .trim_start_matches("did:web:identity.example.test:")
        .replace(':', "/");
    let publisher = Router::new()
        .nest(
            "/pub",
            assay_auth::agent_identity::publisher_router::<TestState>(),
        )
        .with_state(TestState {
            auth: l.ctx.clone(),
        });
    let req = Request::get(format!("/pub/{path}/did.json"))
        .body(Body::empty())
        .unwrap();
    let resp = publisher.oneshot(req).await.unwrap();
    let status = resp.status();
    (
        status,
        to_bytes(resp.into_body(), 1 << 20).await.unwrap().to_vec(),
    )
}

pub(super) async fn did_document(l: &Lab, did: &str) -> Value {
    let (status, body) = resolve(l, did).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice(&body).unwrap()
}

async fn profiles_and_member_of(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    join_org(&l, OWNER, &acme, THIRD, "member").await;
    let r = as_in(
        &l,
        THIRD,
        &acme,
        "GET",
        &format!("/api/members/{OWNER}"),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["role"], "owner");
    assert_eq!(r.body["email"], format!("{OWNER}@example.com"));
    let did = r.body["did"].as_str().unwrap().to_string();
    assert!(
        did.starts_with(&format!("did:web:identity.example.test:{OWNER}:")),
        "{did}"
    );
    let r = as_in(
        &l,
        THIRD,
        &acme,
        "GET",
        &format!("/api/members/{STRANGER}"),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "a non-member's profile");

    let r = l
        .call("GET", "/api/me/member-of", Auth::Session(THIRD), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["publish"], false);
    assert!(
        r.body["orgs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["id"] == acme.as_str())
    );
    let r = as_in(
        &l,
        OWNER,
        &acme,
        "GET",
        &format!("/api/members/{THIRD}"),
        None,
    )
    .await;
    let third_did = r.body["did"].as_str().unwrap().to_string();
    assert!(
        did_document(&l, &third_did).await.get("memberOf").is_none(),
        "off by default"
    );

    let publish = |on: bool| {
        l.call(
            "PUT",
            "/api/me/member-of",
            Auth::Session(THIRD),
            Some(json!({ "publish": on })),
        )
    };
    assert_eq!(publish(true).await.status, StatusCode::OK);
    let doc = did_document(&l, &third_did).await;
    assert_eq!(
        doc["memberOf"],
        json!([format!("did:web:identity.example.test:{acme}")])
    );
    assert_eq!(publish(false).await.status, StatusCode::OK);
    assert!(did_document(&l, &third_did).await.get("memberOf").is_none());
    l.finish().await;
}

#[tokio::test]
async fn profiles_and_member_of_sqlite() {
    profiles_and_member_of(false).await;
}

#[tokio::test]
async fn profiles_and_member_of_pg() {
    profiles_and_member_of(true).await;
}

async fn an_invite_previews_until_used(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    let email = format!("{THIRD}@example.com");
    let body = json!({ "role": "member", "email": email });
    let r = as_in(&l, OWNER, &acme, "POST", "/api/members/invites", Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let code = r.body["code"].as_str().unwrap().to_string();
    let preview = || {
        l.call(
            "POST",
            "/api/members/invites/preview",
            Auth::None,
            Some(json!({ "code": code })),
        )
    };
    let r = preview().await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["org"]["name"], "Acme");
    assert_eq!(r.body["inviter"]["user_id"], OWNER);
    l.exec(
        "UPDATE auth.users SET display_name = NULL WHERE id = ?",
        &[OWNER],
    )
    .await;
    let r = preview().await;
    assert_eq!(
        r.body["inviter"]["name"],
        Value::Null,
        "an unnamed inviter is not named by email"
    );
    assert_eq!(
        (r.body["role"].clone(), r.body["email"].clone()),
        (json!("member"), json!(email))
    );

    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(THIRD),
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let r = preview().await;
    assert_eq!(r.status, StatusCode::GONE, "{:?}", r.body);
    assert_eq!(r.body["inviter"]["user_id"], OWNER);
    let r = l
        .call(
            "POST",
            "/api/members/invites/preview",
            Auth::None,
            Some(json!({ "code": "aid_inv_nope" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    l.finish().await;
}

#[tokio::test]
async fn an_invite_previews_until_used_sqlite() {
    an_invite_previews_until_used(false).await;
}

#[tokio::test]
async fn an_invite_previews_until_used_pg() {
    an_invite_previews_until_used(true).await;
}

async fn a_deleted_org_leaves_nothing_behind(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    let beta = create(&l, STRANGER, "Beta").await;
    propose(&l, OWNER, &acme, &beta, "agents").await;
    let acme_did = format!("did:web:identity.example.test:{acme}");
    let r = propose(&l, STRANGER, &beta, &acme_did, "humans").await;
    assert_eq!(r.body["status"], "active", "{:?}", r.body);
    let r = add_service(&l, OWNER, &acme, "board", 54).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let service = format!("{acme_did}:board");
    let (_, unused) = code(&l, &acme, 5).await;
    let (_, asked) = code(&l, &acme, 1).await;
    let pending = ask(&l, &asked, 55).await;
    assert_eq!(pending.status, StatusCode::ACCEPTED, "{:?}", pending.body);
    let join = pending.body["id"].as_str().unwrap().to_string();
    assert_eq!(resolve(&l, &acme_did).await.0, StatusCode::OK);

    let path = format!("/api/orgs/{acme}");
    let r = l
        .call("DELETE", &path, Auth::Session(OWNER), Some(json!({})))
        .await;
    let token = r.body["confirm_token"].as_str().unwrap().to_string();
    let r = as_in(
        &l,
        OWNER,
        &acme,
        "POST",
        "/api/danger/delete-tenant/confirm",
        Some(json!({ "confirm_token": token })),
    )
    .await;
    assert!(r.status.is_success(), "{:?}", r.body);
    assert!(
        link_with(&links(&l, STRANGER, &beta).await, &acme).is_none(),
        "a deleted Org drops out of its peers' links before the purge"
    );
    assert_eq!(ask(&l, &unused, 57).await.status, StatusCode::NOT_FOUND);
    assert_eq!(resolve(&l, &acme_did).await.0, StatusCode::NOT_FOUND);
    exec(&l, "UPDATE auth.tenant_state SET delete_after = 1").await;
    let purged = assay_auth::console::routes::tenant::danger::purge_due(&l.ctx)
        .await
        .unwrap();
    assert_eq!(purged, 1);

    assert!(
        link_with(&links(&l, STRANGER, &beta).await, &acme).is_none(),
        "the peer no longer sees the link"
    );
    let r = as_in(
        &l,
        STRANGER,
        &beta,
        "GET",
        "/api/org-services/directory",
        None,
    )
    .await;
    assert!(!has_did(&r.body["services"], &service), "{:?}", r.body);
    assert_eq!(ask(&l, &unused, 56).await.status, StatusCode::NOT_FOUND);
    assert_eq!(join_status(&l, &join).await["status"], "rejected");
    assert_eq!(resolve(&l, &acme_did).await.0, StatusCode::NOT_FOUND);
    l.finish().await;
}

#[tokio::test]
async fn a_deleted_org_leaves_nothing_behind_sqlite() {
    a_deleted_org_leaves_nothing_behind(false).await;
}

#[tokio::test]
async fn a_deleted_org_leaves_nothing_behind_pg() {
    a_deleted_org_leaves_nothing_behind(true).await;
}
