//! The danger zone: a confirm token works once and only for the action
//! and tenant it was issued for, transfers and deletion keep the tenant
//! owned and recoverable, and a suspended tenant's tokens stop working.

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
#[path = "console/tenant_kit.rs"]
mod tenant_kit;

use axum::http::StatusCode;
use harness::*;
use lab::{Auth, OWNER, STRANGER, now};
use serde_json::json;
use tenant_kit::*;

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
async fn an_identity_event_that_fails_to_store_is_counted_as_dropped() {
    let l = with_third().await;
    l.agent(OWNER, "ada", 1).await;
    sqlx::query(
        "CREATE TRIGGER auth.refuse_events BEFORE INSERT ON agent_identity_events \
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .execute(&l.pool)
    .await
    .unwrap();
    let token = ask(&l, OWNER, "rotate-keys", json!({})).await.body["confirm_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        confirm(&l, OWNER, "rotate-keys", &token).await,
        StatusCode::OK
    );
    let dropped: i64 =
        sqlx::query_scalar("SELECT dropped FROM auth.tenant_audit_head WHERE tenant_id = ?")
            .bind(OWNER)
            .fetch_one(&l.pool)
            .await
            .unwrap();
    assert_eq!(dropped, 1, "the lost key.revoked event is counted");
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
