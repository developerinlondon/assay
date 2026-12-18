//! RFC 8707 service audiences: `aud` is the service DID, minting needs a
//! `consumer` grant (and across tenants an approved subscription), and the
//! token never outlives the grant.

use super::harness::*;
use super::lab::{Auth, OWNER, STRANGER, did_parts, now};
use axum::http::StatusCode;
use serde_json::json;

#[tokio::test]
async fn a_service_token_needs_consumer_and_a_v2_statement_and_stays_off_the_engine() {
    let l = console_lab().await;
    let svc = service(&l).await;
    let a = l.agent(OWNER, "ada", 1).await;

    let refused = mint(&l, &a, Some(&svc.did), "v2").await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.body["error"], "invalid_target");
    let not_a_service = mint(&l, &a, Some(&a.did), "v2").await;
    assert_eq!(not_a_service.body, refused.body, "one uniform refusal");

    assert_eq!(
        consume(&l, OWNER, &svc, &a, Some(1)).await,
        StatusCode::CREATED
    );
    let v1 = mint(&l, &a, Some(&svc.did), "v1").await;
    assert_eq!(
        v1.status,
        StatusCode::BAD_REQUEST,
        "resource needs the v2 statement"
    );
    let ok = mint(&l, &a, Some(&svc.did), "v2").await;
    assert_eq!(ok.status, StatusCode::OK, "{:?}", ok.body);
    let token = ok.body["access_token"].as_str().unwrap();
    assert_eq!(claims(token)["aud"], svc.did.as_str());

    let engine = l
        .call("GET", "/api/agent-self", Auth::Bearer(token), None)
        .await;
    assert_eq!(
        engine.status,
        StatusCode::UNAUTHORIZED,
        "service tokens do not open the engine"
    );
    let plain = mint(&l, &a, None, "v1").await;
    assert_ne!(
        claims(plain.body["access_token"].as_str().unwrap())["aud"],
        svc.did.as_str()
    );
}

#[tokio::test]
async fn the_token_never_outlives_the_consumer_grant() {
    let l = console_lab().await;
    let svc = service(&l).await;
    let a = l.agent(OWNER, "ada", 1).await;
    consume(&l, OWNER, &svc, &a, None).await;
    let z = l.ctx.zanzibar.as_ref().unwrap();
    let t = assay_auth::zanzibar::Tuple::direct(
        assay_auth::zanzibar::ObjectRef::new("agentid_service", &svc.did),
        "consumer",
        assay_auth::zanzibar::SubjectRef::direct("agentid_agent", &a.did),
    );
    z.set_grant(&t, Some(now() as f64 + 60.0)).await.unwrap();
    let r = mint(&l, &a, Some(&svc.did), "v2").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert!(r.body["expires_in"].as_i64().unwrap() <= 60);
    let exp = claims(r.body["access_token"].as_str().unwrap())["exp"]
        .as_i64()
        .unwrap();
    assert!(exp <= now() + 61);
}

#[tokio::test]
async fn across_tenants_the_subscription_must_be_approved() {
    let l = console_lab().await;
    let svc = service(&l).await;
    let eve = l.agent(STRANGER, "eve", 2).await;
    let (tenant, slug) = did_parts(&svc.did);
    let install = l
        .call(
            "POST",
            &format!("/api/services/{tenant}/{slug}/install"),
            Auth::Session(STRANGER),
            Some(json!({})),
        )
        .await;
    let sub = install.body["id"].as_str().unwrap().to_string();
    assert_eq!(
        consume(&l, STRANGER, &svc, &eve, None).await,
        StatusCode::CREATED
    );
    let r = mint(&l, &eve, Some(&svc.did), "v2").await;
    assert_eq!(r.body["error"], "invalid_target", "unapproved subscription");
    l.call(
        "POST",
        &format!("/api/service-subscriptions/{sub}/approval"),
        Auth::Session(OWNER),
        Some(json!({ "approved": true })),
    )
    .await;
    let r = mint(&l, &eve, Some(&svc.did), "v2").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
}
