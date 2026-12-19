//! Store-level rules, against SQLite.

mod common;

use assay_mail::ids::{new_ulid, now_secs};
use assay_mail::types::{InboxCursor, InsertOutcome, Message, RateLimit};
use common::World;

fn message(sender: &str, recipient: &str, key: Option<&str>) -> Message {
    let id = new_ulid();
    Message {
        thread_id: id.clone(),
        task_id: id.clone(),
        message_ref: id.clone(),
        id,
        tenant_id: "usr_a".into(),
        sender_did: sender.into(),
        recipient_did: recipient.into(),
        recipient_tenant_id: "usr_a".into(),
        in_reply_to: None,
        kind: "message".into(),
        subject: String::new(),
        body: "hi".into(),
        body_format: "text".into(),
        idempotency_key: key.map(str::to_string),
        hop_count: 0,
        expires_at: None,
        created_at: now_secs(),
    }
}

#[tokio::test]
async fn migrations_are_idempotent() {
    let w = World::new().await;
    assay_mail::schema::migrate_sqlite(&w.pool)
        .await
        .expect("second run");
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM engine.migrations WHERE module = 'mail'")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(versions, [assay_mail::schema::MIGRATION_VERSION as i64]);
}

#[tokio::test]
async fn a_reused_idempotency_key_stores_one_row_and_returns_the_original() {
    let w = World::new().await;
    let first = message("did:s", "did:r", Some("k"));
    let second = message("did:s", "did:r", Some("k"));
    assert!(matches!(
        w.mail
            .store
            .insert_message(&first, &[], None, &Default::default())
            .await
            .unwrap(),
        InsertOutcome::Created
    ));
    match w
        .mail
        .store
        .insert_message(&second, &[], None, &Default::default())
        .await
        .unwrap()
    {
        InsertOutcome::Duplicate(prior) => assert_eq!(prior.message.id, first.id),
        InsertOutcome::Created | InsertOutcome::RateLimited | InsertOutcome::UnknownBlob => {
            panic!("second insert with the same key must not create")
        }
    }
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail.messages")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    let deliveries: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail.deliveries")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(deliveries, 1, "the loser must not leave an orphan delivery");
    let keyless_a = message("did:s", "did:r", None);
    let keyless_b = message("did:s", "did:r", None);
    for m in [&keyless_a, &keyless_b] {
        assert!(matches!(
            w.mail
                .store
                .insert_message(m, &[], None, &Default::default())
                .await
                .unwrap(),
            InsertOutcome::Created
        ));
    }
}

#[tokio::test]
async fn read_and_ack_transitions_report_whether_they_moved() {
    let w = World::new().await;
    let m = message("did:s", "did:r", None);
    w.mail
        .store
        .insert_message(&m, &[], None, &Default::default())
        .await
        .unwrap();
    let store = &w.mail.store;
    assert!(store.mark_read(&m.id, "did:r", 1.0, None).await.unwrap());
    assert!(
        !store.mark_read(&m.id, "did:r", 2.0, None).await.unwrap(),
        "already read"
    );
    assert!(
        !store
            .mark_read(&m.id, "did:other", 2.0, None)
            .await
            .unwrap(),
        "wrong recipient"
    );
    assert!(store.ack(&m.id, "did:r", 3.0, None).await.unwrap());
    assert!(!store.ack(&m.id, "did:r", 4.0, None).await.unwrap());
    let got = store.get_message(&m.id).await.unwrap().unwrap();
    assert_eq!(got.delivery.state, "acked");
    assert_eq!(got.delivery.read_at, Some(1.0));
    assert_eq!(got.delivery.acked_at, Some(3.0));
}

#[tokio::test]
async fn acking_an_unread_message_also_marks_it_read() {
    let w = World::new().await;
    let m = message("did:s", "did:r", None);
    w.mail
        .store
        .insert_message(&m, &[], None, &Default::default())
        .await
        .unwrap();
    w.mail.store.ack(&m.id, "did:r", 5.0, None).await.unwrap();
    let got = w.mail.store.get_message(&m.id).await.unwrap().unwrap();
    assert_eq!(got.delivery.read_at, Some(5.0));
}

