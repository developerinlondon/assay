//! Audit source, held outcome, search and facet counts.

use super::harness::*;
use super::lab::{Auth, OWNER};
use axum::http::StatusCode;
use serde_json::json;

#[tokio::test]
async fn audit_filters_by_source_outcome_and_search_with_matching_counts() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let other = l.agent(OWNER, "bob", 3).await;
    let token = l.token(&other.did, &other.key).await;
    assert_eq!(
        group(&l, Auth::Session(OWNER), "ops").await,
        StatusCode::CREATED
    );
    let r = super::request(&l, &token, &agent_subject(&mine.did)).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);

    let held = audit(&l, Auth::Session(OWNER), "?outcome=held").await;
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0]["action"], "authz.grant.request");
    assert_eq!(held[0]["source"], "rest");

    let rest = audit(&l, Auth::Session(OWNER), "?source=rest").await;
    assert!(!rest.is_empty());
    assert!(rest.iter().all(|e| e["source"] == "rest"), "{rest:?}");
    let console = audit(&l, Auth::Session(OWNER), "?source=console").await;
    assert!(console.iter().any(|e| e["kind"] == "group"), "{console:?}");

    let found = audit(&l, Auth::Session(OWNER), "?q=grant.req").await;
    assert_eq!(found.len(), 1);
    for literal in ["100%25", "a_b", "%5C"] {
        let none = audit(&l, Auth::Session(OWNER), &format!("?q={literal}")).await;
        assert!(none.is_empty(), "{literal} is matched literally: {none:?}");
    }

    let facets = l
        .call(
            "GET",
            "/api/audit/facets?source=rest",
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(facets.status, StatusCode::OK);
    assert_eq!(facets.body["outcome"]["held"], json!(1));
    assert_eq!(facets.body["total"], json!(rest.len()));
    assert!(facets.body["source"].get("console").is_none());
    let all = l
        .call("GET", "/api/audit/facets", Auth::Session(OWNER), None)
        .await;
    assert!(all.body["source"]["console"].as_i64().unwrap() >= 1);

    let long = "x".repeat(101);
    let r = l
        .call(
            "GET",
            &format!("/api/audit?q={long}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}
