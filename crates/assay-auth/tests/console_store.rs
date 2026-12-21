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
     VALUES ('inst_1', 'bp_1', 'usr_a', 's1', 'a', 'did:web:identity.example.test:usr_a:s1', 'k', 0)",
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
        source: "rest".into(),
        seq: None,
        prev_hash: None,
        hash: None,
        delegation: None,
        commit: Default::default(),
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
                source: Some("rest".into()),
                search: None,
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
        email: None,
    };
    s.create_invite(&inv).await.unwrap();
    assert!(
        s.redeem_invite("c1", "usr_b", None, 200.0)
            .await
            .unwrap()
            .is_none(),
        "expired"
    );
    assert_eq!(
        s.redeem_invite("c1", "usr_b", None, 50.0)
            .await
            .unwrap()
            .unwrap()
            .id,
        "inv_1"
    );
    assert!(
        s.redeem_invite("c1", "usr_c", None, 51.0)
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

async fn governance(s: &dyn ConsoleStore) {
    use assay_auth::console::audit_store::{AuditSettings, AuditSink};
    use assay_auth::console::chain::{GENESIS, verify_rows};
    let g = "usr_gov";
    for i in 0..4 {
        let mut r = audit_row(&format!("g{i}"), 10.0 + i as f64, "ok", None);
        r.tenant_id = g.into();
        let times: Vec<f64> = (0..200)
            .map(|k| 1_797_562_323.839_364_3 + (i * 200 + k) as f64 * 0.123_456_789_1)
            .collect();
        r.detail = json!({ "expires_at": times });
        assert_eq!(s.append_audit(&r, None).await.unwrap(), Some(i + 1));
    }
    let chain = s.audit_chain(g, 0, 10).await.unwrap();
    assert!(
        verify_rows(0, GENESIS.into(), &chain).ok,
        "fractional timestamps in a detail read back as they were hashed"
    );
    let mut marker = audit_row("gp", 50.0, "ok", None);
    marker.tenant_id = g.into();
    marker.action = "audit.retention.prune".into();
    let pruned = s.prune_audit(&marker, 2, 12.5).await.unwrap();
    assert_eq!(pruned.through_seq, 2);
    let head = s.audit_head(g).await.unwrap().unwrap();
    assert_eq!((head.seq, head.anchor_seq), (5, 2));
    let rest = s.audit_chain(g, head.anchor_seq, 10).await.unwrap();
    assert!(verify_rows(head.anchor_seq, head.anchor_hash.clone(), &rest).ok);
    assert!(s.audit_tenants().await.unwrap().contains(&g.to_string()));
    s.record_dropped(g).await.unwrap();
    assert_eq!(s.audit_head(g).await.unwrap().unwrap().dropped, 1);
    assert_eq!(s.count_unchained(g, 0.0).await.unwrap(), 0);
    let fresh = "usr_never_appended";
    s.record_dropped(fresh).await.unwrap();
    let head = s.audit_head(fresh).await.unwrap().unwrap();
    assert_eq!(
        (head.seq, head.hash.as_str(), head.dropped),
        (0, GENESIS, 1),
        "a drop before the first append is counted on a genesis head"
    );
    let mut first = audit_row("f1", 60.0, "ok", None);
    first.tenant_id = fresh.into();
    assert_eq!(s.append_audit(&first, None).await.unwrap(), Some(1));
    assert_eq!(s.audit_head(fresh).await.unwrap().unwrap().dropped, 1);

    let settings = AuditSettings {
        tenant_id: g.into(),
        retention_days: 90,
        pending_days: Some(30),
        pending_at: Some(5.0),
        updated_at: 1.0,
    };
    s.put_audit_settings(&settings).await.unwrap();
    assert_eq!(s.audit_settings(g).await.unwrap(), Some(settings));
    assert_eq!(s.all_audit_settings().await.unwrap().len(), 1);
    let sink = AuditSink {
        tenant_id: g.into(),
        url: "https://x/".into(),
        secret_enc: "e".into(),
        cursor_seq: 2,
        created_at: 1.0,
        updated_at: 1.0,
        last_ok_at: None,
        last_error_at: None,
        last_error: None,
        last_test_at: None,
    };
    s.put_audit_sink(&sink).await.unwrap();
    assert!(s.claim_sink_test(g, 100.0).await.unwrap());
    assert!(
        !s.claim_sink_test(g, 120.0).await.unwrap(),
        "one test a minute"
    );
    s.sink_progress(g, None, Some("HTTP 5xx"), 3.0)
        .await
        .unwrap();
    s.sink_progress(g, Some(4), None, 4.0).await.unwrap();
    let got = s.audit_sink(g).await.unwrap().unwrap();
    assert_eq!((got.cursor_seq, got.last_error.as_deref()), (4, None));
    assert_eq!(s.all_audit_sinks().await.unwrap().len(), 1);
    assert!(s.delete_audit_sink(g).await.unwrap());

    s.set_request_block(g, "usr_x", true, 1.0).await.unwrap();
    s.set_request_block(g, "usr_x", true, 2.0).await.unwrap();
    assert!(s.request_blocked(g, "usr_x").await.unwrap());
    s.set_request_block(g, "usr_x", false, 3.0).await.unwrap();
    assert!(!s.request_blocked(g, "usr_x").await.unwrap());
}

/// Erasure keeps the chain verifiable, names every redacted row in a
/// chained `account.erased` row, and a changed unredacted value is caught.
async fn erasure(s: &dyn ConsoleStore) {
    use assay_auth::console::chain::{
        ACCOUNT_ERASED, Erasure, GENESIS, unexplained_redactions, verify_rows,
    };
    let g = "usr_era";
    let mut rows = Vec::new();
    for (i, (actor, subject)) in [
        ("user:usr_gone", None),
        ("user:usr_gone/token:pat_1", Some("grp_1")),
        ("user:usr_stay", Some("user:usr_gone")),
        ("user:usr_gone_not", Some("user:usr_stay")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut r = audit_row(&format!("e{i}"), 10.0 + i as f64, "ok", Some("k"));
        r.tenant_id = g.into();
        r.actor = actor.into();
        r.subject = subject.map(str::to_string);
        s.append_audit(&r, None).await.unwrap();
        rows.push(r);
    }
    assert_eq!(
        s.tenants_mentioning("usr_gone").await.unwrap(),
        vec![g.to_string()]
    );
    let erasure = Erasure {
        user_id: "usr_gone".into(),
        did: "did:web:identity.example.test:usr_gone:me".into(),
        pseudonym: "erased:p1".into(),
    };
    let mut marker = audit_row("e_mark", 20.0, "ok", None);
    marker.tenant_id = g.into();
    marker.action = ACCOUNT_ERASED.into();
    marker.actor = "system".into();
    let ids = s.erase_mentions(&erasure, &marker).await.unwrap();
    assert_eq!(
        ids,
        vec!["e0", "e1", "e2"],
        "the look-alike user is left alone"
    );
    let chain = s.audit_chain(g, 0, 10).await.unwrap();
    assert!(
        verify_rows(0, GENESIS.into(), &chain).ok,
        "redaction keeps the chain"
    );
    assert_eq!(chain[0].actor, "erased:p1");
    assert_eq!(
        chain[1].subject.as_deref(),
        Some("grp_1"),
        "an unrelated subject stays"
    );
    assert!(chain[0].commit.redacted && !chain[3].commit.redacted);
    assert!(
        chain.iter().all(
            |r| !r.actor.contains("usr_gone:") && r.subject.as_deref() != Some("user:usr_gone")
        )
    );
    let (redacted, erasures) = s.redaction_state(g).await.unwrap();
    assert_eq!(redacted.len(), 3);
    assert_eq!(unexplained_redactions(&redacted, &erasures), 0);
    assert_eq!(unexplained_redactions(&redacted, &[]), 3);
    assert!(
        s.erase_mentions(&erasure, &marker)
            .await
            .unwrap()
            .is_empty(),
        "nothing left to erase"
    );

    let mut forged = chain.clone();
    forged[3].subject = Some("user:usr_other".into());
    assert!(
        !verify_rows(0, GENESIS.into(), &forged).ok,
        "a changed subject breaks its commitment"
    );
    let mut unsalted = chain.clone();
    unsalted[3].commit.actor_salt = None;
    assert!(
        !verify_rows(0, GENESIS.into(), &unsalted).ok,
        "only a redacted row may drop a salt"
    );
}

/// The pending mark, its last-owner check, the purge claim, holds and the
/// export slot.
async fn accounts(s: &dyn ConsoleStore) {
    use assay_auth::console::account::{ACCOUNT_DELETED, ACCOUNT_PENDING, AccountState, Blocker};
    let u = "usr_acct";
    let state = AccountState {
        user_id: u.into(),
        status: ACCOUNT_PENDING.into(),
        delete_after: Some(10.0),
        erase: true,
        requested_at: 1.0,
        updated_at: 1.0,
    };
    assert!(s.begin_account_deletion(&state).await.unwrap().is_empty());
    assert!(
        s.begin_account_deletion(&state).await.unwrap().is_empty(),
        "already pending"
    );
    assert_eq!(s.account_state(u).await.unwrap(), Some(state.clone()));
    assert!(s.cancel_account_deletion(u).await.unwrap());
    assert!(!s.cancel_account_deletion(u).await.unwrap());
    assert!(s.begin_account_deletion(&state).await.unwrap().is_empty());
    assert!(s.due_account_deletions(5.0).await.unwrap().is_empty());
    assert_eq!(s.due_account_deletions(20.0).await.unwrap().len(), 1);
    assert_eq!(s.claim_account_purge(u, 20.0).await.unwrap(), Ok(()));
    assert_eq!(
        s.claim_account_purge(u, 21.0).await.unwrap(),
        Err(Vec::new()),
        "claimed once"
    );
    s.finish_account_purge(u, 22.0).await.unwrap();
    assert_eq!(
        s.account_state(u).await.unwrap().unwrap().status,
        ACCOUNT_DELETED
    );
    assert!(
        !s.cancel_account_deletion(u).await.unwrap(),
        "too late to cancel"
    );

    let a = AccountState {
        user_id: "usr_a".into(),
        ..state
    };
    assert_eq!(
        s.begin_account_deletion(&a).await.unwrap(),
        vec![Blocker {
            tenant_id: "usr_a".into(),
            reasons: vec!["agents".into()]
        }]
    );
    assert_eq!(
        s.account_state("usr_a").await.unwrap(),
        None,
        "nothing changes when blocked"
    );

    assert!(
        s.set_erasure_hold("t1", u, Some("user:o"), 1.0)
            .await
            .unwrap()
    );
    assert!(
        !s.set_erasure_hold("t1", u, Some("user:o"), 2.0)
            .await
            .unwrap()
    );
    assert!(s.erasure_held("t1", u).await.unwrap());
    assert!(s.set_erasure_hold("t1", u, None, 3.0).await.unwrap());
    assert!(!s.erasure_held("t1", u).await.unwrap());

    assert!(s.claim_export(u, 100.0).await.unwrap());
    assert!(!s.claim_export(u, 200.0).await.unwrap(), "one an hour");
    assert!(s.claim_export(u, 3700.0).await.unwrap());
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
        email: Some(format!("{id}@example.com")),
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
    let invites = s.list_invites(T).await.unwrap();
    let ids: Vec<&str> = invites.iter().map(|i| i.id.as_str()).collect();
    assert!(ids.contains(&"inv_now") && !ids.contains(&"inv_stale"));
    let bound = invites.iter().find(|i| i.id == "inv_now").unwrap();
    assert_eq!(bound.email.as_deref(), Some("inv_now@example.com"));
}

/// A founder-only tenant as the release before `enrolled_by` left it.
const BACKFILL_SEED: [&str; 5] = [
    "INSERT INTO auth.users (id, created_at) VALUES ('usr_bf', 0)",
    "INSERT INTO auth.agent_blueprints (id, tenant_id, display_name, harness, transport, created_at, updated_at)
     VALUES ('bp_bf', 'usr_bf', 'b', 'h', 'mcp', 0, 0)",
    "INSERT INTO auth.agent_instances (id, blueprint_id, tenant_id, slug, display_name, did, public_key, created_at)
     VALUES ('inst_bf', 'bp_bf', 'usr_bf', 'bf', 'a', 'did:web:identity.example.test:usr_bf:bf', 'k', 0)",
    "INSERT INTO auth.agent_keys (instance_id, key_id, tenant_id, public_key, status, created_at)
     VALUES ('inst_bf', 'key-1', 'usr_bf', 'k', 'active', 0)",
    "DELETE FROM engine.migrations WHERE module = 'auth.enrolled_by_backfill'",
];
/// The agent's enroller, found only when its key's adder is the same.
const BACKFILLED: &str = "SELECT i.enrolled_by FROM auth.agent_instances i
    JOIN auth.agent_keys k ON k.instance_id = i.id AND k.added_by = i.enrolled_by
    WHERE i.id = 'inst_bf'";

/// Two boots racing the upgrade attribute the agent and chain its row once.
async fn backfill_race(a: &dyn ConsoleStore, b: &dyn ConsoleStore) {
    use assay_auth::console::chain::{GENESIS, verify_rows};
    let (x, y) = tokio::join!(a.backfill_enrolled_by(1.0), b.backfill_enrolled_by(1.0));
    assert_eq!(x.unwrap() + y.unwrap(), 1);
    let rows = a.audit_chain("usr_bf", 0, 10).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].action, "agent.enrolled_by_backfilled");
    assert_eq!(rows[0].detail["instance_id"], json!("inst_bf"));
    assert!(verify_rows(0, GENESIS.into(), &rows).ok);
    assert_eq!(a.backfill_enrolled_by(2.0).await.unwrap(), 0);
}

