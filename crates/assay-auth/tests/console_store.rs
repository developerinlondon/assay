//! Every console, tenancy and MCP-connection query on both backends, so a
//! Postgres-only SQL mistake fails here rather than in production. The
//! Postgres case runs when `TEST_DATABASE_URL` names a server.

#![cfg(feature = "auth-oidc-provider")]

mod common;

use std::sync::Arc;

use assay_auth::console::{
    AuditQuery, AuditRecord, Confirmation, ConsoleStore, GrantRequest, Group, Invite,
    PersonalToken, TenantState,
};
use assay_auth::oidc_provider::mcp::McpStore;
use serde_json::json;

const T: &str = "usr_a";

/// One agent instance for the last-seen rows to point at.
const SEED: [&str; 3] = [
    "INSERT INTO auth.users (id, created_at) VALUES ('usr_a', 0)",
    "INSERT INTO auth.agent_blueprints (id, tenant_id, display_name, harness, transport, created_at, updated_at)
     VALUES ('bp_1', 'usr_a', 'b', 'h', 'mcp', 0, 0)",
    "INSERT INTO auth.agent_instances (id, blueprint_id, tenant_id, slug, display_name, did, public_key, created_at)
     VALUES ('inst_1', 'bp_1', 'usr_a', 's1', 'a', 'did:web:agentid.rs:usr_a:s1', 'k', 0)",
];

fn audit_row(id: &str, at: f64, outcome: &str, key: Option<&str>) -> AuditRecord {
    AuditRecord {
        id: id.into(),
        tenant_id: T.into(),
        created_at: at,
        last_at: at,
        kind: "token".into(),
        action: "agent.token_exchange".into(),
        outcome: outcome.into(),
        actor: "did:x".into(),
        agent_did: Some("did:x".into()),
        key_id: Some("key-1".into()),
        subject: None,
        detail: json!({ "n": 1 }),
        count: 1,
        dedupe_key: key.map(str::to_string),
    }
}

