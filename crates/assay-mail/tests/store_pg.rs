//! Postgres store, against the server `TEST_DATABASE_URL` names (skipped when
//! unset, like the other `_pg` tests; CI does not run them).

use assay_domain::engine::PgEngineSchema;
use assay_mail::ids::{new_ulid, now_secs};
use assay_mail::store::{MailStore, PostgresMailStore};
use assay_mail::types::{AuditEntry, InboxCursor, InsertOutcome, Message, RateLimit};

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
        kind: "task".into(),
        subject: "s".into(),
        body: "hi".into(),
        body_format: "text".into(),
        idempotency_key: key.map(str::to_string),
        hop_count: 2,
        expires_at: Some(now_secs() + 60.0),
        created_at: now_secs(),
    }
}

#[tokio::test]
async fn postgres_store_covers_the_whole_trait_pg() {
    let Ok(admin_url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("TEST_DATABASE_URL unset; skipping");
        return;
    };
    let name = format!(
        "assay_test_mail_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = sqlx::PgPool::connect(&admin_url).await.expect("admin");
    sqlx::query(&format!(r#"CREATE DATABASE "{name}""#))
        .execute(&admin)
        .await
        .expect("create scratch db");
    let base = admin_url.split('?').next().unwrap();
    let url = format!("{}/{name}", &base[..base.rfind('/').unwrap()]);
    let pool = sqlx::PgPool::connect(&url).await.expect("scratch pool");

    PgEngineSchema::new(pool.clone())
        .migrate()
        .await
        .expect("engine schema");
    assay_mail::schema::migrate_postgres(&pool)
        .await
        .expect("mail schema");
    assay_mail::schema::migrate_postgres(&pool)
        .await
        .expect("mail schema is idempotent");

    let store = PostgresMailStore::new(pool.clone());
    let first = message("did:s", "did:r", Some("k"));
    let second = message("did:s", "did:r", Some("k"));
    assert!(matches!(
        store.insert_message(&first, None).await.unwrap(),
        InsertOutcome::Created
    ));
    match store.insert_message(&second, None).await.unwrap() {
        InsertOutcome::Duplicate(prior) => assert_eq!(prior.message, first),
        InsertOutcome::Created | InsertOutcome::RateLimited => {
            panic!("a reused idempotency key must not create")
        }
    }
    let unread = message("did:s", "did:r", None);
    store.insert_message(&unread, None).await.unwrap();

    assert!(store.mark_read(&first.id, "did:r", 1.0).await.unwrap());
    assert!(!store.mark_read(&first.id, "did:r", 2.0).await.unwrap());
    let page = store.inbox("did:r", None, 10, now_secs()).await.unwrap();
    let order: Vec<&str> = page.iter().map(|s| s.message.id.as_str()).collect();
    assert_eq!(
        order,
        [unread.id.as_str(), first.id.as_str()],
        "unread first"
    );
    let cursor = InboxCursor {
        rank: 0,
        id: unread.id.clone(),
    };
    let rest = store
        .inbox("did:r", Some(&cursor), 10, now_secs())
        .await
        .unwrap();
    assert_eq!(rest.len(), 1);

    assert!(store.ack(&unread.id, "did:r", 3.0).await.unwrap());
    let got = store.get_message(&unread.id).await.unwrap().unwrap();
    assert_eq!(
        (got.delivery.state.as_str(), got.delivery.read_at),
        ("acked", Some(3.0))
    );
    assert_eq!(
        store
            .thread(&first.thread_id, "did:s", now_secs())
            .await
            .unwrap()
            .len(),
        1
    );
    let limited = store
        .insert_message(
            &message("did:s", "did:r", None),
            Some(RateLimit { since: 0.0, max: 2 }),
        )
        .await
        .unwrap();
    assert!(matches!(limited, InsertOutcome::RateLimited));
    for _ in 0..3 {
        store
            .audit_denied("did:s", "did:x", 100.0, 60)
            .await
            .unwrap();
    }
    let (rows, count): (i64, i32) =
        sqlx::query_as("SELECT COUNT(*), MAX(count) FROM mail.audit WHERE action = 'send_denied'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (rows, count),
        (1, 3),
        "denials collapse into one counted row"
    );
    let stats = store.purge(now_secs() + 1000.0, 0, 0).await.unwrap();
    assert_eq!(stats.messages, 2);
    assert!(stats.audit >= 1);
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail.deliveries")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "deliveries go with their messages");
    store
        .audit(&AuditEntry {
            actor_did: "did:s",
            action: "send_denied",
            message_id: None,
            detail: serde_json::json!({"k": 1}),
        })
        .await
        .unwrap();

    pool.close().await;
    sqlx::query(&format!(r#"DROP DATABASE "{name}" WITH (FORCE)"#))
        .execute(&admin)
        .await
        .expect("drop scratch db");
}
