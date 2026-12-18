//! Tenant groups, grants, pending requests and the effective-access view.
//! Each test pins a rule an owner relies on, chiefly that nothing an owner
//! does reaches into another tenant.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-oidc-provider",
    feature = "auth-zanzibar"
))]

#[path = "console/audit_view.rs"]
mod audit_view;
mod common;
#[path = "console/grant_flows.rs"]
mod grant_flows;
#[path = "console/harness.rs"]
mod harness;
#[path = "lifecycle/lab.rs"]
mod lab;
#[path = "console/orgs/messaging_policy.rs"]
mod messaging_policy;

use assay_auth::zanzibar::SubjectRef;
use axum::http::StatusCode;
use harness::*;
use lab::{Auth, OWNER, STRANGER};
use serde_json::json;

#[tokio::test]
async fn another_tenant_cannot_see_or_touch_a_group() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    assert_eq!(
        group(&l, Auth::Session(OWNER), "ops").await,
        StatusCode::CREATED
    );
    assert_eq!(
        join(&l, Auth::Session(OWNER), "ops", &agent_subject(&mine.did)).await,
        StatusCode::CREATED
    );

    let list = l
        .call("GET", "/api/groups", Auth::Session(STRANGER), None)
        .await;
    assert_eq!(list.body["groups"], json!([]), "B sees none of A's groups");
    for (method, path) in [("GET", "/api/groups/ops"), ("DELETE", "/api/groups/ops")] {
        let r = l.call(method, path, Auth::Session(STRANGER), None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{method} {path}");
    }
    let theirs = l.agent(STRANGER, "eve", 2).await;
    assert_eq!(
        join(
            &l,
            Auth::Session(STRANGER),
            "ops",
            &agent_subject(&theirs.did)
        )
        .await,
        StatusCode::NOT_FOUND,
        "B cannot add members to A's group by slug"
    );
    let still = l
        .call("GET", "/api/groups/ops", Auth::Session(OWNER), None)
        .await;
    assert_eq!(still.body["members"], json!([agent_subject(&mine.did)]));
}

