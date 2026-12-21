//! Adding an agent by join code: the code is spent once, expires and can be
//! revoked; the request proves its key; a pending join has no agent, DID or
//! token until an admin approves it; and no one outside the Org reaches any
//! of the Org screen routes.

use super::lab::{Auth, Lab, OWNER, Reply, STRANGER, now, public, sign};
use super::orgs::{create, join_org};
use super::{THIRD, as_in, with_third_on};
use axum::http::StatusCode;
use ed25519_dalek::SigningKey;
use serde_json::{Value, json};

async fn new_code(l: &Lab, user: &str, org: &str, body: Value) -> Reply {
    as_in(l, user, org, "POST", "/api/agent-joins/codes", Some(body)).await
}

pub(super) async fn code(l: &Lab, org: &str, max_uses: i64) -> (String, String) {
    let r = new_code(l, OWNER, org, json!({ "max_uses": max_uses })).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    (
        r.body["id"].as_str().unwrap().to_string(),
        r.body["code"].as_str().unwrap().to_string(),
    )
}

fn request(code: &str, key: &SigningKey, statement_code: &str) -> Value {
    let pk = public(key);
    let statement = format!("agentid-join/v1\n{statement_code}\n{pk}\n{}", now() + 120);
    json!({
        "code": code, "display_name": "Scout", "public_key": pk, "runtime": "codex",
        "statement": statement, "signature": sign(key, &statement),
    })
}

async fn redeem(l: &Lab, body: Value) -> Reply {
    l.call("POST", "/api/agent-joins", Auth::None, Some(body))
        .await
}

pub(super) async fn ask(l: &Lab, code: &str, seed: u8) -> Reply {
    let key = SigningKey::from_bytes(&[seed; 32]);
    redeem(l, request(code, &key, code)).await
}

async fn agent_count(l: &Lab, org: &str) -> i64 {
    let r = as_in(l, OWNER, org, "GET", &format!("/api/orgs/{org}"), None).await;
    r.body["agent_count"].as_i64().unwrap()
}

pub(super) async fn join_status(l: &Lab, id: &str) -> Value {
    l.call("GET", &format!("/api/agent-joins/{id}"), Auth::None, None)
        .await
        .body
}

async fn decide(l: &Lab, user: &str, org: &str, id: &str, verb: &str) -> Reply {
    as_in(
        l,
        user,
        org,
        "POST",
        &format!("/api/agent-joins/{id}/{verb}"),
        None,
    )
    .await
}

async fn a_join_waits_for_an_admin(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    let r = new_code(&l, OWNER, &acme, json!({})).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let code = r.body["code"].as_str().unwrap().to_string();
    let url = format!("https://identity.example.test/install.md#join={code}");
    assert_eq!(r.body["url"], url.as_str());
    assert_eq!(r.body["join"], format!("install.md#join={code}"));
    assert_eq!(
        r.body["line"],
        format!("Read {url} and follow it to join Acme")
    );
    let ttl = r.body["expires_at"].as_f64().unwrap() - now() as f64;
    assert!((3500.0..=3700.0).contains(&ttl), "{ttl}");
    let r = l
        .call(
            "POST",
            "/api/agent-joins/lookup",
            Auth::None,
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.body["org"]["name"], "Acme", "{:?}", r.body);

    let key = SigningKey::from_bytes(&[61; 32]);
    let r = redeem(&l, request(&code, &key, &code)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{:?}", r.body);
    let id = r.body["id"].as_str().unwrap().to_string();
    assert_eq!(
        join_status(&l, &id).await,
        json!({ "id": id, "status": "pending", "did": null })
    );
    assert_eq!(
        agent_count(&l, &acme).await,
        0,
        "a pending join made an agent"
    );
    assert_eq!(
        ask(&l, &code, 62).await.status,
        StatusCode::NOT_FOUND,
        "a spent code works again"
    );

    join_org(&l, OWNER, &acme, THIRD, "member").await;
    assert_eq!(
        decide(&l, THIRD, &acme, &id, "approve").await.status,
        StatusCode::FORBIDDEN
    );
    let r = as_in(&l, THIRD, &acme, "GET", "/api/agent-joins", None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "a member lists joins");
    let r = as_in(&l, OWNER, &acme, "GET", "/api/agent-joins", None).await;
    assert_eq!(r.body["joins"][0]["display_name"], "Scout", "{:?}", r.body);

    let r = decide(&l, OWNER, &acme, &id, "approve").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let did = r.body["did"].as_str().unwrap().to_string();
    assert!(
        did.starts_with(&format!("did:web:identity.example.test:{acme}:")),
        "{did}"
    );
    assert_eq!(join_status(&l, &id).await["did"], did.as_str());
    assert_eq!(agent_count(&l, &acme).await, 1);
    let r = l.exchange(&did, &key).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "the approved agent signs in: {:?}",
        r.body
    );
    for verb in ["approve", "reject"] {
        assert_eq!(
            decide(&l, OWNER, &acme, &id, verb).await.status,
            StatusCode::CONFLICT
        );
    }
    assert_eq!(
        agent_count(&l, &acme).await,
        1,
        "a second approval made a second agent"
    );
    l.finish().await;
}

