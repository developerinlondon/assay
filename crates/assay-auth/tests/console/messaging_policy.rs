//! The Org messaging policy API: the default and locks are owner-set,
//! confined to the caller's Org, audited with old and new values, and what
//! explain and the access view report matches the decision mail enforces.

use super::harness::*;
use super::lab::{Auth, Lab, OWNER, STRANGER};
use axum::http::StatusCode;
use serde_json::{Value, json};

const POLICY: &str = "/api/permissions/messaging-policy";
const LOCKS: &str = "/api/permissions/messaging-policy/locks";

async fn policy(l: &Lab) -> Value {
    let r = l.call("GET", POLICY, Auth::Session(OWNER), None).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    r.body
}

async fn lock(l: &Lab, who: Auth<'_>, subject: &str, outbound: bool, inbound: bool) -> StatusCode {
    l.call(
        "PUT",
        LOCKS,
        who,
        Some(json!({ "subject": subject, "outbound": outbound, "inbound": inbound })),
    )
    .await
    .status
}

async fn explain(l: &Lab, recipient: &str, sender: &str) -> Value {
    let q = format!(
        "/api/access/explain?object=agentid_agent:{recipient}&relation=message_send&subject=agentid_agent:{sender}"
    );
    let r = l.call("GET", &q, Auth::Session(OWNER), None).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    r.body
}

#[tokio::test]
async fn the_default_is_allow_and_a_change_is_audited_with_old_and_new() {
    let l = console_lab().await;
    assert_eq!(
        policy(&l).await,
        json!({ "agent_messaging_default": "allow", "locks": [] })
    );
    org_default(&l, "deny").await;
    assert_eq!(policy(&l).await["agent_messaging_default"], "deny");
    let bad = l
        .call(
            "PUT",
            POLICY,
            Auth::Session(OWNER),
            Some(json!({ "agent_messaging_default": "maybe" })),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let events = audit(&l, Auth::Session(OWNER), "?kind=messaging").await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["action"], "authz.messaging.default");
    assert_eq!(
        events[0]["detail"],
        json!({ "old": "allow", "new": "deny" })
    );
    let theirs = l.call("GET", POLICY, Auth::Session(STRANGER), None).await;
    assert_eq!(
        theirs.body["agent_messaging_default"], "allow",
        "another Org's default is its own"
    );
}

#[tokio::test]
async fn locks_are_listed_audited_and_confined_to_the_callers_org() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let eve = l.agent(STRANGER, "eve", 2).await;
    assert_eq!(
        group(&l, Auth::Session(OWNER), "ops").await,
        StatusCode::CREATED
    );
    let ops = format!("agentid_group:{OWNER}/ops#member");
    assert_eq!(
        lock(
            &l,
            Auth::Session(OWNER),
            &agent_subject(&ada.did),
            true,
            false
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        lock(&l, Auth::Session(OWNER), &ops, false, true).await,
        StatusCode::OK
    );
    for foreign in [
        agent_subject(&eve.did),
        format!("agentid_group:{STRANGER}/ops#member"),
        format!("user:{OWNER}"),
    ] {
        assert_eq!(
            lock(&l, Auth::Session(OWNER), &foreign, true, true).await,
            StatusCode::BAD_REQUEST,
            "{foreign}"
        );
    }
    let mut locks = policy(&l).await["locks"].as_array().unwrap().clone();
    locks.sort_by_key(|v| v["subject"].as_str().unwrap().to_string());
    assert_eq!(
        locks,
        vec![
            json!({ "subject": agent_subject(&ada.did), "outbound": true, "inbound": false }),
            json!({ "subject": ops, "outbound": false, "inbound": true }),
        ]
    );
    assert_eq!(
        lock(
            &l,
            Auth::Session(OWNER),
            &agent_subject(&ada.did),
            false,
            false
        )
        .await,
        StatusCode::OK
    );
    let events = audit(&l, Auth::Session(OWNER), "?kind=messaging").await;
    assert_eq!(events.len(), 3, "{events:?}");
    let cleared = events
        .iter()
        .find(|e| {
            e["subject"] == agent_subject(&ada.did).as_str()
                && e["detail"]["new"]["outbound"] == false
        })
        .expect("the unlock is audited");
    assert_eq!(cleared["action"], "authz.messaging.lock");
    assert_eq!(
        cleared["detail"]["old"],
        json!({ "outbound": true, "inbound": false })
    );
    assert!(
        policy(&l).await["locks"].as_array().unwrap().len() == 1,
        "an unlocked subject leaves the list"
    );
    let theirs = l.call("GET", POLICY, Auth::Session(STRANGER), None).await;
    assert_eq!(theirs.body["locks"], json!([]));
}