#[tokio::test]
async fn group_members_must_belong_to_the_tenant() {
    let l = console_lab().await;
    let theirs = l.agent(STRANGER, "eve", 2).await;
    group(&l, Auth::Session(OWNER), "ops").await;
    group(&l, Auth::Session(STRANGER), "spies").await;
    for foreign in [
        agent_subject(&theirs.did),
        format!("user:{STRANGER}"),
        format!("agentid_group:{STRANGER}/spies#member"),
        "agentid_group:ops#member".to_string(),
    ] {
        assert_eq!(
            join(&l, Auth::Session(OWNER), "ops", &foreign).await,
            StatusCode::BAD_REQUEST,
            "{foreign} must be refused"
        );
    }
    assert_eq!(
        join(&l, Auth::Session(OWNER), "ops", &format!("user:{OWNER}")).await,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn groups_nest_one_level_and_never_cycle() {
    let l = console_lab().await;
    for g in ["outer", "inner", "top"] {
        group(&l, Auth::Session(OWNER), g).await;
    }
    let inner = format!("agentid_group:{OWNER}/inner#member");
    let outer = format!("agentid_group:{OWNER}/outer#member");
    assert_eq!(
        join(&l, Auth::Session(OWNER), "outer", &inner).await,
        StatusCode::CREATED
    );
    assert_eq!(
        join(&l, Auth::Session(OWNER), "top", &outer).await,
        StatusCode::CONFLICT,
        "outer already contains a group"
    );
    let top = format!("agentid_group:{OWNER}/top#member");
    assert_eq!(
        join(&l, Auth::Session(OWNER), "inner", &top).await,
        StatusCode::CONFLICT,
        "inner is already inside a group"
    );
    assert_eq!(
        join(&l, Auth::Session(OWNER), "inner", &inner).await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        join(&l, Auth::Session(OWNER), "inner", &outer).await,
        StatusCode::CONFLICT,
        "a cycle is a second level"
    );
}

#[tokio::test]
async fn grants_never_name_another_tenants_object_or_subject() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let other = l.agent(OWNER, "bob", 3).await;
    let theirs = l.agent(STRANGER, "eve", 2).await;
    let on = |did: &str| agent_subject(did);
    assert_eq!(
        grant(&l, Auth::Session(OWNER), &on(&theirs.did), &on(&mine.did)).await,
        StatusCode::BAD_REQUEST,
        "object in another tenant"
    );
    assert_eq!(
        grant(&l, Auth::Session(OWNER), &on(&mine.did), &on(&theirs.did)).await,
        StatusCode::CREATED,
        "a foreign agent may hold message_send on one of ours"
    );
    assert_eq!(
        grant(
            &l,
            Auth::Session(OWNER),
            &on(&mine.did),
            &format!("user:{STRANGER}")
        )
        .await,
        StatusCode::BAD_REQUEST,
        "no other foreign subject"
    );
    assert_eq!(
        grant(&l, Auth::Session(OWNER), &on(&mine.did), &on(&other.did)).await,
        StatusCode::CREATED
    );
    let sender = SubjectRef::direct("agentid_agent", other.did.clone());
    assert!(may_message(&l, &mine.did, sender.clone()).await);

    let body =
        json!({ "object": on(&mine.did), "relation": "message_send", "subject": on(&other.did) });
    let r = l
        .call(
            "DELETE",
            "/api/grants",
            Auth::Session(STRANGER),
            Some(body.clone()),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "B cannot delete A's grant"
    );
    assert!(may_message(&l, &mine.did, sender.clone()).await);
    let theirs_list = l
        .call("GET", "/api/grants", Auth::Session(STRANGER), None)
        .await;
    let theirs_grants = theirs_list.body["grants"].as_array().unwrap();
    assert!(
        theirs_grants
            .iter()
            .all(|g| g["direction"] == "out" && g["subject"] == on(&theirs.did).as_str()),
        "B sees only what its own agent may do: {theirs_grants:?}"
    );

    let r = l
        .call("DELETE", "/api/grants", Auth::Session(OWNER), Some(body))
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(
        !may_message(&l, &mine.did, sender).await,
        "revocation is immediate"
    );
}

#[tokio::test]
async fn a_group_grant_follows_membership() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let other = l.agent(OWNER, "bob", 3).await;
    group(&l, Auth::Session(OWNER), "ops").await;
    let ops = format!("agentid_group:{OWNER}/ops#member");
    assert_eq!(
        grant(&l, Auth::Session(OWNER), &agent_subject(&mine.did), &ops).await,
        StatusCode::CREATED
    );
    let sender = SubjectRef::direct("agentid_agent", other.did.clone());
    assert!(!may_message(&l, &mine.did, sender.clone()).await);
    join(&l, Auth::Session(OWNER), "ops", &agent_subject(&other.did)).await;
    assert!(may_message(&l, &mine.did, sender.clone()).await);

    let access = l
        .call(
            "GET",
            &format!(
                "/api/access?object={}&relation=message_send",
                agent_subject(&mine.did)
            ),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(access.status, StatusCode::OK, "{:?}", access.body);
    let row = access.body["subjects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["subject"] == agent_subject(&other.did))
        .cloned()
        .expect("bob listed");
    assert_eq!(row["via"], json!([[format!("agentid_group:{OWNER}/ops")]]));
    assert_eq!(row["enforced"], true);

    let what = l
        .call(
            "GET",
            &format!("/api/access?subject={}", agent_subject(&other.did)),
            Auth::Session(OWNER),
            None,
        )
        .await;
    let g = &what.body["grants"][0];
    assert_eq!(g["object"], agent_subject(&mine.did));
    assert_eq!(g["via"], json!([[format!("agentid_group:{OWNER}/ops")]]));

    let r = l
        .call(
            "DELETE",
            "/api/groups/ops/members",
            Auth::Session(OWNER),
            Some(json!({ "subject": agent_subject(&other.did) })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(!may_message(&l, &mine.did, sender).await);
}

#[tokio::test]
async fn deleting_a_group_removes_every_grant_it_carried() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let other = l.agent(OWNER, "bob", 3).await;
    group(&l, Auth::Session(OWNER), "ops").await;
    join(&l, Auth::Session(OWNER), "ops", &agent_subject(&other.did)).await;
    let ops = format!("agentid_group:{OWNER}/ops#member");
    grant(&l, Auth::Session(OWNER), &agent_subject(&mine.did), &ops).await;
    let sender = SubjectRef::direct("agentid_agent", other.did.clone());
    assert!(may_message(&l, &mine.did, sender.clone()).await);
    let r = l
        .call("DELETE", "/api/groups/ops", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(!may_message(&l, &mine.did, sender).await);
    group(&l, Auth::Session(OWNER), "ops").await;
    let fresh = l
        .call("GET", "/api/groups/ops", Auth::Session(OWNER), None)
        .await;
    assert_eq!(
        fresh.body["members"],
        json!([]),
        "a recreated slug starts empty"
    );
}

#[tokio::test]
async fn the_access_view_never_shows_another_tenants_object() {
    let l = console_lab().await;
    let theirs = l.agent(STRANGER, "eve", 2).await;
    let r = l
        .call(
            "GET",
            &format!("/api/access?object={}", agent_subject(&theirs.did)),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = l
        .call(
            "GET",
            &format!("/api/access?subject={}", agent_subject(&theirs.did)),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

async fn request(l: &lab::Lab, token: &str, object: &str) -> lab::Reply {
    l.call(
        "POST",
        "/api/grant-requests",
        Auth::Bearer(token),
        Some(json!({ "object": object, "relation": "message_send", "reason": "status pings" })),
    )
    .await
}

#[tokio::test]
async fn an_agent_request_waits_for_its_own_owner() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let other = l.agent(OWNER, "bob", 3).await;
    let theirs = l.agent(STRANGER, "eve", 2).await;
    let token = l.token(&other.did, &other.key).await;

    let foreign = request(&l, &token, &agent_subject(&theirs.did)).await;
    assert_eq!(
        foreign.status,
        StatusCode::CREATED,
        "a cross-tenant request goes to the other owner"
    );

    let r = request(&l, &token, &agent_subject(&mine.did)).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    assert_eq!(r.body["status"], "pending");
    assert_eq!(r.body["subject"], agent_subject(&other.did));
    let id = r.body["id"].as_str().unwrap().to_string();
    let again = request(&l, &token, &agent_subject(&mine.did)).await;
    assert_eq!(
        again.body["id"],
        id.as_str(),
        "a repeat returns the open request"
    );

    let sender = SubjectRef::direct("agentid_agent", other.did.clone());
    assert!(
        !may_message(&l, &mine.did, sender.clone()).await,
        "pending grants nothing"
    );
    let grants = l
        .call("GET", "/api/grants", Auth::Session(OWNER), None)
        .await;
    assert_eq!(grants.body["pending_requests"], 1);
    let stranger_view = l
        .call("GET", "/api/grants/requests", Auth::Session(STRANGER), None)
        .await;
    let theirs_only = stranger_view.body["requests"].as_array().unwrap();
    assert_eq!(
        theirs_only.len(),
        1,
        "only the request aimed at B's own agent"
    );
    assert_eq!(theirs_only[0]["object"], agent_subject(&theirs.did));

    let path = format!("/api/grants/requests/{id}/approve");
    let r = l.call("POST", &path, Auth::Session(STRANGER), None).await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "B cannot approve A's request"
    );
    assert!(!may_message(&l, &mine.did, sender.clone()).await);

    let r = l.call("POST", &path, Auth::Session(OWNER), None).await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "approve states days or permanent"
    );
    let r = l
        .call(
            "POST",
            &path,
            Auth::Session(OWNER),
            Some(json!({ "days": 30 })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["status"], "approved");
    assert!(may_message(&l, &mine.did, sender).await);
    let r = l.call("POST", &path, Auth::Session(OWNER), None).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "decided once");
    let deny = l
        .call(
            "POST",
            &format!("/api/grants/requests/{id}/deny"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(deny.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_denied_request_grants_nothing() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let other = l.agent(OWNER, "bob", 3).await;
    let token = l.token(&other.did, &other.key).await;
    let id = request(&l, &token, &agent_subject(&mine.did)).await.body["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = l
        .call(
            "POST",
            &format!("/api/grants/requests/{id}/deny"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.body["status"], "denied");
    let approve = l
        .call(
            "POST",
            &format!("/api/grants/requests/{id}/approve"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(approve.status, StatusCode::CONFLICT);
    let sender = SubjectRef::direct("agentid_agent", other.did.clone());
    assert!(!may_message(&l, &mine.did, sender).await);
}

#[tokio::test]
async fn grant_changes_are_audited_for_their_tenant_only() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let other = l.agent(OWNER, "bob", 3).await;
    grant(
        &l,
        Auth::Session(OWNER),
        &agent_subject(&mine.did),
        &agent_subject(&other.did),
    )
    .await;
    let events = audit(&l, Auth::Session(OWNER), "?kind=grant").await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["action"], "authz.grant.add");
    assert_eq!(events[0]["actor"], format!("user:{OWNER}"));
    assert_eq!(events[0]["subject"], agent_subject(&other.did));
    assert!(audit(&l, Auth::Session(STRANGER), "").await.is_empty());
}

#[tokio::test]
async fn a_subscriber_grants_and_sees_only_its_own_principals_on_a_service() {
    let l = console_lab().await;
    let service = l.agent(STRANGER, "svc", 4).await;
    l.call(
        "PATCH",
        &format!("/api/agent-instances/{}", service.id),
        Auth::Session(STRANGER),
        Some(json!({ "kind": "service" })),
    )
    .await;
    let theirs = l.agent(STRANGER, "eve", 2).await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let object = format!("agentid_service:{}", service.did);
    let consumer =
        |subject: String| json!({ "object": object, "relation": "consumer", "subject": subject });
    let r = l
        .call(
            "POST",
            "/api/grants",
            Auth::Session(OWNER),
            Some(consumer(agent_subject(&mine.did))),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "no subscription, no grant"
    );

    let (tenant, slug) = lab::did_parts(&service.did);
    l.call(
        "POST",
        &format!("/api/services/{tenant}/{slug}/install"),
        Auth::Session(OWNER),
        Some(json!({})),
    )
    .await;
    let r = l
        .call(
            "POST",
            "/api/grants",
            Auth::Session(OWNER),
            Some(consumer(agent_subject(&mine.did))),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let r = l
        .call(
            "POST",
            "/api/grants",
            Auth::Session(STRANGER),
            Some(consumer(agent_subject(&theirs.did))),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "the service owner grants its own agent"
    );

    let listed = l
        .call("GET", "/api/grants", Auth::Session(OWNER), None)
        .await;
    let subjects: Vec<_> = listed.body["grants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["subject"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        subjects,
        vec![agent_subject(&mine.did)],
        "another subscriber's grants stay hidden"
    );
    let owner_view = l
        .call("GET", "/api/grants", Auth::Session(STRANGER), None)
        .await;
    assert_eq!(
        owner_view.body["grants"].as_array().unwrap().len(),
        2,
        "the service owner sees both"
    );

    let r = l
        .call(
            "DELETE",
            "/api/grants",
            Auth::Session(OWNER),
            Some(consumer(agent_subject(&theirs.did))),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "a subscriber cannot remove the owner's grant"
    );
    let access = l
        .call(
            "GET",
            &format!("/api/access?object={object}&relation=consumer"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    let seen: Vec<_> = access.body["subjects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["subject"].clone())
        .collect();
    assert_eq!(seen, vec![json!(agent_subject(&mine.did))]);
    assert!(
        access.body["expand"].is_null(),
        "no expand tree on someone else's service"
    );
}

#[tokio::test]
async fn a_foreign_group_is_refused_even_when_a_local_group_shares_its_slug() {
    let l = console_lab().await;
    group(&l, Auth::Session(OWNER), "ops").await;
    group(&l, Auth::Session(OWNER), "spies").await;
    group(&l, Auth::Session(STRANGER), "spies").await;
    let foreign = format!("agentid_group:{STRANGER}/spies#member");
    assert_eq!(
        join(&l, Auth::Session(OWNER), "ops", &foreign).await,
        StatusCode::BAD_REQUEST
    );
    let mine = l.agent(OWNER, "ada", 1).await;
    assert_eq!(
        grant(
            &l,
            Auth::Session(OWNER),
            &agent_subject(&mine.did),
            &foreign
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn revoked_agents_and_missing_groups_cannot_be_granted() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let gone = l.agent(OWNER, "old", 3).await;
    let r = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/status", gone.id),
            Auth::Session(OWNER),
            Some(json!({ "status": "revoked" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    group(&l, Auth::Session(OWNER), "ops").await;
    assert_eq!(
        grant(
            &l,
            Auth::Session(OWNER),
            &agent_subject(&mine.did),
            &agent_subject(&gone.did)
        )
        .await,
        StatusCode::BAD_REQUEST,
        "revoked subject"
    );
    assert_eq!(
        grant(
            &l,
            Auth::Session(OWNER),
            &agent_subject(&gone.did),
            &agent_subject(&mine.did)
        )
        .await,
        StatusCode::BAD_REQUEST,
        "revoked object"
    );
    assert_eq!(
        join(&l, Auth::Session(OWNER), "ops", &agent_subject(&gone.did)).await,
        StatusCode::BAD_REQUEST
    );
    let ghost = format!("agentid_group:{OWNER}/ghost#member");
    assert_eq!(
        grant(&l, Auth::Session(OWNER), &agent_subject(&mine.did), &ghost).await,
        StatusCode::BAD_REQUEST,
        "a group that does not exist"
    );
}

#[tokio::test]
async fn a_lone_group_cannot_join_itself() {
    let l = console_lab().await;
    group(&l, Auth::Session(OWNER), "lone").await;
    let me = format!("agentid_group:{OWNER}/lone#member");
    assert_eq!(
        join(&l, Auth::Session(OWNER), "lone", &me).await,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn a_revoked_subscription_allows_no_new_consumer_grant() {
    let l = console_lab().await;
    let service = l.agent(STRANGER, "svc", 4).await;
    l.call(
        "PATCH",
        &format!("/api/agent-instances/{}", service.id),
        Auth::Session(STRANGER),
        Some(json!({ "kind": "service" })),
    )
    .await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let (tenant, slug) = lab::did_parts(&service.did);
    let id = l
        .call(
            "POST",
            &format!("/api/services/{tenant}/{slug}/install"),
            Auth::Session(OWNER),
            Some(json!({})),
        )
        .await
        .body["id"]
        .as_str()
        .unwrap()
        .to_string();
    l.call(
        "POST",
        &format!("/api/subscriptions/{id}/revoke"),
        Auth::Session(OWNER),
        None,
    )
    .await;
    let body = json!({
        "object": format!("agentid_service:{}", service.did),
        "relation": "consumer",
        "subject": agent_subject(&mine.did),
    });
    let r = l
        .call("POST", "/api/grants", Auth::Session(OWNER), Some(body))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_vocabulary_is_what_writes_accept() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let other = l.agent(OWNER, "bob", 3).await;
    let r = l
        .call("GET", "/api/grants/vocabulary", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let relations: Vec<_> = r.body["grants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["relation"].clone())
        .collect();
    assert_eq!(relations, vec![json!("message_send"), json!("consumer")]);
    assert_eq!(r.body["roles"].as_array().unwrap().len(), 3);
    assert_eq!(r.body["scopes"].as_array().unwrap().len(), 6);
    for relation in ["reader", "member", "manager"] {
        let body = json!({ "object": agent_subject(&mine.did), "relation": relation, "subject": agent_subject(&other.did) });
        let r = l
            .call("POST", "/api/grants", Auth::Session(OWNER), Some(body))
            .await;
        assert_eq!(
            r.status,
            StatusCode::BAD_REQUEST,
            "{relation} is not in the vocabulary"
        );
    }
    let r = l
        .call("GET", "/api/grants/vocabulary", Auth::None, None)
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn concurrent_nesting_cannot_build_two_levels() {
    for _ in 0..8 {
        let l = console_lab().await;
        for g in ["top", "mid", "low"] {
            group(&l, Auth::Session(OWNER), g).await;
        }
        let mid = format!("agentid_group:{OWNER}/mid#member");
        let low = format!("agentid_group:{OWNER}/low#member");
        let (a, b) = tokio::join!(
            join(&l, Auth::Session(OWNER), "top", &mid),
            join(&l, Auth::Session(OWNER), "mid", &low)
        );
        assert!(
            !(a == StatusCode::CREATED && b == StatusCode::CREATED),
            "top > mid > low would be two levels"
        );
    }
}