async fn exercise(s: Arc<dyn ConsoleStore>, m: Arc<dyn McpStore>) {
    governance(s.as_ref()).await;
    erasure(s.as_ref()).await;
    accounts(s.as_ref()).await;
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

#[cfg(feature = "backend-sqlite")]
async fn file_pool(dir: &std::path::Path) -> sqlx::SqlitePool {
    use sqlx::Executor;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let (dir, main) = (dir.to_path_buf(), dir.join("main.db"));
    SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let dir = dir.clone();
            Box::pin(async move {
                for db in ["engine", "auth"] {
                    let file = dir.join(format!("{db}.db"));
                    conn.execute(format!("ATTACH DATABASE '{}' AS {db}", file.display()).as_str())
                        .await?;
                }
                Ok(())
            })
        })
        .connect_with(
            SqliteConnectOptions::new()
                .filename(main)
                .create_if_missing(true),
        )
        .await
        .unwrap()
}

#[cfg(feature = "backend-sqlite")]
#[tokio::test]
async fn racing_boots_backfill_each_agent_once_sqlite() {
    use assay_auth::console::SqliteConsoleStore;
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (file_pool(dir.path()).await, file_pool(dir.path()).await);
    for stmt in ["CREATE TABLE IF NOT EXISTS engine.migrations (
            module TEXT NOT NULL, version INTEGER NOT NULL, PRIMARY KEY (module, version))"]
    {
        sqlx::query(stmt).execute(&first).await.unwrap();
    }
    assay_auth::store::configure_did_host("identity.example.test", Some("previous.example.test"))
        .unwrap();
    assay_auth::schema::migrate_sqlite(&first).await.unwrap();
    for stmt in BACKFILL_SEED {
        sqlx::query(stmt).execute(&first).await.unwrap();
    }
    backfill_race(
        &SqliteConsoleStore::new(first.clone()),
        &SqliteConsoleStore::new(second),
    )
    .await;
    let by: Option<String> = sqlx::query_scalar(BACKFILLED)
        .fetch_one(&first)
        .await
        .unwrap();
    assert_eq!(by.as_deref(), Some("usr_bf"));
}