#[tokio::test]
async fn a_read_token_reads_the_policy_but_cannot_change_it() {
    let l = console_lab().await;
    let read = pat(&l, OWNER, &["grants:read"]).await;
    let r = l.call("GET", POLICY, Auth::Bearer(&read), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let w = l
        .call(
            "PUT",
            POLICY,
            Auth::Bearer(&read),
            Some(json!({ "agent_messaging_default": "deny" })),
        )
        .await;
    assert!(w.status.is_client_error(), "{:?}", w.status);
    let write = pat(&l, OWNER, &["grants:write"]).await;
    let w = l
        .call(
            "PUT",
            POLICY,
            Auth::Bearer(&write),
            Some(json!({ "agent_messaging_default": "deny" })),
        )
        .await;
    assert_eq!(w.status, StatusCode::OK, "{:?}", w.body);
}

#[tokio::test]
async fn explain_and_the_access_view_name_the_path_mail_takes() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let bob = l.agent(OWNER, "bob", 3).await;
    let e = explain(&l, &ada.did, &bob.did).await;
    assert_eq!(
        (&e["allowed"], &e["reason"], &e["decision"]),
        (&json!(true), &json!("org_default"), &json!("org_default"))
    );
    org_default(&l, "deny").await;
    let e = explain(&l, &ada.did, &bob.did).await;
    assert_eq!(
        (&e["allowed"], &e["decision"]),
        (&json!(false), &json!("org_default_deny"))
    );
    grant(
        &l,
        Auth::Session(OWNER),
        &agent_subject(&ada.did),
        &agent_subject(&bob.did),
    )
    .await;
    assert_eq!(explain(&l, &ada.did, &bob.did).await["decision"], "tuple");

    assert_eq!(
        group(&l, Auth::Session(OWNER), "ops").await,
        StatusCode::CREATED
    );
    join(&l, Auth::Session(OWNER), "ops", &agent_subject(&bob.did)).await;
    let ops = format!("agentid_group:{OWNER}/ops#member");
    lock(&l, Auth::Session(OWNER), &ops, true, false).await;
    let e = explain(&l, &ada.did, &bob.did).await;
    assert_eq!(
        (&e["allowed"], &e["reason"]),
        (&json!(false), &json!("sender_locked_outbound")),
        "a group lock beats the tuple"
    );

    let view = l
        .call(
            "GET",
            &format!("/api/access?subject={}", agent_subject(&bob.did)),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(view.status, StatusCode::OK, "{:?}", view.body);
    let implicit = view.body["implicit"].as_array().unwrap();
    assert!(
        implicit
            .iter()
            .any(|i| i["via"] == json!([["org_default"]]) && i["agent_messaging_default"] == "deny"),
        "{implicit:?}"
    );
    assert_eq!(
        view.body["messaging_locks"],
        json!([{
            "object": format!("agentid_org:{OWNER}"),
            "relation": "messaging_lock_outbound",
            "via": [[format!("agentid_group:{OWNER}/ops")]],
        }])
    );
}

#[tokio::test]
async fn boot_defines_the_org_namespace_on_an_existing_deployment() {
    let l = console_lab().await;
    l.exec(
        "DELETE FROM auth.zanzibar_namespaces WHERE name = ?",
        &["agentid_org"],
    )
    .await;
    let z = l.ctx.zanzibar.as_ref().unwrap();
    let defined = assay_auth::console::routes::namespaces::ensure_namespaces(z.as_ref())
        .await
        .unwrap();
    assert_eq!(defined, vec!["agentid_org".to_string()]);
    assert!(z.get_namespace("agentid_org").await.unwrap().is_some());
}

#[tokio::test]
async fn the_matrix_reports_the_decision_send_takes_for_every_pair() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let bob = l.agent(OWNER, "bob", 3).await;
    lock(
        &l,
        Auth::Session(OWNER),
        &agent_subject(&ada.did),
        true,
        false,
    )
    .await;
    let r = l
        .call("GET", "/api/permissions/matrix", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let mut pairs = r.body["messaging"]["pairs"].as_array().unwrap().clone();
    pairs.sort_by_key(|p| p["from"].as_str().unwrap().to_string());
    let expected = |from: &str, to: &str, allowed: bool, path: &str| json!({ "from": from, "to": to, "allowed": allowed, "path": path });
    let mut want = vec![
        expected(&ada.did, &bob.did, false, "sender_locked_outbound"),
        expected(&bob.did, &ada.did, true, "org_default"),
    ];
    want.sort_by_key(|p| p["from"].as_str().unwrap().to_string());
    assert_eq!(pairs, want);
    assert_eq!(r.body["messaging"]["agent_messaging_default"], "allow");
}
