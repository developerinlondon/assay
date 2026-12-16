//! Store-level rules, against SQLite.

mod common;

use assay_mail::ids::{new_ulid, now_secs};
use assay_mail::types::{InboxCursor, InsertOutcome, Message, RateLimit};
use common::World;

fn message(sender: &str, recipient: &str, key: Option<&str>) -> Message {
    let id = new_ulid();
    Message {
        thread_id: id.clone(),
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
    assert_eq!(versions, [1]);
}

#[tokio::test]
async fn a_reused_idempotency_key_stores_one_row_and_returns_the_original() {
    let w = World::new().await;
    let first = message("did:s", "did:r", Some("k"));
    let second = message("did:s", "did:r", Some("k"));
    assert!(matches!(
        w.mail.store.insert_message(&first, None).await.unwrap(),
        InsertOutcome::Created
    ));
    match w.mail.store.insert_message(&second, None).await.unwrap() {
        InsertOutcome::Duplicate(prior) => assert_eq!(prior.message.id, first.id),
        InsertOutcome::Created | InsertOutcome::RateLimited => {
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
            w.mail.store.insert_message(m, None).await.unwrap(),
            InsertOutcome::Created
        ));
    }
}

#[tokio::test]
async fn read_and_ack_transitions_report_whether_they_moved() {
    let w = World::new().await;
    let m = message("did:s", "did:r", None);
    w.mail.store.insert_message(&m, None).await.unwrap();
    let store = &w.mail.store;
    assert!(store.mark_read(&m.id, "did:r", 1.0).await.unwrap());
    assert!(
        !store.mark_read(&m.id, "did:r", 2.0).await.unwrap(),
        "already read"
    );
    assert!(
        !store.mark_read(&m.id, "did:other", 2.0).await.unwrap(),
        "wrong recipient"
    );
    assert!(store.ack(&m.id, "did:r", 3.0).await.unwrap());
    assert!(!store.ack(&m.id, "did:r", 4.0).await.unwrap());
    let got = store.get_message(&m.id).await.unwrap().unwrap();
    assert_eq!(got.delivery.state, "acked");
    assert_eq!(got.delivery.read_at, Some(1.0));
    assert_eq!(got.delivery.acked_at, Some(3.0));
}

#[tokio::test]
async fn acking_an_unread_message_also_marks_it_read() {
    let w = World::new().await;
    let m = message("did:s", "did:r", None);
    w.mail.store.insert_message(&m, None).await.unwrap();
    w.mail.store.ack(&m.id, "did:r", 5.0).await.unwrap();
    let got = w.mail.store.get_message(&m.id).await.unwrap().unwrap();
    assert_eq!(got.delivery.read_at, Some(5.0));
}

#[tokio::test]
async fn inbox_cursor_resumes_after_the_given_row() {
    let w = World::new().await;
    let msgs: Vec<Message> = (0..3).map(|_| message("did:s", "did:r", None)).collect();
    for m in &msgs {
        w.mail.store.insert_message(m, None).await.unwrap();
    }
    let cursor = InboxCursor {
        rank: 0,
        id: msgs[2].id.clone(),
    };
    let rest = w
        .mail
        .store
        .inbox("did:r", Some(&cursor), 10, now_secs())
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
            w.mail.store.insert_message(&m, rate).await.unwrap(),
            InsertOutcome::Created
        ));
    }
    let over = message("did:s", "did:r", None);
    assert!(matches!(
        w.mail.store.insert_message(&over, rate).await.unwrap(),
        InsertOutcome::RateLimited
    ));
    assert!(w.mail.store.get_message(&over.id).await.unwrap().is_none());
    let other = message("did:s", "did:other", None);
    assert!(matches!(
        w.mail.store.insert_message(&other, rate).await.unwrap(),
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
        w.mail.store.insert_message(m, None).await.unwrap();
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
