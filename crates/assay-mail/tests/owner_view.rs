//! The tenant owner's read-only view of its agents' mail, the shared
//! principal mapping (humans are `user:<id>` subjects), and mail in the
//! tenant audit feed.

mod common;

use assay_auth::zanzibar::SubjectRef;
use axum::http::StatusCode;
use common::{Who, World};
use serde_json::json;

struct Lab {
    world: World,
    paul: String,
    ada: String,
    ada_id: String,
}

async fn instance_id(world: &World, did: &str) -> String {
    sqlx::query_scalar("SELECT id FROM auth.agent_instances WHERE did = ?")
        .bind(did)
        .fetch_one(&world.pool)
        .await
        .expect("instance id")
}

/// Tenant `usr_a` with agents Paul and Ada, where Paul may message Ada and
/// has sent her one message; tenant `usr_b` with its own owner.
async fn lab() -> Lab {
    let world = World::new().await;
    world.add_owner("usr_a", "nayeem").await;
    world.add_owner("usr_b", "eve").await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let ada = world.add_agent("usr_a", "ada000000002", "Ada").await;
    world.allow(&ada, World::agent_subject(&paul)).await;
    let sent = world
        .send(
            Who::Token(&paul),
            json!({ "to_did": ada, "subject": "hi", "body": "status?" }),
        )
        .await;
    assert_eq!(sent.status, StatusCode::CREATED, "{:?}", sent.body);
    let ada_id = instance_id(&world, &ada).await;
    Lab {
        world,
        paul,
        ada,
        ada_id,
    }
}

#[tokio::test]
async fn the_owner_reads_an_agents_inbox_without_reading_it_for_the_agent() {
    let l = lab().await;
    let inbox = l
        .world
        .call(
            Who::Session("usr_a"),
            "GET",
            &format!("/owner/agents/{}/inbox", l.ada_id),
            None,
        )
        .await;
    assert_eq!(inbox.status, StatusCode::OK, "{:?}", inbox.body);
    assert_eq!(inbox.body["unread_count"], 1);
    let id = inbox.body["messages"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let msg = l
        .world
        .call(
            Who::Session("usr_a"),
            "GET",
            &format!("/owner/agents/{}/messages/{id}", l.ada_id),
            None,
        )
        .await;
    assert_eq!(msg.body["body"]["content"], "status?");
    let thread_id = msg.body["thread_id"].as_str().unwrap().to_string();
    let thread = l
        .world
        .call(
            Who::Session("usr_a"),
            "GET",
            &format!("/owner/agents/{}/threads/{thread_id}", l.ada_id),
            None,
        )
        .await;
    assert_eq!(thread.body["messages"].as_array().unwrap().len(), 1);

    let own = l.world.inbox(Who::Token(&l.ada)).await;
    assert_eq!(
        own.body["unread_count"], 1,
        "the owner's view leaves it unread for Ada"
    );
    let counts = l
        .world
        .call(Who::Session("usr_a"), "GET", "/owner/unread", None)
        .await;
    let ada = counts.body["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["did"] == l.ada.as_str())
        .cloned()
        .unwrap();
    assert_eq!(ada["unread"], 1);
    assert_eq!(counts.body["total_unread"], 1);
}

#[tokio::test]
async fn nobody_else_sees_an_agents_mail_through_the_owner_view() {
    let l = lab().await;
    let path = format!("/owner/agents/{}/inbox", l.ada_id);
    let other = l
        .world
        .call(Who::Session("usr_b"), "GET", &path, None)
        .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND, "another owner");
    for (who, refused) in [
        (Who::Token(&l.paul), StatusCode::NOT_FOUND),
        (Who::Admin, StatusCode::FORBIDDEN),
        (Who::Nobody, StatusCode::UNAUTHORIZED),
    ] {
        let r = l.world.call(who, "GET", &path, None).await;
        assert_eq!(r.status, refused, "{:?}", r.body);
    }
    let counts = l
        .world
        .call(Who::Session("usr_b"), "GET", "/owner/unread", None)
        .await;
    assert_eq!(counts.body["agents"], json!([]));
}

#[tokio::test]
async fn a_human_sender_is_checked_as_a_user_subject() {
    let l = lab().await;
    let body = json!({ "to_did": l.ada, "body": "hello from b" });
    let human_did = "did:web:neutronid.ai:usr_b:eve";
    l.world
        .allow(&l.ada, SubjectRef::direct("agentid_agent", human_did))
        .await;
    let r = l.world.send(Who::Session("usr_b"), body.clone()).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a human is not an agentid_agent subject"
    );
    l.world
        .allow(&l.ada, SubjectRef::direct("user", "usr_b"))
        .await;
    let r = l.world.send(Who::Session("usr_b"), body).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
}

#[tokio::test]
async fn sends_and_refusals_land_in_the_senders_tenant_feed() {
    let l = lab().await;
    l.world.org_default("usr_a", "deny").await;
    for _ in 0..2 {
        let r = l
            .world
            .send(
                Who::Token(&l.ada),
                json!({ "to_did": l.paul, "body": "no grant" }),
            )
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT tenant_id, outcome, count FROM auth.tenant_audit WHERE action = 'mail.send' ORDER BY created_at",
    )
    .fetch_all(&l.world.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            ("usr_a".to_string(), "ok".to_string(), 1),
            ("usr_a".to_string(), "denied".to_string(), 2),
        ]
    );
}

