//! DID lookup, key history, harness edit and presence.

use super::harness::*;
use super::lab::{Auth, OWNER, STRANGER, did_parts};
use axum::http::StatusCode;
use serde_json::json;

#[tokio::test]
async fn an_owner_finds_its_agent_by_did_and_nobody_elses() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let theirs = l.agent(STRANGER, "eve", 2).await;
    let r = l
        .call(
            "GET",
            &format!("/api/agent-lookup?did={}", mine.did),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["did"], mine.did.as_str());
    assert!(r.body.get("last_seen_at").is_some());
    let r = l
        .call(
            "GET",
            &format!("/api/agent-lookup?did={}", theirs.did),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn key_history_keeps_revoked_keys_and_harness_is_editable() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let new_key = ed25519_dalek::SigningKey::from_bytes(&[42u8; 32]);
    let rotated = l.rotate(&a.did, "key-1", &a.key, &new_key).await;
    assert_eq!(rotated.status, StatusCode::OK, "{:?}", rotated.body);
    let keys = l
        .call(
            "GET",
            &format!("/api/agent-instances/{}/keys", a.id),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(keys.status, StatusCode::OK, "{:?}", keys.body);
    let statuses: Vec<&str> = keys.body["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["status"].as_str().unwrap())
        .collect();
    assert!(
        statuses.contains(&"revoked") && statuses.contains(&"active"),
        "{statuses:?}"
    );
    let other = l
        .call(
            "GET",
            &format!("/api/agent-instances/{}/keys", a.id),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);

    let r = l
        .call(
            "PATCH",
            &format!("/api/agent-instances/{}", a.id),
            Auth::Session(OWNER),
            Some(json!({ "harness": "codex" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["harness"], "codex");
}

#[tokio::test]
async fn presence_is_for_the_owner_and_approved_subscribers_only() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    l.token(&a.did, &a.key).await;
    let path = format!("/api/agents/{}/presence", a.did);
    let own = l.call("GET", &path, Auth::Session(OWNER), None).await;
    assert_eq!(own.status, StatusCode::OK, "{:?}", own.body);
    assert_eq!(own.body["online"], true);

    let stranger = l.call("GET", &path, Auth::Session(STRANGER), None).await;
    assert_eq!(stranger.status, StatusCode::NOT_FOUND);
    let kind = l
        .call(
            "PATCH",
            &format!("/api/agent-instances/{}", a.id),
            Auth::Session(OWNER),
            Some(json!({ "kind": "service" })),
        )
        .await;
    assert_eq!(kind.status, StatusCode::OK);
    let (tenant, slug) = did_parts(&a.did);
    let install = l
        .call(
            "POST",
            &format!("/api/services/{tenant}/{slug}/install"),
            Auth::Session(STRANGER),
            Some(json!({})),
        )
        .await;
    let sub = install.body["id"].as_str().unwrap().to_string();
    l.call(
        "POST",
        &format!("/api/service-subscriptions/{sub}/approval"),
        Auth::Session(OWNER),
        Some(json!({ "approved": true })),
    )
    .await;
    let approved = l.call("GET", &path, Auth::Session(STRANGER), None).await;
    assert_eq!(approved.status, StatusCode::OK);
    assert!(approved.body["last_seen_at"].as_f64().is_some());
}
