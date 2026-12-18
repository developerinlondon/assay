//! The upgrade that records who enrolled an agent, and who added each of
//! its keys, attributes each earlier agent and its keys to its founder only
//! where nobody else could have enrolled it or added a key.

use super::harness::*;
use super::lab::{Agent, Auth, Lab, OWNER, STRANGER};
use super::{THIRD, join_as, with_third};
use assay_auth::agent_lifecycle::backfill::{BACKFILL_MARKER, ENROLLED_BY_BACKFILLED};
use assay_auth::console::audit_store::AuditChain;
use assay_auth::console::chain::{GENESIS, verify_rows};
use axum::http::StatusCode;
use serde_json::json;

/// The database as the previous release left it: no enroller or key adder
/// recorded and the backfill not yet run.
async fn released(l: &Lab) {
    exec(l, "UPDATE auth.agent_instances SET enrolled_by = NULL").await;
    exec(l, "UPDATE auth.agent_keys SET added_by = NULL").await;
    sqlx::query("DELETE FROM engine.migrations WHERE module = ?")
        .bind(BACKFILL_MARKER)
        .execute(&l.pool)
        .await
        .unwrap();
}

async fn boot(l: &Lab) {
    assay_auth::schema::migrate_sqlite(&l.pool).await.unwrap();
}

async fn exec(l: &Lab, sql: &str) {
    sqlx::query(sql).execute(&l.pool).await.unwrap();
}

async fn enroller(l: &Lab, a: &Agent) -> Option<String> {
    sqlx::query_scalar("SELECT enrolled_by FROM auth.agent_instances WHERE id = ?")
        .bind(&a.id)
        .fetch_one(&l.pool)
        .await
        .unwrap()
}

async fn key_adders(l: &Lab, a: &Agent) -> Vec<Option<String>> {
    sqlx::query_scalar("SELECT added_by FROM auth.agent_keys WHERE instance_id = ?")
        .bind(&a.id)
        .fetch_all(&l.pool)
        .await
        .unwrap()
}

async fn backfilled(l: &Lab) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM auth.tenant_audit WHERE action = ?")
        .bind(ENROLLED_BY_BACKFILLED)
        .fetch_one(&l.pool)
        .await
        .unwrap()
}

/// Upgrade a founder-only tenant after `setup` and report the agent's
/// enroller, which its key's adder must match, and how many rows the
/// backfill chained.
async fn upgraded_after(setup: &[&str]) -> (Option<String>, i64) {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    released(&l).await;
    for sql in setup {
        exec(&l, sql).await;
    }
    boot(&l).await;
    let enroller = enroller(&l, &a).await;
    assert_eq!(key_adders(&l, &a).await, vec![enroller.clone()]);
    (enroller, backfilled(&l).await)
}

#[tokio::test]
async fn a_sole_founders_agents_are_attributed_to_the_founder_with_one_chained_row_each() {
    let l = console_lab().await;
    let svc = service(&l).await;
    let a = l.agent(OWNER, "ada", 1).await;
    assert_eq!(
        consume(&l, OWNER, &svc, &a, None).await,
        StatusCode::CREATED
    );
    released(&l).await;
    boot(&l).await;

    assert_eq!(enroller(&l, &a).await.as_deref(), Some(OWNER));
    assert_eq!(enroller(&l, &svc).await.as_deref(), Some(OWNER));
    let founder = vec![Some(OWNER.to_string())];
    assert_eq!(key_adders(&l, &a).await, founder);
    assert_eq!(key_adders(&l, &svc).await, founder);
    let store = assay_auth::console::SqliteConsoleStore::new(l.pool.clone());
    let chain = store.audit_chain(OWNER, 0, 10_000).await.unwrap();
    assert!(verify_rows(0, GENESIS.into(), &chain).ok);
    let rows: Vec<_> = chain
        .iter()
        .filter(|r| r.action == ENROLLED_BY_BACKFILLED)
        .collect();
    assert_eq!(rows.len(), 2);
    let row = rows.iter().find(|r| r.detail["instance_id"] == json!(a.id));
    let row = row.expect("a row for each agent");
    assert_eq!(
        (row.kind.as_str(), row.actor.as_str(), row.source.as_str()),
        ("agent", "system", "system")
    );
    assert_eq!(row.subject.as_deref(), Some(a.did.as_str()));
    assert_eq!(row.detail["enrolled_by_backfilled_at_upgrade"], json!(true));

    let r = mint(&l, &a, Some(&svc.did), "v2").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let c = claims(r.body["access_token"].as_str().unwrap());
    assert_eq!(
        (c["act_for"].clone(), c["tenant_owner"].clone()),
        (json!(OWNER), json!(OWNER))
    );
}