#[tokio::test]
async fn inbox_cursor_resumes_after_the_given_row() {
    let w = World::new().await;
    let msgs: Vec<Message> = (0..3).map(|_| message("did:s", "did:r", None)).collect();
    for m in &msgs {
        w.mail
            .store
            .insert_message(m, &[], None, &Default::default())
            .await
            .unwrap();
    }
    let cursor = InboxCursor {
        rank: 0,
        id: msgs[2].id.clone(),
    };
    let rest = w
        .mail
        .store
        .inbox(
            "did:r",
            Some(&cursor),
            10,
            now_secs(),
            assay_mail::types::View::Agent,
        )
        .await
        .unwrap();
    let got: Vec<&str> = rest.iter().map(|s| s.message.id.as_str()).collect();
    assert_eq!(got, [msgs[1].id.as_str(), msgs[0].id.as_str()]);
}

#[tokio::test]
async fn the_pair_limit_is_checked_inside_the_insert() {
    let w = World::new().await;
    let rate = Some(RateLimit { since: 0.0, max: 2 });
    for _ in 0..2 {
        let m = message("did:s", "did:r", None);
        assert!(matches!(
            w.mail
                .store
                .insert_message(&m, &[], rate, &Default::default())
                .await
                .unwrap(),
            InsertOutcome::Created
        ));
    }
    let over = message("did:s", "did:r", None);
    assert!(matches!(
        w.mail
            .store
            .insert_message(&over, &[], rate, &Default::default())
            .await
            .unwrap(),
        InsertOutcome::RateLimited
    ));
    assert!(w.mail.store.get_message(&over.id).await.unwrap().is_none());
    let other = message("did:s", "did:other", None);
    assert!(matches!(
        w.mail
            .store
            .insert_message(&other, &[], rate, &Default::default())
            .await
            .unwrap(),
        InsertOutcome::Created
    ));
}

#[tokio::test]
async fn refused_sends_collapse_to_one_counted_audit_row_per_window() {
    let w = World::new().await;
    for _ in 0..50 {
        w.mail
            .store
            .audit_denied("did:s", "did:r", 120.0, 60)
            .await
            .unwrap();
    }
    w.mail
        .store
        .audit_denied("did:s", "did:r", 181.0, 60)
        .await
        .unwrap();
    let rows: Vec<(i64,)> = sqlx::query_as("SELECT count FROM mail.audit ORDER BY ts, count")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [50, 1]);
}

#[tokio::test]
async fn purge_removes_long_expired_messages_with_their_deliveries_and_old_audit() {
    let w = World::new().await;
    let mut gone = message("did:s", "did:r", None);
    gone.expires_at = Some(100.0);
    let mut grace = message("did:s", "did:r", None);
    grace.expires_at = Some(990.0);
    let mut live = message("did:s", "did:r", None);
    live.expires_at = Some(5000.0);
    for m in [&gone, &grace, &live] {
        w.mail
            .store
            .insert_message(m, &[], None, &Default::default())
            .await
            .unwrap();
    }
    sqlx::query("UPDATE mail.audit SET ts = 1.0 WHERE message_id = ?")
        .bind(&gone.id)
        .execute(&w.pool)
        .await
        .unwrap();
    let stats = w.mail.store.purge(1000.0, 100, 500).await.unwrap();
    assert_eq!((stats.messages, stats.audit), (1, 1));
    assert!(w.mail.store.get_message(&gone.id).await.unwrap().is_none());
    assert!(
        w.mail.store.get_message(&grace.id).await.unwrap().is_some(),
        "inside the grace period"
    );
    assert!(w.mail.store.get_message(&live.id).await.unwrap().is_some());
    let deliveries: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail.deliveries")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(deliveries, 2);
}

