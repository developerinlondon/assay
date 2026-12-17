//! Members and roles, notification preferences and the danger zone. Each
//! test pins a rule: only an invite lets someone in, only an owner changes
//! roles, the last owner stays, a confirm token works once and only for the
//! action and tenant it was issued for, and nothing crosses tenants.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-oidc-provider",
    feature = "auth-zanzibar"
))]

mod common;
#[path = "console/harness.rs"]
mod harness;
#[path = "lifecycle/lab.rs"]
mod lab;

use std::sync::Arc;

use assay_auth::store::{SqliteSessionStore, SqliteUserStore};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use harness::*;
use lab::{Auth, Lab, OWNER, Reply, STRANGER, now};
use serde_json::{Value, json};
use tower::ServiceExt;

const THIRD: &str = "usr_third03";

async fn with_third() -> Lab {
    let l = console_lab().await;
    lab::add_user(
        &Arc::new(SqliteUserStore::new(l.pool.clone())),
        &Arc::new(SqliteSessionStore::new(l.pool.clone())),
        THIRD,
    )
    .await;
    l
}

/// A call as `user` acting in `tenant`.
async fn as_in(
    l: &Lab,
    user: &str,
    tenant: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> Reply {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("assay_session=sess_{user}"))
        .header("x-agentid-tenant", tenant);
    let req = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            req.body(Body::from(b.to_string()))
        }
        None => req.body(Body::empty()),
    }
    .unwrap();
    let resp = l.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    Reply {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn invite(l: &Lab, by: &str, role: &str) -> Reply {
    l.call(
        "POST",
        "/api/members/invites",
        Auth::Session(by),
        Some(json!({ "role": role })),
    )
    .await
}

async fn join_as(l: &Lab, owner: &str, user: &str, role: &str) {
    let code = invite(l, owner, role).await.body["code"]
        .as_str()
        .unwrap()
        .to_string();
    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(user),
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
}

#[tokio::test]
async fn only_an_invite_lets_someone_in_and_only_once() {
    let l = with_third().await;
    let r = as_in(&l, STRANGER, OWNER, "GET", "/api/members", None).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "no membership without an invite"
    );
    let r = as_in(&l, STRANGER, OWNER, "GET", "/api/agent-instances", None).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "identity routes honour membership too"
    );

    let inv = invite(&l, OWNER, "member").await;
    assert_eq!(inv.status, StatusCode::CREATED);
    let code = inv.body["code"].as_str().unwrap().to_string();
    assert!(code.starts_with("aid_inv_"));
    let listed = l
        .call("GET", "/api/members/invites", Auth::Session(OWNER), None)
        .await;
    assert!(
        !listed.body.to_string().contains(&code),
        "codes are shown once"
    );

    let accept = |who: &'static str| {
        let code = code.clone();
        let l = &l;
        async move {
            l.call(
                "POST",
                "/api/members/accept",
                Auth::Session(who),
                Some(json!({ "code": code })),
            )
            .await
            .status
        }
    };
    assert_eq!(accept(STRANGER).await, StatusCode::OK);
    assert_eq!(accept(THIRD).await, StatusCode::NOT_FOUND, "single use");
    let members = as_in(&l, STRANGER, OWNER, "GET", "/api/members", None).await;
    assert_eq!(members.body["members"].as_array().unwrap().len(), 2);
    let r = as_in(&l, STRANGER, OWNER, "GET", "/api/groups", None).await;
    assert_eq!(r.status, StatusCode::OK, "members read");
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "POST",
        "/api/groups",
        Some(json!({ "slug": "x" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "members do not write");
    let r = as_in(&l, THIRD, OWNER, "GET", "/api/groups", None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn revoked_and_expired_invites_do_nothing() {
    let l = with_third().await;
    let inv = invite(&l, OWNER, "member").await;
    let (id, code) = (
        inv.body["id"].as_str().unwrap(),
        inv.body["code"].as_str().unwrap(),
    );
    let r = l
        .call(
            "DELETE",
            &format!("/api/members/invites/{id}"),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "B cannot revoke A's invite"
    );
    l.call(
        "DELETE",
        &format!("/api/members/invites/{id}"),
        Auth::Session(OWNER),
        None,
    )
    .await;
    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(STRANGER),
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    let inv = invite(&l, OWNER, "member").await;
    let code = inv.body["code"].as_str().unwrap();
    sqlx::query("UPDATE auth.tenant_invites SET expires_at = 1")
        .execute(&l.pool)
        .await
        .unwrap();
    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(THIRD),
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn roles_gate_agents_invites_and_role_changes() {
    let l = with_third().await;
    l.agent(OWNER, "ada", 1).await;
    join_as(&l, OWNER, STRANGER, "admin").await;
    join_as(&l, OWNER, THIRD, "member").await;
    let r = as_in(&l, STRANGER, OWNER, "GET", "/api/agent-instances", None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        r.body.as_array().unwrap().len(),
        1,
        "an admin manages the tenant's agents"
    );
    let r = as_in(&l, THIRD, OWNER, "GET", "/api/agent-instances", None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "a member does not");

    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "POST",
        "/api/members/invites",
        Some(json!({ "role": "admin" })),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "only an owner invites admins"
    );
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "PATCH",
        &format!("/api/members/{THIRD}"),
        Some(json!({ "role": "admin" })),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "only an owner changes roles"
    );
    let r = as_in(
        &l,
        THIRD,
        OWNER,
        "DELETE",
        &format!("/api/members/{STRANGER}"),
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a member removes nobody else"
    );
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "DELETE",
        &format!("/api/members/{OWNER}"),
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "an admin cannot remove an owner"
    );
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "DELETE",
        &format!("/api/members/{THIRD}"),
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::NO_CONTENT,
        "an admin removes a member"
    );
    let r = as_in(&l, THIRD, OWNER, "GET", "/api/members", None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "removal is immediate");
}

