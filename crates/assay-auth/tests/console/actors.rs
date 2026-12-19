//! The actor surface: `GET /actor` describes the caller (human, agent
//! or service) and `GET /actors` lists an Org's principals by kind —
//! org, service, human, agent — each once, whoever asks.

use super::harness::*;
use super::lab::{Auth, Lab, OWNER, Reply, STRANGER};
use axum::http::StatusCode;
use serde_json::{Value, json};

async fn get(l: &Lab, who: &str, path: &str) -> Reply {
    l.call("GET", path, Auth::Session(who), None).await
}

fn kinds(body: &Value) -> Vec<String> {
    body["actors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["kind"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn self_actor_describes_the_signed_in_human() {
    let l = console_lab().await;
    let r = get(&l, OWNER, "/api/actor").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["kind"], "human");
    assert_eq!(r.body["id"], OWNER);
    assert_eq!(r.body["user_id"], OWNER);
    assert_eq!(r.body["org_id"], OWNER);
}

#[tokio::test]
async fn self_actor_describes_an_agent_by_its_token() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "scout", 3).await;
    let token = l.token(&a.did, &a.key).await;
    let r = l
        .call("GET", "/api/actor", Auth::Bearer(&token), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["kind"], "agent");
    assert_eq!(r.body["did"], a.did);
    assert_eq!(r.body["id"], a.id);
    assert_eq!(r.body["org_id"], OWNER);
}

#[tokio::test]
async fn self_actor_describes_a_service_by_its_token() {
    let l = console_lab().await;
    let svc = service(&l).await;
    let token = l.token(&svc.did, &svc.key).await;
    let r = l
        .call("GET", "/api/actor", Auth::Bearer(&token), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["kind"], "service");
    assert_eq!(r.body["did"], svc.did);
}

#[tokio::test]
async fn actors_lists_every_kind_once_with_counts() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "scout", 3).await;
    let svc = service(&l).await;
    let r = get(&l, OWNER, "/api/actors").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["org_id"], OWNER);
    let ks = kinds(&r.body);
    assert_eq!(ks.iter().filter(|k| *k == "org").count(), 1);
    assert!(ks.contains(&"human".to_string()));
    assert!(ks.contains(&"agent".to_string()));
    assert!(ks.contains(&"service".to_string()));
    let by_kind = |bucket: &str| {
        r.body["actors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["kind"] == bucket)
            .unwrap()
            .clone()
    };
    assert_eq!(by_kind("org")["id"], OWNER);
    assert_eq!(by_kind("human")["id"], OWNER);
    assert_eq!(by_kind("human")["role"], "owner");
    assert_eq!(by_kind("agent")["did"], a.did);
    assert_eq!(by_kind("service")["did"], svc.did);
    assert_eq!(r.body["counts"]["org"], 1);
    assert_eq!(r.body["counts"]["agent"], 1);
    assert_eq!(r.body["counts"]["service"], 1);
    assert!(r.body["counts"]["human"].as_i64().unwrap() >= 1);
}

#[tokio::test]
async fn actors_kind_filter_narrows_the_list_but_not_the_counts() {
    let l = console_lab().await;
    let _a = l.agent(OWNER, "scout", 3).await;
    let _svc = service(&l).await;
    let r = get(&l, OWNER, "/api/actors?kind=agent,service").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let ks = kinds(&r.body);
    assert!(ks.iter().all(|k| k == "agent" || k == "service"), "{ks:?}");
    assert_eq!(ks.len(), 2);
    assert!(r.body["counts"]["human"].as_i64().unwrap() >= 1);
    assert_eq!(r.body["counts"]["org"], 1);
}

#[tokio::test]
async fn actors_rejects_an_unknown_kind() {
    let l = console_lab().await;
    let r = get(&l, OWNER, "/api/actors?kind=robot").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{:?}", r.body);
}

#[tokio::test]
async fn actors_org_parameter_needs_membership() {
    let l = console_lab().await;
    let r = get(&l, STRANGER, &format!("/api/actors?org={OWNER}")).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    // The stranger's own Org is fine.
    let own = get(&l, STRANGER, "/api/actors").await;
    assert_eq!(own.status, StatusCode::OK, "{:?}", own.body);
    assert_eq!(own.body["org_id"], STRANGER);
}

#[tokio::test]
async fn actors_agent_caller_stays_in_its_org() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "scout", 3).await;
    // Listing actors needs agents.read; an admin agent holds it.
    let promoted = l
        .call(
            "PUT",
            &format!("/api/permissions/agents/{}/admin", a.id),
            Auth::Session(OWNER),
            Some(json!({ "admin": true })),
        )
        .await;
    assert_eq!(
        promoted.status,
        StatusCode::NO_CONTENT,
        "{:?}",
        promoted.body
    );
    let token = l.token(&a.did, &a.key).await;
    let ok = l
        .call("GET", "/api/actors", Auth::Bearer(&token), None)
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{:?}", ok.body);
    assert_eq!(ok.body["org_id"], OWNER);
    let cross = l
        .call(
            "GET",
            &format!("/api/actors?org={STRANGER}"),
            Auth::Bearer(&token),
            None,
        )
        .await;
    assert_eq!(cross.status, StatusCode::FORBIDDEN, "{:?}", cross.body);
}

#[tokio::test]
async fn me_tenants_is_gone() {
    let l = console_lab().await;
    let r = get(&l, OWNER, "/api/me/tenants").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.body);
}