/// A V1 row: message and delivery only, as written before parts and tasks.
async fn v1_row(w: &World, id: &str, in_reply_to: Option<&str>, thread: &str, state: &str) {
    sqlx::query(
        "INSERT INTO mail.messages (id, tenant_id, sender_did, recipient_did, \
         recipient_tenant_id, thread_id, in_reply_to, kind, subject, body, body_format, \
         hop_count, created_at) VALUES (?, 'usr_a', 'did:s', 'did:r', 'usr_a', ?, ?, \
         'message', '', 'v1 body', 'markdown', 0, 1.0)",
    )
    .bind(id)
    .bind(thread)
    .bind(in_reply_to)
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO mail.deliveries (message_id, recipient_did, state, created_at) \
         VALUES (?, 'did:r', ?, 1.0)",
    )
    .bind(id)
    .bind(state)
    .execute(&w.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn v2_backfills_parts_tasks_and_refs_for_v1_messages_once() {
    let w = World::new().await;
    let ids: Vec<String> = (0..4).map(|_| new_ulid()).collect();
    v1_row(&w, &ids[0], None, &ids[0], "unread").await;
    v1_row(&w, &ids[1], None, &ids[1], "read").await;
    v1_row(&w, &ids[2], None, &ids[2], "acked").await;
    v1_row(&w, &ids[3], Some(&ids[2]), &ids[2], "unread").await;
    for _ in 0..2 {
        assay_mail::schema::migrate_sqlite(&w.pool).await.unwrap();
    }
    let states: Vec<(String, String)> =
        sqlx::query_as("SELECT id, state FROM mail.tasks ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        states,
        [
            (ids[0].clone(), "submitted".to_string()),
            (ids[1].clone(), "working".to_string()),
            (ids[2].clone(), "completed".to_string()),
        ],
        "one task per root, state from its delivery; replies open none"
    );
    let parts: Vec<(String, String, String)> =
        sqlx::query_as("SELECT message_id, text, media_type FROM mail.parts ORDER BY message_id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        parts.len(),
        4,
        "exactly one part per message, even after a rerun"
    );
    assert!(
        parts
            .iter()
            .all(|(_, t, m)| t == "v1 body" && m == "text/markdown")
    );
    let reply_task: String =
        sqlx::query_scalar("SELECT task_id FROM mail.message_refs WHERE message_id = ?")
            .bind(&ids[3])
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(reply_task, ids[2], "a reply belongs to its root's task");
    let stored = w.mail.store.get_message(&ids[3]).await.unwrap().unwrap();
    assert_eq!(stored.task.id, ids[2]);
    assert_eq!(stored.parts[0].text.as_deref(), Some("v1 body"));
}

#[tokio::test]
async fn a_send_naming_a_blob_that_is_not_ready_or_not_the_senders_stores_nothing() {
    let w = World::new().await;
    let m = message(
        "did:web:neutronid.ai:usr_a:paul00000001",
        "did:web:neutronid.ai:usr_a:ada000000002",
        None,
    );
    let mut part = assay_mail::parts::Part::text("see file", "text/plain");
    part.blob_id = Some(new_ulid());
    let out = w
        .mail
        .store
        .insert_message(&m, &[part], None, &Default::default())
        .await
        .unwrap();
    assert!(matches!(out, InsertOutcome::UnknownBlob));
    assert!(w.mail.store.get_message(&m.id).await.unwrap().is_none());
}

#[tokio::test]
async fn the_first_marker_claim_wins() {
    let w = World::new().await;
    let s = &w.mail.store;
    assert_eq!(
        s.claim_marker("p", "pending:a", 1.0).await.unwrap(),
        "pending:a"
    );
    assert_eq!(
        s.claim_marker("p", "pending:b", 2.0).await.unwrap(),
        "pending:a"
    );
    s.put_marker("p", "a", 3.0).await.unwrap();
    assert_eq!(s.claim_marker("p", "pending:c", 4.0).await.unwrap(), "a");
}

#[tokio::test]
async fn confirming_a_marker_never_replaces_a_newer_one() {
    let w = World::new().await;
    let s = &w.mail.store;
    assert!(!s.confirm_marker("p", "a", 1.0).await.unwrap(), "no row");
    s.put_marker("p", "pending:a", 1.0).await.unwrap();
    assert!(s.confirm_marker("p", "a", 2.0).await.unwrap());
    assert!(s.confirm_marker("p", "a", 3.0).await.unwrap(), "idempotent");
    s.put_marker("p", "pending:b", 4.0).await.unwrap();
    assert!(!s.confirm_marker("p", "a", 5.0).await.unwrap());
    assert_eq!(s.marker("p").await.unwrap().as_deref(), Some("pending:b"));
}

#[macro_use]
#[path = "common/did_domain.rs"]
mod did_domain;

#[tokio::test]
async fn stored_dids_move_to_the_new_domain_and_the_owner_keeps_their_org() {
    let w = World::new().await;
    assert_dids_move!(w.pool.clone(), |pool: sqlx::SqlitePool| async move {
        assay_auth::schema::migrate_sqlite(&pool)
            .await
            .expect("auth migrate");
        assay_mail::schema::migrate_sqlite(&pool)
            .await
            .expect("mail migrate");
    });
    let agent = w
        .auth
        .agent_identity
        .as_ref()
        .expect("identity store")
        .get_instance_by_did("did:web:neutronid.ai:usr_o:bot")
        .await
        .expect("lookup")
        .expect("the agent answers to its new DID");
    assert_eq!(agent.id, "ai_o");
}