#[tokio::test]
async fn the_last_owner_can_be_neither_demoted_nor_removed() {
    let l = with_third().await;
    join_as(&l, OWNER, STRANGER, "admin").await;
    let me = format!("/api/members/{OWNER}");
    let r = l
        .call(
            "PATCH",
            &me,
            Auth::Session(OWNER),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let r = l.call("DELETE", &me, Auth::Session(OWNER), None).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let r = l
        .call("GET", "/api/members", Auth::Session(OWNER), None)
        .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "the refused change left the owner in place"
    );

    let them = format!("/api/members/{STRANGER}");
    let r = l
        .call(
            "PATCH",
            &them,
            Auth::Session(OWNER),
            Some(json!({ "role": "owner" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = l
        .call(
            "PATCH",
            &me,
            Auth::Session(OWNER),
            Some(json!({ "role": "member" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "another owner exists now");
    let r = l
        .call("GET", "/api/agent-instances", Auth::Session(OWNER), None)
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a demoted founder no longer manages agents"
    );
    let r = as_in(&l, STRANGER, OWNER, "DELETE", &them, None).await;
    assert_eq!(
        r.status,
        StatusCode::CONFLICT,
        "the new sole owner cannot leave either"
    );
}

#[tokio::test]
async fn notification_preferences_are_per_user_and_validated() {
    let l = console_lab().await;
    let r = l
        .call("GET", "/api/me/notifications", Auth::Session(OWNER), None)
        .await;
    assert_eq!(
        r.body["preferences"]["events"]["grant_request"]["email"],
        true
    );
    assert_eq!(r.body["delivery"], "stored_only");
    let update = json!({
        "events": { "new_sign_in": { "email": false } },
        "quiet_hours": { "start": "22:00", "end": "07:00", "timezone": "Europe/London" },
    });
    let r = l
        .call(
            "PUT",
            "/api/me/notifications",
            Auth::Session(OWNER),
            Some(update),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        r.body["preferences"]["events"]["new_sign_in"]["email"],
        false
    );
    let bad = json!({ "events": { "lunch": { "email": true } } });
    let r = l
        .call(
            "PUT",
            "/api/me/notifications",
            Auth::Session(OWNER),
            Some(bad),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = l
        .call(
            "GET",
            "/api/me/notifications",
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(
        r.body["preferences"]["events"]["new_sign_in"]["email"],
        true
    );
    assert!(r.body["preferences"]["quiet_hours"].is_null());
}

async fn ask(l: &Lab, who: &str, action: &str, body: Value) -> Reply {
    l.call(
        "POST",
        &format!("/api/danger/{action}"),
        Auth::Session(who),
        Some(body),
    )
    .await
}

async fn confirm(l: &Lab, who: &str, action: &str, token: &str) -> StatusCode {
    l.call(
        "POST",
        &format!("/api/danger/{action}/confirm"),
        Auth::Session(who),
        Some(json!({ "confirm_token": token })),
    )
    .await
    .status
}

#[tokio::test]
async fn a_confirm_token_is_bound_to_its_action_tenant_and_one_use() {
    let l = with_third().await;
    let agent = l.agent(OWNER, "ada", 1).await;
    join_as(&l, OWNER, STRANGER, "admin").await;
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "POST",
        "/api/danger/revoke-agents",
        Some(json!({})),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "only an owner");

    let token = ask(&l, OWNER, "rotate-keys", json!({})).await.body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(token.starts_with("aid_cfm_"));
    assert_eq!(
        confirm(&l, OWNER, "revoke-agents", &token).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        confirm(&l, STRANGER, "rotate-keys", &token).await,
        StatusCode::FORBIDDEN
    );
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "POST",
        "/api/danger/rotate-keys/confirm",
        Some(json!({ "confirm_token": token })),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "an admin cannot spend an owner's token"
    );
    let live = l.token(&agent.did, &agent.key).await;
    assert_eq!(l.gate(&agent, &live).await, StatusCode::OK);
    assert_eq!(
        confirm(&l, OWNER, "rotate-keys", &token).await,
        StatusCode::OK
    );
    assert_eq!(
        confirm(&l, OWNER, "rotate-keys", &token).await,
        StatusCode::FORBIDDEN,
        "one use"
    );
    assert_eq!(
        l.gate(&agent, &live).await,
        StatusCode::UNAUTHORIZED,
        "old keys are dead"
    );
    let expired = ask(&l, OWNER, "revoke-agents", json!({})).await.body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    sqlx::query("UPDATE auth.danger_confirmations SET expires_at = 1")
        .execute(&l.pool)
        .await
        .unwrap();
    assert_eq!(
        confirm(&l, OWNER, "revoke-agents", &expired).await,
        StatusCode::FORBIDDEN
    );
    let events = audit(&l, Auth::Session(OWNER), "?kind=danger").await;
    assert!(events.iter().any(|e| e["action"] == "danger.rotate-keys"));
}

#[tokio::test]
async fn revoke_all_agents_touches_only_the_owners_tenant() {
    let l = console_lab().await;
    let mine = l.agent(OWNER, "ada", 1).await;
    let theirs = l.agent(STRANGER, "eve", 2).await;
    let token = ask(&l, OWNER, "revoke-agents", json!({})).await.body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        confirm(&l, OWNER, "revoke-agents", &token).await,
        StatusCode::OK
    );
    assert_eq!(
        l.exchange(&mine.did, &mine.key).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        l.exchange(&theirs.did, &theirs.key).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn ownership_transfers_only_to_a_member() {
    let l = with_third().await;
    let r = ask(
        &l,
        OWNER,
        "transfer-ownership",
        json!({ "to_user_id": STRANGER }),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "not a member");
    join_as(&l, OWNER, STRANGER, "member").await;
    let token = ask(
        &l,
        OWNER,
        "transfer-ownership",
        json!({ "to_user_id": STRANGER }),
    )
    .await
    .body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        confirm(&l, OWNER, "transfer-ownership", &token).await,
        StatusCode::OK
    );
    let members = l
        .call("GET", "/api/members", Auth::Session(OWNER), None)
        .await;
    let role = |u: &str| {
        members.body["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["user_id"] == u)
            .unwrap()["role"]
            .clone()
    };
    assert_eq!(role(STRANGER), "owner");
    assert_eq!(role(OWNER), "admin");
    let r = ask(&l, OWNER, "delete-tenant", json!({})).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "the old owner lost the danger zone"
    );
}

#[tokio::test]
async fn deletion_suspends_the_tenant_until_cancelled_or_purged() {
    let l = console_lab().await;
    let agent = l.agent(OWNER, "ada", 1).await;
    group(&l, Auth::Session(OWNER), "ops").await;
    let token = ask(&l, OWNER, "delete-tenant", json!({ "grace_days": 3 }))
        .await
        .body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        confirm(&l, OWNER, "delete-tenant", &token).await,
        StatusCode::OK
    );
    assert_eq!(
        group(&l, Auth::Session(OWNER), "more").await,
        StatusCode::FORBIDDEN
    );
    let r = l
        .call("GET", "/api/agent-instances", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(
        l.exchange(&agent.did, &agent.key).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        group(&l, Auth::Session(STRANGER), "theirs").await,
        StatusCode::CREATED
    );

    let r = l
        .call(
            "POST",
            "/api/danger/delete-tenant/cancel",
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(
        l.exchange(&agent.did, &agent.key).await.status,
        StatusCode::OK
    );

    let token = ask(&l, OWNER, "delete-tenant", json!({})).await.body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    confirm(&l, OWNER, "delete-tenant", &token).await;
    assert_eq!(
        assay_auth::console::routes::tenant::danger::purge_due(&l.ctx)
            .await
            .unwrap(),
        0,
        "nothing is purged inside the grace period"
    );
    sqlx::query("UPDATE auth.tenant_state SET delete_after = 1")
        .execute(&l.pool)
        .await
        .unwrap();
    assert_eq!(
        assay_auth::console::routes::tenant::danger::purge_due(&l.ctx)
            .await
            .unwrap(),
        1
    );
    let r = l
        .call(
            "POST",
            "/api/danger/delete-tenant/cancel",
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "a purged tenant is gone");
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM auth.agentid_groups WHERE tenant_id = ?")
            .bind(OWNER)
            .fetch_one(&l.pool)
            .await
            .unwrap();
    assert_eq!(rows, 0);
    let status: String = sqlx::query_scalar("SELECT status FROM auth.agent_instances WHERE id = ?")
        .bind(&agent.id)
        .fetch_one(&l.pool)
        .await
        .unwrap();
    assert_eq!(status, "revoked");
    assert_eq!(
        group(&l, Auth::Session(STRANGER), "still").await,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn another_owner_cannot_spend_an_owners_confirm_token() {
    let l = with_third().await;
    join_as(&l, OWNER, STRANGER, "owner").await;
    let token = ask(&l, OWNER, "revoke-agents", json!({})).await.body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "POST",
        "/api/danger/revoke-agents/confirm",
        Some(json!({ "confirm_token": token })),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "bound to the user who asked"
    );
    assert_eq!(
        confirm(&l, OWNER, "revoke-agents", &token).await,
        StatusCode::OK
    );
}

async fn promote(l: &Lab, user: &str) {
    join_as(l, OWNER, user, "member").await;
    let r = l
        .call(
            "PATCH",
            &format!("/api/members/{user}"),
            Auth::Session(OWNER),
            Some(json!({ "role": "owner" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
}

async fn demote_founder(l: &Lab, role: &str) {
    let r = l
        .call(
            "PATCH",
            &format!("/api/members/{OWNER}"),
            Auth::Session(OWNER),
            Some(json!({ "role": role })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
}

#[tokio::test]
async fn a_demoted_founder_loses_service_endpoints_and_entitlements() {
    let l = with_third().await;
    let svc = l.agent(OWNER, "svc", 4).await;
    let r = l
        .call(
            "PATCH",
            &format!("/api/agent-instances/{}", svc.id),
            Auth::Session(OWNER),
            Some(json!({ "kind": "service" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let (tenant, slug) = lab::did_parts(&svc.did);
    let endpoints = format!("/api/services/{tenant}/{slug}/endpoints");
    let entitlements = format!("/api/services/{tenant}/{slug}/entitlements");
    assert_eq!(
        l.call("GET", &endpoints, Auth::Session(OWNER), None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        l.call("GET", &entitlements, Auth::Session(OWNER), None)
            .await
            .status,
        StatusCode::OK
    );
    promote(&l, STRANGER).await;
    demote_founder(&l, "member").await;
    assert_eq!(
        l.call("GET", &endpoints, Auth::Session(OWNER), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        l.call("GET", &entitlements, Auth::Session(OWNER), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn an_invite_dies_with_its_creators_right_to_issue_it() {
    let l = with_third().await;
    let admin_code = invite(&l, OWNER, "admin").await.body["code"]
        .as_str()
        .unwrap()
        .to_string();
    let member_code = invite(&l, OWNER, "member").await.body["code"]
        .as_str()
        .unwrap()
        .to_string();
    promote(&l, STRANGER).await;
    demote_founder(&l, "admin").await;
    let accept = |code: &str| {
        let body = json!({ "code": code });
        let l = &l;
        async move {
            l.call(
                "POST",
                "/api/members/accept",
                Auth::Session(THIRD),
                Some(body),
            )
            .await
            .status
        }
    };
    let invites = as_in(&l, STRANGER, OWNER, "GET", "/api/members/invites", None).await;
    let revoked: Vec<_> = invites.body["invites"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| !i["revoked_at"].is_null())
        .map(|i| i["role"].clone())
        .collect();
    assert_eq!(
        revoked,
        vec![json!("admin")],
        "demotion revoked the invite it can no longer issue"
    );
    assert_eq!(
        accept(&admin_code).await,
        StatusCode::NOT_FOUND,
        "an admin cannot have invited an admin"
    );
    assert_eq!(
        accept(&member_code).await,
        StatusCode::OK,
        "an admin may still invite members"
    );
}

#[tokio::test]
async fn accepting_rechecks_the_creators_role() {
    let l = with_third().await;
    promote(&l, STRANGER).await;
    let code = as_in(
        &l,
        STRANGER,
        OWNER,
        "POST",
        "/api/members/invites",
        Some(json!({ "role": "owner" })),
    )
    .await
    .body["code"]
        .as_str()
        .unwrap()
        .to_string();
    sqlx::query("UPDATE auth.tenant_members SET role = 'member' WHERE user_id = ?")
        .bind(STRANGER)
        .execute(&l.pool)
        .await
        .unwrap();
    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(THIRD),
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_role_change_that_names_a_removed_member_changes_nothing() {
    let l = with_third().await;
    let store = l.ctx.console.as_ref().unwrap();
    use assay_auth::console::RoleChange;
    let changes = [
        RoleChange {
            user_id: THIRD.into(),
            role: Some("owner".into()),
        },
        RoleChange {
            user_id: OWNER.into(),
            role: Some("admin".into()),
        },
    ];
    assert!(
        !store.change_roles(OWNER, &changes, 1.0).await.unwrap(),
        "THIRD is no member"
    );
    assert!(
        store.get_member(OWNER, OWNER).await.unwrap().is_none(),
        "the founder kept its role"
    );
    let alone = [RoleChange {
        user_id: OWNER.into(),
        role: Some("admin".into()),
    }];
    assert!(
        !store.change_roles(OWNER, &alone, 1.0).await.unwrap(),
        "no owner would remain"
    );
    assert!(store.get_member(OWNER, OWNER).await.unwrap().is_none());
}

#[tokio::test]
async fn transfer_and_leave_racing_never_leave_the_tenant_ownerless() {
    for _ in 0..8 {
        let l = with_third().await;
        join_as(&l, OWNER, STRANGER, "member").await;
        let token = ask(
            &l,
            OWNER,
            "transfer-ownership",
            json!({ "to_user_id": STRANGER }),
        )
        .await
        .body["confirm_token"]
            .as_str()
            .unwrap()
            .to_string();
        let path = format!("/api/members/{STRANGER}");
        let leave = as_in(&l, STRANGER, OWNER, "DELETE", &path, None);
        let (_, _) = tokio::join!(confirm(&l, OWNER, "transfer-ownership", &token), leave);
        let owners = assay_auth::console::tenancy::owners(l.ctx.console.as_deref().unwrap(), OWNER)
            .await
            .unwrap();
        assert!(!owners.is_empty(), "the tenant was left without an owner");
    }
}

#[tokio::test]
async fn a_cancel_that_lands_before_the_purge_claim_wins() {
    let l = console_lab().await;
    let agent = l.agent(OWNER, "ada", 1).await;
    let token = ask(&l, OWNER, "delete-tenant", json!({})).await.body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    confirm(&l, OWNER, "delete-tenant", &token).await;
    sqlx::query("UPDATE auth.tenant_state SET delete_after = 1")
        .execute(&l.pool)
        .await
        .unwrap();
    let store = l.ctx.console.as_ref().unwrap();
    let stale = store.due_deletions(1e12).await.unwrap().remove(0);
    let r = l
        .call(
            "POST",
            "/api/danger/delete-tenant/cancel",
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let purged = assay_auth::console::routes::tenant::danger::purge_tenant(&l.ctx, stale)
        .await
        .unwrap();
    assert!(!purged);
    assert_eq!(
        l.exchange(&agent.did, &agent.key).await.status,
        StatusCode::OK,
        "agents survive"
    );
}

#[tokio::test]
async fn a_token_acts_only_in_the_tenant_it_was_made_for() {
    let l = with_third().await;
    join_as(&l, OWNER, STRANGER, "member").await;
    group(&l, Auth::Session(OWNER), "ops").await;
    let r = l
        .call(
            "POST",
            "/api/me/tokens",
            Auth::Session(STRANGER),
            Some(json!({ "name": "t", "scopes": ["grants:read"], "tenant_id": OWNER })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let bound = r.body["token"].as_str().unwrap().to_string();
    let r = l
        .call("GET", "/api/groups", Auth::Bearer(&bound), None)
        .await;
    assert_eq!(
        r.body["groups"].as_array().unwrap().len(),
        1,
        "acts in the founder's tenant"
    );
    let own = pat(&l, STRANGER, &["grants:read"]).await;
    let req = |token: &str| {
        Request::builder()
            .uri("/api/groups")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("x-agentid-tenant", OWNER)
            .body(Body::empty())
            .unwrap()
    };
    let status = l.app.clone().oneshot(req(&own)).await.unwrap().status();
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a token for one tenant cannot be pointed at another"
    );
    let status = l.app.clone().oneshot(req(&bound)).await.unwrap().status();
    assert_eq!(status, StatusCode::OK);
    let r = l
        .call(
            "POST",
            "/api/me/tokens",
            Auth::Session(THIRD),
            Some(json!({ "name": "t", "scopes": ["grants:read"], "tenant_id": OWNER })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "no token for a tenant you are not in"
    );
}

#[tokio::test]
async fn account_events_are_shown_only_to_the_user_who_acted() {
    let l = with_third().await;
    join_as(&l, OWNER, STRANGER, "member").await;
    pat(&l, OWNER, &["audit:read"]).await;
    l.call("DELETE", "/api/me/sessions", Auth::Session(OWNER), None)
        .await;
    let founder = audit(&l, Auth::Session(OWNER), "?kind=account").await;
    assert_eq!(founder.len(), 2, "{founder:?}");
    let r = as_in(&l, STRANGER, OWNER, "GET", "/api/audit?kind=account", None).await;
    assert_eq!(
        r.body["events"],
        json!([]),
        "a member does not see the founder's account"
    );
}

#[tokio::test]
async fn only_the_founder_deletes_a_personal_tenant() {
    let l = with_third().await;
    promote(&l, STRANGER).await;
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "POST",
        "/api/danger/delete-tenant",
        Some(json!({})),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = ask(&l, OWNER, "delete-tenant", json!({})).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn a_purge_that_died_midway_is_taken_over_later() {
    let l = console_lab().await;
    let agent = l.agent(OWNER, "ada", 1).await;
    let token = ask(&l, OWNER, "delete-tenant", json!({})).await.body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    confirm(&l, OWNER, "delete-tenant", &token).await;
    let purge = || assay_auth::console::routes::tenant::danger::purge_due(&l.ctx);
    sqlx::query("UPDATE auth.tenant_state SET status = 'purging', updated_at = ?")
        .bind(now() as f64)
        .execute(&l.pool)
        .await
        .unwrap();
    assert_eq!(purge().await.unwrap(), 0, "a live claim is left alone");
    sqlx::query("UPDATE auth.tenant_state SET updated_at = 1")
        .execute(&l.pool)
        .await
        .unwrap();
    assert_eq!(purge().await.unwrap(), 1, "a stale claim is taken over");
    assert_eq!(purge().await.unwrap(), 0);
    let status: String = sqlx::query_scalar("SELECT status FROM auth.tenant_state")
        .fetch_one(&l.pool)
        .await
        .unwrap();
    assert_eq!(status, "deleted");
    assert_eq!(
        l.exchange(&agent.did, &agent.key).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_suspended_tenants_live_machine_tokens_stop_working() {
    let l = console_lab().await;
    let agent = l.agent(OWNER, "ada", 1).await;
    let token = l.token(&agent.did, &agent.key).await;
    assert_eq!(l.gate(&agent, &token).await, StatusCode::OK);
    for status in ["pending_deletion", "purging"] {
        sqlx::query(
            "INSERT INTO auth.tenant_state (tenant_id, status, delete_after, requested_by, updated_at)
             VALUES (?, ?, 9e12, ?, 0)
             ON CONFLICT (tenant_id) DO UPDATE SET status = excluded.status",
        )
        .bind(OWNER)
        .bind(status)
        .bind(OWNER)
        .execute(&l.pool)
        .await
        .unwrap();
        assert_eq!(
            l.gate(&agent, &token).await,
            StatusCode::FORBIDDEN,
            "{status}"
        );
    }
}