#[tokio::test]
async fn another_current_member_leaves_the_agents_unattributed() {
    let other = format!(
        "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
         VALUES ('{OWNER}', '{STRANGER}', 'member', 0, 0)"
    );
    assert_eq!(upgraded_after(&[&other]).await, (None, 0));
}

#[tokio::test]
async fn any_invite_ever_issued_leaves_the_agents_unattributed() {
    let revoked = format!(
        "INSERT INTO auth.tenant_invites (id, tenant_id, code_hash, role, created_by, created_at, expires_at, revoked_at)
         VALUES ('inv_old', '{OWNER}', 'h', 'owner', '{OWNER}', 0, 1, 1)"
    );
    assert_eq!(upgraded_after(&[&revoked]).await, (None, 0));
}

#[tokio::test]
async fn a_member_audit_row_leaves_the_agents_unattributed() {
    let removed = format!(
        "INSERT INTO auth.tenant_audit (id, tenant_id, created_at, last_at, kind, action, outcome, actor)
         VALUES ('aud_old', '{OWNER}', 0, 0, 'member', 'member.remove', 'ok', '{OWNER}')"
    );
    assert_eq!(upgraded_after(&[&removed]).await, (None, 0));
}

#[tokio::test]
async fn a_danger_zone_audit_row_leaves_the_agents_unattributed() {
    let transfer = format!(
        "INSERT INTO auth.tenant_audit (id, tenant_id, created_at, last_at, kind, action, outcome, actor)
         VALUES ('aud_old', '{OWNER}', 0, 0, 'danger', 'danger.request', 'ok', '{OWNER}')"
    );
    assert_eq!(upgraded_after(&[&transfer]).await, (None, 0));
}

#[tokio::test]
async fn a_founder_pending_deletion_is_not_attributed() {
    let pending = format!(
        "INSERT INTO auth.account_state (user_id, status, delete_after, erase, requested_at, updated_at)
         VALUES ('{OWNER}', 'pending_deletion', NULL, 0, 0, 0)"
    );
    assert_eq!(upgraded_after(&[&pending]).await, (None, 0));
}

#[tokio::test]
async fn a_co_owner_who_joined_and_left_leaves_the_agents_unattributed() {
    let l = with_third().await;
    let a = l.agent(OWNER, "ada", 1).await;
    join_as(&l, OWNER, THIRD, "admin").await;
    let r = l
        .call(
            "DELETE",
            &format!("/api/members/{THIRD}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert!(r.status.is_success(), "{:?}", r.body);
    released(&l).await;
    exec(
        &l,
        &format!("DELETE FROM auth.tenant_members WHERE user_id = '{THIRD}'"),
    )
    .await;
    boot(&l).await;
    assert_eq!((enroller(&l, &a).await, backfilled(&l).await), (None, 0));
    assert_eq!(key_adders(&l, &a).await, vec![None]);
}

#[tokio::test]
async fn a_later_boot_changes_nothing_and_a_recorded_enroller_stays() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let b = l.agent(OWNER, "bob", 2).await;
    released(&l).await;
    exec(
        &l,
        &format!(
            "UPDATE auth.agent_instances SET enrolled_by = '{STRANGER}' WHERE id = '{}'",
            b.id
        ),
    )
    .await;
    boot(&l).await;
    assert_eq!(enroller(&l, &a).await.as_deref(), Some(OWNER));
    assert_eq!(enroller(&l, &b).await.as_deref(), Some(STRANGER));
    assert_eq!(
        key_adders(&l, &b).await,
        vec![None],
        "an unattributed agent"
    );
    assert_eq!(backfilled(&l).await, 1);

    exec(
        &l,
        &format!(
            "UPDATE auth.agent_instances SET enrolled_by = NULL WHERE id = '{}'",
            a.id
        ),
    )
    .await;
    boot(&l).await;
    assert_eq!(enroller(&l, &a).await, None, "only the upgrade attributes");
    assert_eq!(backfilled(&l).await, 1);
}

#[tokio::test]
async fn a_tenant_with_no_founder_account_is_not_attributed() {
    let orphaned = [
        "PRAGMA foreign_keys = OFF",
        "UPDATE auth.agent_instances SET tenant_id = 'usr_ghost01'",
    ];
    assert_eq!(upgraded_after(&orphaned).await, (None, 0));
}