#[tokio::test]
async fn a_join_waits_for_an_admin_sqlite() {
    a_join_waits_for_an_admin(false).await;
}

#[tokio::test]
async fn a_join_waits_for_an_admin_pg() {
    a_join_waits_for_an_admin(true).await;
}

pub(super) async fn exec(l: &Lab, sql: &str) {
    #[cfg(feature = "backend-postgres")]
    if let Some(db) = &l.pg {
        sqlx::query(sql).execute(&db.pool).await.unwrap();
        return;
    }
    sqlx::query(sql).execute(&l.pool).await.unwrap();
}

async fn revoked_and_stale_joins_cannot_be_approved(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    let r = new_code(&l, OWNER, &acme, json!({ "max_uses": 1 })).await;
    let url = r.body["url"].as_str().unwrap();
    assert!(
        url.contains("#join=") && !url.contains('?'),
        "the code stays out of the request line: {url}"
    );

    let (id, revoked) = code(&l, &acme, 1).await;
    let r = ask(&l, &revoked, 91).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{:?}", r.body);
    let first = r.body["id"].as_str().unwrap().to_string();
    let r = as_in(
        &l,
        OWNER,
        &acme,
        "DELETE",
        &format!("/api/agent-joins/codes/{id}"),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(join_status(&l, &first).await["status"], "rejected");

    let (_, stale) = code(&l, &acme, 1).await;
    let r = ask(&l, &stale, 92).await;
    let second = r.body["id"].as_str().unwrap().to_string();
    l.exec(
        "UPDATE auth.agent_joins SET created_at = 1 WHERE id = ?",
        &[&second],
    )
    .await;
    let r = decide(&l, OWNER, &acme, &second, "approve").await;
    assert_ne!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(agent_count(&l, &acme).await, 0);
    l.finish().await;
}

#[tokio::test]
async fn revoked_and_stale_joins_cannot_be_approved_sqlite() {
    revoked_and_stale_joins_cannot_be_approved(false).await;
}

#[tokio::test]
async fn revoked_and_stale_joins_cannot_be_approved_pg() {
    revoked_and_stale_joins_cannot_be_approved(true).await;
}

async fn a_stale_join_can_still_be_rejected_and_frees_its_slot(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    let mut ids = Vec::new();
    for batch in 0..2u8 {
        let (_, c) = code(&l, &acme, 10).await;
        for i in 0..10u8 {
            let r = ask(&l, &c, 100 + batch * 10 + i).await;
            assert_eq!(r.status, StatusCode::ACCEPTED, "{:?}", r.body);
            ids.push(r.body["id"].as_str().unwrap().to_string());
        }
    }
    let (_, c) = code(&l, &acme, 1).await;
    let r = ask(&l, &c, 130).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{:?}", r.body);

    l.exec("UPDATE auth.agent_joins SET created_at = 1", &[])
        .await;
    let r = ask(&l, &c, 131).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{:?}", r.body);
    let r = decide(&l, OWNER, &acme, &ids[0], "reject").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(join_status(&l, &ids[0]).await["status"], "rejected");
    l.finish().await;
}

#[tokio::test]
async fn a_stale_join_can_still_be_rejected_and_frees_its_slot_sqlite() {
    a_stale_join_can_still_be_rejected_and_frees_its_slot(false).await;
}

#[tokio::test]
async fn a_stale_join_can_still_be_rejected_and_frees_its_slot_pg() {
    a_stale_join_can_still_be_rejected_and_frees_its_slot(true).await;
}

async fn a_join_records_no_spoofed_address(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    let (_, c) = code(&l, &acme, 1).await;
    let key = SigningKey::from_bytes(&[93; 32]);
    let req = axum::http::Request::post("/api/agent-joins")
        .header("content-type", "application/json")
        .header("x-real-ip", "203.0.113.9")
        .header("cf-connecting-ip", "203.0.113.9")
        .body(axum::body::Body::from(request(&c, &key, &c).to_string()))
        .unwrap();
    let r = tower::ServiceExt::oneshot(l.app.clone(), req)
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    let r = as_in(&l, OWNER, &acme, "GET", "/api/agent-joins", None).await;
    assert!(
        !r.body.to_string().contains("203.0.113.9"),
        "an untrusted header is not the asker's address: {:?}",
        r.body
    );
    l.finish().await;
}

#[tokio::test]
async fn a_join_records_no_spoofed_address_sqlite() {
    a_join_records_no_spoofed_address(false).await;
}

#[tokio::test]
async fn a_join_records_no_spoofed_address_pg() {
    a_join_records_no_spoofed_address(true).await;
}

async fn codes_are_bounded(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    let (_, two) = code(&l, &acme, 2).await;
    let key = SigningKey::from_bytes(&[71; 32]);
    let other = SigningKey::from_bytes(&[72; 32]);
    let mut forged = request(&two, &key, &two);
    forged["signature"] = json!(sign(&other, forged["statement"].as_str().unwrap()));
    assert_eq!(
        redeem(&l, forged).await.status,
        StatusCode::BAD_REQUEST,
        "a forged proof"
    );
    let wrong_code = request(&two, &key, "AAAA-AAAA-AAAA-AAAA");
    assert_eq!(redeem(&l, wrong_code).await.status, StatusCode::BAD_REQUEST);
    let mut wrong_key = request(&two, &key, &two);
    wrong_key["public_key"] = json!(public(&other));
    assert_eq!(redeem(&l, wrong_key).await.status, StatusCode::BAD_REQUEST);
    let lower = two.to_ascii_lowercase();
    assert_eq!(
        redeem(&l, request(&lower, &key, &lower)).await.status,
        StatusCode::ACCEPTED
    );
    let r = ask(&l, &two, 73).await;
    assert_eq!(
        r.status,
        StatusCode::ACCEPTED,
        "bad proofs spent a use: {:?}",
        r.body
    );
    assert_eq!(
        ask(&l, &two, 74).await.status,
        StatusCode::NOT_FOUND,
        "a third use"
    );

    let r = decide(&l, OWNER, &acme, r.body["id"].as_str().unwrap(), "reject").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(agent_count(&l, &acme).await, 0);

    let (id, revoked) = code(&l, &acme, 1).await;
    let r = as_in(
        &l,
        OWNER,
        &acme,
        "DELETE",
        &format!("/api/agent-joins/codes/{id}"),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(
        ask(&l, &revoked, 75).await.status,
        StatusCode::NOT_FOUND,
        "a revoked code"
    );
    let (_, expired) = code(&l, &acme, 1).await;
    exec(&l, "UPDATE auth.agent_join_codes SET expires_at = 1").await;
    assert_eq!(
        ask(&l, &expired, 76).await.status,
        StatusCode::NOT_FOUND,
        "an expired code"
    );
    let r = l
        .call(
            "POST",
            "/api/agent-joins/lookup",
            Auth::None,
            Some(json!({ "code": expired })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = as_in(&l, OWNER, &acme, "GET", "/api/agent-joins/codes", None).await;
    let states: Vec<&str> = r.body["codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["state"].as_str().unwrap())
        .collect();
    assert!(
        states.contains(&"revoked") && states.contains(&"used"),
        "{states:?}"
    );
    assert!(
        r.body["codes"][0].get("code_hash").is_none(),
        "the hash leaves the server"
    );
    l.finish().await;
}

#[tokio::test]
async fn codes_are_bounded_sqlite() {
    codes_are_bounded(false).await;
}

#[tokio::test]
async fn codes_are_bounded_pg() {
    codes_are_bounded(true).await;
}

/// Every new Org route refuses a caller with no role in the Org, and the
/// caller's own Org never resolves another Org's join, code or service.
async fn outsiders_reach_nothing(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let acme = create(&l, OWNER, "Acme").await;
    let beta = create(&l, STRANGER, "Beta").await;
    let (code_id, code) = code(&l, &acme, 1).await;
    let join = ask(&l, &code, 81).await.body["id"]
        .as_str()
        .unwrap()
        .to_string();
    let key = public(&SigningKey::from_bytes(&[82; 32]));
    let svc = as_in(
        &l,
        OWNER,
        &acme,
        "POST",
        "/api/org-services",
        Some(json!({ "name": "Board", "slug": "board", "public_key": key })),
    )
    .await;
    let svc = svc.body["instance_id"].as_str().unwrap().to_string();
    let terms = json!({ "who": "agents" });
    let routes: Vec<(&str, String, Option<Value>)> = vec![
        ("GET", "/api/org-links".into(), None),
        (
            "PUT",
            "/api/org-links/policy".into(),
            Some(json!({ "policy": "off" })),
        ),
        ("PUT", format!("/api/org-links/{beta}"), Some(terms)),
        ("DELETE", format!("/api/org-links/{beta}"), None),
        ("PUT", format!("/api/org-links/{beta}/block"), None),
        ("DELETE", format!("/api/org-links/{beta}/block"), None),
        ("GET", "/api/org-services".into(), None),
        ("GET", "/api/org-services/directory".into(), None),
        (
            "POST",
            "/api/org-services".into(),
            Some(json!({ "name": "X", "slug": "xx", "public_key": key })),
        ),
        ("DELETE", format!("/api/org-services/{svc}"), None),
        ("GET", "/api/agent-joins".into(), None),
        ("GET", "/api/agent-joins/codes".into(), None),
        ("POST", "/api/agent-joins/codes".into(), Some(json!({}))),
        ("DELETE", format!("/api/agent-joins/codes/{code_id}"), None),
        ("POST", format!("/api/agent-joins/{join}/approve"), None),
        ("POST", format!("/api/agent-joins/{join}/reject"), None),
        ("GET", format!("/api/members/{OWNER}"), None),
    ];
    for (method, uri, body) in &routes {
        let r = as_in(&l, STRANGER, &acme, method, uri, body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::NOT_FOUND,
            "{method} {uri}: {:?}",
            r.body
        );
    }
    for (method, uri) in [
        ("POST", format!("/api/agent-joins/{join}/approve")),
        ("POST", format!("/api/agent-joins/{join}/reject")),
        ("DELETE", format!("/api/agent-joins/codes/{code_id}")),
        ("DELETE", format!("/api/org-services/{svc}")),
        ("GET", format!("/api/members/{OWNER}")),
    ] {
        let r = as_in(&l, STRANGER, &beta, method, &uri, None).await;
        assert_eq!(
            r.status,
            StatusCode::NOT_FOUND,
            "{method} {uri} from beta: {:?}",
            r.body
        );
    }
    let r = as_in(&l, STRANGER, &beta, "GET", "/api/agent-joins", None).await;
    assert_eq!(r.body["joins"], json!([]), "beta lists acme's joins");
    assert_eq!(join_status(&l, &join).await["status"], "pending");
    assert_eq!(agent_count(&l, &acme).await, 1, "only the service exists");
    l.finish().await;
}

#[tokio::test]
async fn outsiders_reach_nothing_sqlite() {
    outsiders_reach_nothing(false).await;
}

#[tokio::test]
async fn outsiders_reach_nothing_pg() {
    outsiders_reach_nothing(true).await;
}