async fn as_member(l: &Lab, user: &str, role: &str) {
    sqlx::query(
        "INSERT INTO auth.users (id, display_name, did_slug, created_at) VALUES (?, ?, ?, 0.0)",
    )
    .bind(user)
    .bind(user)
    .bind(user)
    .execute(&l.world.pool)
    .await
    .unwrap();
    seat(l, user, role).await;
}

async fn seat(l: &Lab, user: &str, role: &str) {
    for sql in [
        "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at) VALUES ('usr_a', ?, ?, 0, 0)",
        "INSERT INTO auth.authz_grants (principal, org, scope, policy, source, granted_at) VALUES (?, 'usr_a', 'org/usr_a', 'role:' || ?, 'membership', 0)",
    ] {
        sqlx::query(sql)
            .bind(user)
            .bind(role)
            .execute(&l.world.pool)
            .await
            .unwrap();
    }
}

async fn view_in_tenant(l: &Lab, user: &str) -> StatusCode {
    use tower::ServiceExt;
    let sid = l.world.session(user).await;
    let req = axum::http::Request::builder()
        .uri(format!(
            "/api/v1/engine/messages/owner/agents/{}/inbox",
            l.ada_id
        ))
        .header("cookie", format!("assay_session={sid}"))
        .header("x-agentid-tenant", "usr_a")
        .body(axum::body::Body::empty())
        .unwrap();
    l.world.app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn an_admin_reads_agent_mail_in_the_tenant_but_a_member_does_not() {
    let l = lab().await;
    as_member(&l, "usr_admin", "admin").await;
    as_member(&l, "usr_member", "member").await;
    assert_eq!(view_in_tenant(&l, "usr_admin").await, StatusCode::OK);
    assert_eq!(
        view_in_tenant(&l, "usr_member").await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn tuples_naming_a_human_by_did_are_rewritten_once_to_user_subjects() {
    let l = lab().await;
    let human = SubjectRef::direct("agentid_agent", "did:web:neutronid.ai:usr_b:eve");
    l.world.allow(&l.ada, human.clone()).await;
    l.world
        .allow(
            &l.ada,
            SubjectRef::direct("agentid_agent", "did:web:neutronid.ai:usr_zz:nobody"),
        )
        .await;
    l.world
        .allow(
            &l.ada,
            SubjectRef::direct("agentid_agent", "did:web:neutronid.ai:usr_b:impostor"),
        )
        .await;
    let body = json!({ "to_did": l.ada, "body": "after the upgrade" });
    assert_eq!(
        l.world
            .send(Who::Session("usr_b"), body.clone())
            .await
            .status,
        StatusCode::FORBIDDEN
    );

    let n = assay_auth::principal::migrate_human_subjects(&l.world.auth)
        .await
        .unwrap();
    assert_eq!(n, 1, "only the human DID; agents and unknown DIDs stay");
    assert_eq!(
        l.world.send(Who::Session("usr_b"), body).await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        assay_auth::principal::migrate_human_subjects(&l.world.auth)
            .await
            .unwrap(),
        0,
        "idempotent"
    );
    let subjects: Vec<(String, String)> = sqlx::query_as(
        "SELECT subject_type, subject_id FROM auth.zanzibar_tuples WHERE object_id = ? ORDER BY subject_id",
    )
    .bind(&l.ada)
    .fetch_all(&l.world.pool)
    .await
    .unwrap();
    assert!(subjects.contains(&("user".to_string(), "usr_b".to_string())));
    assert!(
        subjects.contains(&("agentid_agent".to_string(), l.paul.clone())),
        "agent grants untouched"
    );
    assert!(
        !subjects
            .iter()
            .any(|(_, id)| id == "did:web:neutronid.ai:usr_b:eve")
    );
}

async fn founder_role(l: &Lab, role: &str) {
    sqlx::query("INSERT INTO auth.users (id, display_name, did_slug, created_at) VALUES ('usr_heir', 'heir', 'heir', 0.0)")
        .execute(&l.world.pool)
        .await
        .unwrap();
    for (user, r) in [("usr_heir", "owner"), ("usr_a", role)] {
        seat(l, user, r).await;
    }
}

#[tokio::test]
async fn a_founder_demoted_to_member_is_no_longer_the_tenants_human() {
    let l = lab().await;
    let body = json!({ "to_did": l.ada, "body": "still here?" });
    assert_eq!(
        l.world
            .send(Who::Session("usr_a"), body.clone())
            .await
            .status,
        StatusCode::CREATED
    );
    founder_role(&l, "member").await;
    assert_eq!(
        l.world.send(Who::Session("usr_a"), body).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_demoted_founder_cannot_use_a_grant_made_to_its_user_subject() {
    let l = lab().await;
    l.world
        .allow(&l.ada, SubjectRef::direct("user", "usr_a"))
        .await;
    founder_role(&l, "member").await;
    let r = l
        .world
        .send(
            Who::Session("usr_a"),
            json!({ "to_did": l.ada, "body": "via grant" }),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a member is not the tenant's human principal"
    );
}

#[tokio::test]
async fn the_owner_shortcut_needs_the_owner_role_not_the_founder_id() {
    let l = lab().await;
    founder_role(&l, "admin").await;
    let r = l
        .world
        .send(
            Who::Session("usr_a"),
            json!({ "to_did": l.ada, "body": "as admin" }),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "an admin founder needs a grant like anyone"
    );
    let r = l
        .world
        .send(
            Who::Token(&l.ada),
            json!({ "to_did": "did:web:neutronid.ai:usr_a:nayeem", "body": "hi" }),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "agents reach the founder only through a grant now"
    );
}