/// A boot that scanned before a racing boot committed attributes and
/// chains nothing.
#[cfg(feature = "backend-postgres")]
async fn backfill_behind_a_racing_boot(pool: &sqlx::PgPool) {
    use assay_auth::console::audit_store::AuditChain;
    for stmt in [
        "UPDATE auth.agent_instances SET enrolled_by = NULL WHERE id = 'inst_bf'",
        BACKFILL_SEED[4],
    ] {
        sqlx::query(stmt).execute(pool).await.unwrap();
    }
    let mut racing = pool.begin().await.unwrap();
    sqlx::query("UPDATE auth.agent_instances SET enrolled_by = 'usr_bf' WHERE id = 'inst_bf'")
        .execute(&mut *racing)
        .await
        .unwrap();
    let store = assay_auth::console::PostgresConsoleStore::new(pool.clone());
    let late = tokio::spawn(async move { store.backfill_enrolled_by(3.0).await });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    racing.commit().await.unwrap();
    assert_eq!(late.await.unwrap().unwrap(), 0);
    let store = assay_auth::console::PostgresConsoleStore::new(pool.clone());
    assert_eq!(store.audit_chain("usr_bf", 0, 10).await.unwrap().len(), 1);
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
    assay_auth::store::configure_did_host("identity.example.test", Some("previous.example.test"))
        .unwrap();
    assay_auth::schema::migrate_postgres(&pool)
        .await
        .expect("migrate");
    assay_auth::store::configure_did_host("identity.example.test", Some("previous.example.test"))
        .unwrap();
    assay_auth::schema::migrate_postgres(&pool)
        .await
        .expect("migrate twice");
    for stmt in BACKFILL_SEED {
        sqlx::query(stmt).execute(&pool).await.unwrap();
    }
    backfill_race(
        &assay_auth::console::PostgresConsoleStore::new(pool.clone()),
        &assay_auth::console::PostgresConsoleStore::new(pool.clone()),
    )
    .await;
    let by: Option<String> = sqlx::query_scalar(BACKFILLED)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(by.as_deref(), Some("usr_bf"));
    backfill_behind_a_racing_boot(&pool).await;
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
