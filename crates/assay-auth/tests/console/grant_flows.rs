//! Expiring grants, presets, explain, cross-tenant requests and the sweeper.

use super::harness::*;
use super::lab::{Auth, OWNER, STRANGER};
use assay_auth::zanzibar::{ObjectRef, SubjectRef, Tuple};
use axum::http::StatusCode;
use serde_json::json;

fn as_sender(did: &str) -> SubjectRef {
    SubjectRef::direct("agentid_agent", did)
}

#[tokio::test]
async fn messaging_peer_writes_both_directions_and_expires() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let b = l.agent(OWNER, "bob", 3).await;
    let r = l
        .call(
            "POST",
            "/api/grants/presets/messaging_peer",
            Auth::Session(OWNER),
            Some(json!({ "a": a.did, "b": b.did, "expires_in_days": 7 })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    assert_eq!(r.body["grants"].as_array().unwrap().len(), 2);
    assert!(may_message(&l, &a.did, as_sender(&b.did)).await);
    assert!(may_message(&l, &b.did, as_sender(&a.did)).await);
    for bad in [
        json!({ "a": a.did }),
        json!({ "a": a.did, "b": a.did }),
        json!({ "a": a.did, "b": b.did, "expires_in_days": 366 }),
    ] {
        let r = l
            .call(
                "POST",
                "/api/grants/presets/messaging_peer",
                Auth::Session(OWNER),
                Some(bad.clone()),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let r = l
        .call(
            "POST",
            "/api/grants/presets/nope",
            Auth::Session(OWNER),
            Some(json!({})),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    let z = l.ctx.zanzibar.as_ref().unwrap();
    let edge = Tuple::direct(
        ObjectRef::new("agentid_agent", &a.did),
        "message_send",
        as_sender(&b.did),
    );
    z.set_grant(&edge, Some(1.0)).await.unwrap();
    assert!(
        !may_message(&l, &a.did, as_sender(&b.did)).await,
        "expired before any sweep"
    );
    let swept = assay_auth::console::routes::grant_flows::sweep_expired(&l.ctx)
        .await
        .unwrap();
    assert_eq!(swept, 1);
    let expired = audit(&l, Auth::Session(OWNER), "?q=authz.grant.expired").await;
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0]["source"], "system");
}

#[tokio::test]
async fn explain_finds_the_expiry_behind_a_hundred_other_grants() {
    let l = console_lab().await;
    org_default(&l, "deny").await;
    let a = l.agent(OWNER, "ada", 1).await;
    let b = l.agent(OWNER, "bob", 3).await;
    let z = l.ctx.zanzibar.as_ref().unwrap();
    let object = ObjectRef::new("agentid_agent", &a.did);
    for i in 0..120 {
        let filler = Tuple::direct(
            object.clone(),
            "message_send",
            as_sender(&format!("did:a{i:03}")),
        );
        z.set_grant(&filler, Some(1.0)).await.unwrap();
    }
    let edge = Tuple::direct(object, "message_send", as_sender(&b.did));
    z.set_grant(&edge, Some(1.0)).await.unwrap();
    let q = format!(
        "/api/access/explain?object=agentid_agent:{}&relation=message_send&subject=agentid_agent:{}",
        a.did, b.did
    );
    let r = l.call("GET", &q, Auth::Session(OWNER), None).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["reason"], "expired", "{:?}", r.body);
    assert_eq!(r.body["expired"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn explain_is_owner_only_and_names_the_path_or_the_expiry() {
    let l = console_lab().await;
    org_default(&l, "deny").await;
    let a = l.agent(OWNER, "ada", 1).await;
    let b = l.agent(OWNER, "bob", 3).await;
    assert_eq!(
        grant(
            &l,
            Auth::Session(OWNER),
            &agent_subject(&a.did),
            &agent_subject(&b.did)
        )
        .await,
        StatusCode::CREATED
    );
    let q = format!(
        "/api/access/explain?object=agentid_agent:{}&relation=message_send&subject=agentid_agent:{}",
        a.did, b.did
    );
    let r = l.call("GET", &q, Auth::Session(OWNER), None).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["allowed"], true);
    assert_eq!(r.body["resolved_via"][0]["subject"], agent_subject(&b.did));

    let z = l.ctx.zanzibar.as_ref().unwrap();
    let edge = Tuple::direct(
        ObjectRef::new("agentid_agent", &a.did),
        "message_send",
        as_sender(&b.did),
    );
    z.set_grant(&edge, Some(1.0)).await.unwrap();
    let r = l.call("GET", &q, Auth::Session(OWNER), None).await;
    assert_eq!(r.body["reason"], "expired");
    assert_eq!(r.body["expired"].as_array().unwrap().len(), 1);

    let token = l.token(&a.did, &a.key).await;
    let agent = l.call("GET", &q, Auth::Bearer(&token), None).await;
    assert!(agent.status.is_client_error(), "agents cannot explain");
    let stranger = l.call("GET", &q, Auth::Session(STRANGER), None).await;
    assert!(
        stranger.status.is_client_error(),
        "other tenants cannot explain"
    );
    let r = l
        .call(
            "POST",
            "/api/members/invites",
            Auth::Session(OWNER),
            Some(json!({ "role": "admin" })),
        )
        .await;
    let code = r.body["code"].as_str().unwrap().to_string();
    l.call(
        "POST",
        "/api/members/accept",
        Auth::Session(STRANGER),
        Some(json!({ "code": code })),
    )
    .await;
    let mut req = axum::http::Request::builder()
        .uri(q.as_str())
        .header(
            axum::http::header::COOKIE,
            format!("assay_session=sess_{STRANGER}"),
        )
        .header("x-agentid-tenant", OWNER);
    let _ = &mut req;
    let resp =
        tower::ServiceExt::oneshot(l.app.clone(), req.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "an admin of the tenant is not its owner"
    );

    let owner_view = format!(
        "/api/access/explain?object=agentid_agent:{}&relation=message_send&subject=user:{OWNER}",
        a.did
    );
    let r = l.call("GET", &owner_view, Auth::Session(OWNER), None).await;
    assert_eq!(r.body["reason"], "tenant_owner", "{:?}", r.body);
}

#[tokio::test]
async fn a_foreign_agent_holds_only_message_send() {
    let l = console_lab().await;
    let svc = l.agent(OWNER, "svc", 7).await;
    l.call(
        "PATCH",
        &format!("/api/agent-instances/{}", svc.id),
        Auth::Session(OWNER),
        Some(json!({ "kind": "service" })),
    )
    .await;
    let eve = l.agent(STRANGER, "eve", 2).await;
    let r = l
        .call(
            "POST",
            "/api/grants",
            Auth::Session(OWNER),
            Some(json!({ "object": format!("agentid_service:{}", svc.did), "relation": "consumer", "subject": agent_subject(&eve.did) })),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{:?}", r.body);
    let ada = l.agent(OWNER, "ada", 1).await;
    let r = l
        .call(
            "POST",
            "/api/grants",
            Auth::Session(OWNER),
            Some(json!({ "object": format!("agentid_service:{}", svc.did), "relation": "consumer", "subject": agent_subject(&ada.did) })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "the same grant to an own agent: {:?}",
        r.body
    );
}

#[tokio::test]
async fn cross_tenant_requests_are_capped_blockable_and_need_an_active_target() {
    let l = console_lab().await;
    let mut mine = Vec::new();
    for (i, name) in ["a1", "a2", "a3", "a4"].iter().enumerate() {
        mine.push(l.agent(OWNER, name, 10 + i as u8).await);
    }
    let asker = l.agent(STRANGER, "eve", 2).await;
    let token = l.token(&asker.did, &asker.key).await;
    let ask = |object: String| {
        let token = token.clone();
        let l = &l;
        async move {
            l.call(
                "POST",
                "/api/grant-requests",
                Auth::Bearer(&token),
                Some(json!({ "object": object, "relation": "message_send", "reason": "secret plan" })),
            )
            .await
        }
    };
    for m in &mine[..3] {
        assert_eq!(ask(agent_subject(&m.did)).await.status, StatusCode::CREATED);
    }
    assert_eq!(
        ask(agent_subject(&mine[3].did)).await.status,
        StatusCode::TOO_MANY_REQUESTS,
        "3 per tenant pair"
    );
    let pending = l
        .call("GET", "/api/grants/requests", Auth::Session(OWNER), None)
        .await;
    assert_eq!(pending.body["requests"].as_array().unwrap().len(), 3);
    let held = audit(&l, Auth::Session(OWNER), "?outcome=held").await;
    assert_eq!(held.len(), 3);
    assert!(
        !held[0].to_string().contains("secret plan"),
        "reason stays out of the audit feed"
    );

    let r = l
        .call(
            "PUT",
            &format!("/api/grants/blocks/{STRANGER}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let id = pending.body["requests"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    l.call(
        "POST",
        &format!("/api/grants/requests/{id}/deny"),
        Auth::Session(OWNER),
        None,
    )
    .await;
    assert_eq!(
        ask(agent_subject(&mine[3].did)).await.status,
        StatusCode::FORBIDDEN,
        "blocked"
    );

    let r = l
        .call(
            "POST",
            "/api/grant-requests",
            Auth::Bearer(&token),
            Some(json!({ "object": format!("agentid_service:{}", mine[0].did), "relation": "consumer" })),
        )
        .await;
    assert!(
        r.status.is_client_error(),
        "only message_send crosses tenants"
    );
}

#[tokio::test]
async fn a_preset_whose_cross_tenant_request_is_refused_writes_nothing() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let eve = l.agent(STRANGER, "eve", 2).await;
    let r = l
        .call(
            "PUT",
            &format!("/api/grants/blocks/{OWNER}"),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = l
        .call(
            "POST",
            "/api/grants/presets/messaging_peer",
            Auth::Session(OWNER),
            Some(json!({ "a": a.did, "b": eve.did })),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    assert!(
        !may_message(&l, &a.did, as_sender(&eve.did)).await,
        "a refused preset leaves no half of itself behind"
    );
}