async fn groups_and_requests(s: &dyn ConsoleStore) {
    let g = Group {
        id: "grp_1".into(),
        tenant_id: T.into(),
        slug: "ops".into(),
        name: "Ops".into(),
        created_at: 1.0,
        updated_at: 1.0,
    };
    assert!(s.create_group(&g).await.unwrap());
    assert!(
        !s.create_group(&Group {
            id: "grp_2".into(),
            ..g.clone()
        })
        .await
        .unwrap()
    );
    assert!(s.rename_group(T, "ops", "Ops team", 2.0).await.unwrap());
    assert_eq!(
        s.get_group(T, "ops").await.unwrap().unwrap().name,
        "Ops team"
    );
    assert!(s.get_group("usr_b", "ops").await.unwrap().is_none());
    assert_eq!(s.list_groups(T).await.unwrap().len(), 1);
    assert!(s.delete_group(T, "ops").await.unwrap());

    let r = GrantRequest {
        id: "greq_1".into(),
        tenant_id: T.into(),
        object: "agentid_agent:did:a".into(),
        relation: "message_send".into(),
        subject: "agentid_agent:did:b".into(),
        status: "pending".into(),
        requested_by: "did:b".into(),
        reason: None,
        created_at: 1.0,
        decided_at: None,
        decided_by: None,
    };
    s.create_grant_request(&r).await.unwrap();
    assert_eq!(
        s.list_grant_requests(T, Some("pending"))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(s.list_grant_requests(T, None).await.unwrap().len(), 1);
    assert!(
        s.decide_grant_request(T, "greq_1", "approved", "user:usr_a", 2.0)
            .await
            .unwrap()
    );
    assert!(
        !s.decide_grant_request(T, "greq_1", "denied", "user:usr_a", 3.0)
            .await
            .unwrap()
    );
    s.reopen_grant_request(T, "greq_1").await.unwrap();
    assert_eq!(
        s.get_grant_request(T, "greq_1")
            .await
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
    assert!(
        s.get_grant_request("usr_b", "greq_1")
            .await
            .unwrap()
            .is_none()
    );
}

async fn tokens_audit_and_seen(s: &dyn ConsoleStore) {
    let t = PersonalToken {
        id: "pat_1".into(),
        user_id: T.into(),
        tenant_id: T.into(),
        name: "ci".into(),
        token_hash: "h1".into(),
        prefix: "aid_pat_abcd".into(),
        scopes: vec!["audit:read".into()],
        created_at: 1.0,
        expires_at: 9e12,
        last_used_at: None,
        revoked_at: None,
    };
    s.create_token(&t).await.unwrap();
    assert_eq!(
        s.token_by_hash("h1").await.unwrap().unwrap().scopes,
        t.scopes
    );
    s.touch_token("pat_1", 100.0).await.unwrap();
    assert!(!s.revoke_token("usr_b", "pat_1", 5.0).await.unwrap());
    assert!(s.revoke_token(T, "pat_1", 5.0).await.unwrap());
    assert_eq!(s.list_tokens(T).await.unwrap()[0].revoked_at, Some(5.0));

    s.append_audit(&audit_row("a1", 10.0, "ok", None), None)
        .await
        .unwrap();
    for (i, at) in [(2, 20.0), (3, 21.0)] {
        s.append_audit(
            &audit_row(&format!("a{i}"), at, "denied", Some("k")),
            Some(60.0),
        )
        .await
        .unwrap();
    }
    assert_eq!(s.count_audit(T, "denied", 0.0).await.unwrap(), 2);
    let page = s
        .list_audit(
            T,
            &AuditQuery {
                limit: 1,
                ..AuditQuery::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page[0].id, "a2");
    let older = s
        .list_audit(
            T,
            &AuditQuery {
                before: Some((page[0].created_at, page[0].id.clone())),
                outcome: Some("ok".into()),
                kind: Some("token".into()),
                agent_did: Some("did:x".into()),
                since: Some(0.0),
                viewer: None,
                limit: 10,
            },
        )
        .await
        .unwrap();
    assert_eq!(older.len(), 1);
    assert_eq!(older[0].detail, json!({ "n": 1 }));

    s.touch_last_seen(T, "inst_1", Some("key-1"), 5.0)
        .await
        .unwrap();
    s.touch_last_seen(T, "inst_1", Some("key-2"), 6.0)
        .await
        .unwrap();
    let seen = s.last_seen(T).await.unwrap();
    assert_eq!(
        (seen[0].last_seen_at, seen[0].key_id.as_deref()),
        (6.0, Some("key-2"))
    );
    assert!(s.passkey_names(T).await.unwrap().is_empty());
    assert!(!s.rename_passkey(T, b"none", "x").await.unwrap());
    assert!(!s.delete_passkey(T, b"none").await.unwrap());
    assert!(
        !s.transition_subscription(T, "sub_x", "active", "paused", 1.0)
            .await
            .unwrap()
    );
}

async fn tenancy(s: &dyn ConsoleStore) {
    s.put_member(T, "usr_b", "admin", 1.0).await.unwrap();
    s.put_member(T, "usr_b", "owner", 2.0).await.unwrap();
    assert_eq!(
        s.get_member(T, "usr_b").await.unwrap().unwrap().role,
        "owner"
    );
    assert_eq!(s.list_members(T).await.unwrap().len(), 1);
    assert_eq!(s.memberships("usr_b").await.unwrap()[0].tenant_id, T);
    assert!(s.delete_member(T, "usr_b").await.unwrap());

    let inv = Invite {
        id: "inv_1".into(),
        tenant_id: T.into(),
        code_hash: "c1".into(),
        role: "member".into(),
        created_by: T.into(),
        created_at: 1.0,
        expires_at: 100.0,
        used_by: None,
        used_at: None,
        revoked_at: None,
    };
    s.create_invite(&inv).await.unwrap();
    assert!(
        s.redeem_invite("c1", "usr_b", 200.0)
            .await
            .unwrap()
            .is_none(),
        "expired"
    );
    assert_eq!(
        s.redeem_invite("c1", "usr_b", 50.0)
            .await
            .unwrap()
            .unwrap()
            .id,
        "inv_1"
    );
    assert!(
        s.redeem_invite("c1", "usr_c", 51.0)
            .await
            .unwrap()
            .is_none(),
        "used"
    );
    assert!(!s.revoke_invite(T, "inv_1", 60.0).await.unwrap());
    assert_eq!(s.list_invites(T).await.unwrap().len(), 1);

    s.create_confirmation(&Confirmation {
        token_hash: "t1".into(),
        tenant_id: T.into(),
        user_id: T.into(),
        action: "rotate-keys".into(),
        params: json!({ "a": 1 }),
        created_at: 1.0,
        expires_at: 100.0,
    })
    .await
    .unwrap();
    assert!(
        s.consume_confirmation("t1", T, T, "delete-tenant", 2.0)
            .await
            .unwrap()
            .is_none()
    );
    let c = s
        .consume_confirmation("t1", T, T, "rotate-keys", 2.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c.params, json!({ "a": 1 }));
    assert!(
        s.consume_confirmation("t1", T, T, "rotate-keys", 3.0)
            .await
            .unwrap()
            .is_none()
    );

    let st = TenantState {
        tenant_id: T.into(),
        status: "pending_deletion".into(),
        delete_after: Some(10.0),
        requested_by: T.into(),
        updated_at: 1.0,
    };
    s.put_tenant_state(&st).await.unwrap();
    assert_eq!(s.due_deletions(11.0).await.unwrap().len(), 1);
    assert!(s.due_deletions(9.0).await.unwrap().is_empty());
    assert!(!s.clear_tenant_state(T, "deleted").await.unwrap());
    assert!(s.clear_tenant_state(T, "pending_deletion").await.unwrap());
    assert!(s.tenant_state(T).await.unwrap().is_none());

    assert!(
        s.join_member(T, "usr_j", "member", 1.0).await.unwrap(),
        "absent: inserted"
    );
    assert!(
        !s.join_member(T, "usr_j", "owner", 2.0).await.unwrap(),
        "live: untouched"
    );
    assert_eq!(
        s.get_member(T, "usr_j").await.unwrap().unwrap().role,
        "member"
    );
    s.put_member(T, "usr_j", "none", 3.0).await.unwrap();
    assert!(
        s.join_member(T, "usr_j", "admin", 4.0).await.unwrap(),
        "removed: revived"
    );
    assert!(
        !s.join_member(T, T, "member", 5.0).await.unwrap(),
        "the founder is never demoted"
    );
    assert!(s.delete_member(T, "usr_j").await.unwrap());
    use assay_auth::console::RoleChange;
    let change = |user: &str, role: Option<&str>| RoleChange {
        user_id: user.into(),
        role: role.map(str::to_string),
    };
    s.put_member(T, "usr_m", "member", 1.0).await.unwrap();
    assert!(
        !s.change_roles(T, &[change(T, Some("admin"))], 2.0)
            .await
            .unwrap(),
        "last owner"
    );
    assert!(s.get_member(T, T).await.unwrap().is_none(), "rolled back");
    assert!(
        s.change_roles(
            T,
            &[change("usr_m", Some("owner")), change(T, Some("admin"))],
            2.0
        )
        .await
        .unwrap()
    );
    assert_eq!(s.get_member(T, T).await.unwrap().unwrap().role, "admin");
    assert!(
        !s.change_roles(T, &[change("usr_gone", Some("owner"))], 3.0)
            .await
            .unwrap()
    );
    assert!(s.get_member(T, "usr_gone").await.unwrap().is_none());
    assert!(s.change_roles(T, &[change(T, None)], 4.0).await.unwrap());
    assert_eq!(
        s.get_member(T, T).await.unwrap().unwrap().role,
        "none",
        "a founder is tombstoned"
    );

    s.put_tenant_state(&TenantState {
        delete_after: Some(10.0),
        ..st.clone()
    })
    .await
    .unwrap();
    assert!(!s.claim_deletion(T, 9.0).await.unwrap(), "not due");
    assert!(s.claim_deletion(T, 11.0).await.unwrap());
    assert!(!s.claim_deletion(T, 12.0).await.unwrap(), "claimed once");
    assert_eq!(s.tenant_state(T).await.unwrap().unwrap().status, "purging");

    s.put_notification_prefs(T, &json!({ "x": true }), 1.0)
        .await
        .unwrap();
    s.put_notification_prefs(T, &json!({ "x": false }), 2.0)
        .await
        .unwrap();
    assert_eq!(
        s.notification_prefs(T).await.unwrap(),
        Some(json!({ "x": false }))
    );
}

async fn connections(m: &dyn McpStore) {
    let c = "https://app.example.com/c.json";
    assert!(m.reserve_connection(T, c, "cimd", 1000.0).await.unwrap());
    assert!(!m.reserve_connection(T, c, "cimd", 1001.0).await.unwrap());
    assert_eq!(
        m.count_live_connections(T, "cimd", 1002.0).await.unwrap(),
        1
    );
    assert_eq!(
        m.count_live_connections(T, "cimd", 5000.0).await.unwrap(),
        0,
        "stale reservation"
    );
    m.bind_connection(T, c, "inst_gone", 1003.0).await.unwrap();
    let rows = m.list_connections(T, 1004.0).await.unwrap();
    assert_eq!((rows.len(), rows[0].live), (1, false));
    m.release_connection(T, c).await.unwrap();
    assert_eq!(
        m.list_connections(T, 1004.0).await.unwrap().len(),
        1,
        "bound rows stay"
    );
    assert!(m.disconnect(T, c).await.unwrap());
    assert!(!m.disconnect(T, c).await.unwrap());
}

/// A token or invite lands only at the creator's current `auth_epoch` (0
/// for the seeded user); one written for a session from before a takeover
/// would carry an older one.
async fn epoch_bound_writes(s: &dyn ConsoleStore) {
    let token = |id: &str| PersonalToken {
        id: id.into(),
        user_id: T.into(),
        tenant_id: T.into(),
        name: "epoch".into(),
        token_hash: format!("hash-{id}"),
        prefix: "aid_pat_epch".into(),
        scopes: vec!["audit:read".into()],
        created_at: 1.0,
        expires_at: 9e12,
        last_used_at: None,
        revoked_at: None,
    };
    let invite = |id: &str| Invite {
        id: id.into(),
        tenant_id: T.into(),
        code_hash: format!("code-{id}"),
        role: "member".into(),
        created_by: T.into(),
        created_at: 1.0,
        expires_at: 9e12,
        used_by: None,
        used_at: None,
        revoked_at: None,
    };
    assert!(
        !s.create_token_at_epoch(&token("pat_stale"), 1)
            .await
            .unwrap()
    );
    assert!(s.token_by_hash("hash-pat_stale").await.unwrap().is_none());
    assert!(s.create_token_at_epoch(&token("pat_now"), 0).await.unwrap());
    assert!(s.token_by_hash("hash-pat_now").await.unwrap().is_some());
    assert!(
        !s.create_invite_at_epoch(&invite("inv_stale"), 1)
            .await
            .unwrap()
    );
    assert!(
        s.create_invite_at_epoch(&invite("inv_now"), 0)
            .await
            .unwrap()
    );
    let ids: Vec<String> = s
        .list_invites(T)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect();
    assert!(ids.contains(&"inv_now".to_string()) && !ids.contains(&"inv_stale".to_string()));
}

async fn exercise(s: Arc<dyn ConsoleStore>, m: Arc<dyn McpStore>) {
    groups_and_requests(s.as_ref()).await;
    tokens_audit_and_seen(s.as_ref()).await;
    tenancy(s.as_ref()).await;
    connections(m.as_ref()).await;
    epoch_bound_writes(s.as_ref()).await;
}

#[cfg(feature = "backend-sqlite")]
#[tokio::test]
async fn console_store_covers_every_query_sqlite() {
    let pool = common::setup_sqlite().await;
    for stmt in SEED {
        sqlx::query(stmt).execute(&pool).await.unwrap();
    }
    exercise(
        assay_auth::console::SqliteConsoleStore::new(pool.clone()).into_dyn(),
        assay_auth::oidc_provider::mcp::SqliteMcpStore::new(pool).into_dyn(),
    )
    .await;
}

#[cfg(feature = "backend-postgres")]
#[tokio::test]
async fn console_store_covers_every_query_pg() {
    use sqlx::PgPool;
    let Ok(admin_url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("TEST_DATABASE_URL unset; skipping console_store_covers_every_query_pg");
        return;
    };
    let name = format!(
        "assay_test_console_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = PgPool::connect(&admin_url).await.expect("admin connect");
    for stmt in [
        format!("DROP DATABASE IF EXISTS {name}"),
        format!("CREATE DATABASE {name}"),
    ] {
        sqlx::query(&stmt).execute(&admin).await.unwrap();
    }
    let mut url = url::Url::parse(&admin_url).unwrap();
    url.set_path(&format!("/{name}"));
    let pool = PgPool::connect(url.as_str())
        .await
        .expect("connect test db");
    for stmt in [
        "CREATE SCHEMA IF NOT EXISTS engine",
        "CREATE TABLE IF NOT EXISTS engine.migrations (
            module TEXT NOT NULL, version INTEGER NOT NULL, PRIMARY KEY (module, version))",
    ] {
        sqlx::query(stmt).execute(&pool).await.unwrap();
    }
    assay_auth::schema::migrate_postgres(&pool)
        .await
        .expect("migrate");
    assay_auth::schema::migrate_postgres(&pool)
        .await
        .expect("migrate twice");
    for stmt in SEED {
        sqlx::query(stmt).execute(&pool).await.unwrap();
    }
    exercise(
        assay_auth::console::PostgresConsoleStore::new(pool.clone()).into_dyn(),
        assay_auth::oidc_provider::mcp::PostgresMcpStore::new(pool.clone()).into_dyn(),
    )
    .await;
    pool.close().await;
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name}"))
        .execute(&admin)
        .await
        .unwrap();
}
