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
        task_id: id.clone(),
        message_ref: id.clone(),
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

/// A scratch database on the `TEST_DATABASE_URL` server.
struct Scratch {
    pool: sqlx::PgPool,
    admin: sqlx::PgPool,
    name: String,
}

impl Scratch {
    async fn drop_db(self) {
        self.pool.close().await;
        sqlx::query(&format!(r#"DROP DATABASE "{}" WITH (FORCE)"#, self.name))
            .execute(&self.admin)
            .await
            .expect("drop scratch db");
    }
}

/// `None` (skip) when `TEST_DATABASE_URL` is unset.
async fn scratch_pool() -> Option<Scratch> {
    let Ok(admin_url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("TEST_DATABASE_URL unset; skipping");
        return None;
    };
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = format!(
        "assay_test_mail_{}_{}_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let admin = sqlx::PgPool::connect(&admin_url).await.expect("admin");
    sqlx::query(&format!(r#"CREATE DATABASE "{name}""#))
        .execute(&admin)
        .await
        .expect("create scratch db");
    let base = admin_url.split('?').next().unwrap();
    let url = format!("{}/{name}", &base[..base.rfind('/').unwrap()]);
    let pool = sqlx::PgPool::connect(&url).await.expect("scratch pool");
    Some(Scratch { pool, admin, name })
}

#[tokio::test]
async fn postgres_store_covers_the_whole_trait_pg() {
    let Some(scratch) = scratch_pool().await else {
        return;
    };
    let pool = scratch.pool.clone();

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
        store
            .insert_message(&first, &[], None, &Default::default())
            .await
            .unwrap(),
        InsertOutcome::Created
    ));
    match store
        .insert_message(&second, &[], None, &Default::default())
        .await
        .unwrap()
    {
        InsertOutcome::Duplicate(prior) => assert_eq!(prior.message, first),
        InsertOutcome::Created | InsertOutcome::RateLimited | InsertOutcome::UnknownBlob => {
            panic!("a reused idempotency key must not create")
        }
    }
    let unread = message("did:s", "did:r", None);
    store
        .insert_message(&unread, &[], None, &Default::default())
        .await
        .unwrap();

    assert!(
        store
            .mark_read(&first.id, "did:r", 1.0, None)
            .await
            .unwrap()
    );
    assert!(
        !store
            .mark_read(&first.id, "did:r", 2.0, None)
            .await
            .unwrap()
    );
    let page = store
        .inbox(
            "did:r",
            None,
            10,
            now_secs(),
            assay_mail::types::View::Agent,
        )
        .await
        .unwrap();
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
        .inbox(
            "did:r",
            Some(&cursor),
            10,
            now_secs(),
            assay_mail::types::View::Agent,
        )
        .await
        .unwrap();
    assert_eq!(rest.len(), 1);

    assert!(store.ack(&unread.id, "did:r", 3.0, None).await.unwrap());
    let got = store.get_message(&unread.id).await.unwrap().unwrap();
    assert_eq!(
        (got.delivery.state.as_str(), got.delivery.read_at),
        ("acked", Some(3.0))
    );
    assert_eq!(
        store
            .thread(
                &first.thread_id,
                "did:s",
                now_secs(),
                assay_mail::types::View::Agent
            )
            .await
            .unwrap()
            .len(),
        1
    );
    let limited = store
        .insert_message(
            &message("did:s", "did:r", None),
            &[],
            Some(RateLimit { since: 0.0, max: 2 }),
            &Default::default(),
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

    scratch.drop_db().await;
}

#[tokio::test]
async fn postgres_v2_tasks_parts_outbox_and_blobs_pg() {
    use assay_mail::parts::Part;
    use assay_mail::store::{
        Blob, BlobInsert, BlobOutcome, BlobStore, Endpoint, JobResult, OutboxStore, PushConfig,
        TaskQuery, TaskUpdate,
    };
    let Some(scratch) = scratch_pool().await else {
        return;
    };
    let pool = scratch.pool.clone();
    PgEngineSchema::new(pool.clone())
        .migrate()
        .await
        .expect("engine schema");
    assay_mail::schema::migrate_postgres(&pool)
        .await
        .expect("mail schema");
    let store = PostgresMailStore::new(pool.clone());
    let now = now_secs();

    store
        .put_endpoint(&Endpoint {
            id: new_ulid(),
            did: "did:r".into(),
            tenant_id: "usr_a".into(),
            kind: "webhook".into(),
            url: "https://example.com/hook".into(),
            secret_enc: "sealed".into(),
            auth_scheme: Some("Bearer".into()),
            auth_enc: Some("sealed".into()),
            created_by: "did:r".into(),
            created_at: now,
            updated_at: now,
            last_ok_at: None,
            last_error_at: None,
            last_error: None,
            ce_mode: "structured".into(),
        })
        .await
        .unwrap();
    let root = message("did:s", "did:r", None);
    let mut raw = Part::text("x", "text/plain");
    raw.kind = "raw".into();
    raw.text = None;
    raw.raw = Some(vec![0, 1, 2]);
    raw.size_bytes = 3;
    let parts = [Part::text("hello", "text/markdown"), raw];
    assert!(matches!(
        store
            .insert_message(&root, &parts, None, &TaskUpdate::default())
            .await
            .unwrap(),
        InsertOutcome::Created
    ));
    let got = store.get_message(&root.id).await.unwrap().unwrap();
    assert_eq!(got.parts.len(), 2);
    assert_eq!(got.parts[1].raw.as_deref(), Some(&[0u8, 1, 2][..]));
    assert_eq!(
        (
            got.summary.count,
            got.summary.files,
            got.summary.total_bytes
        ),
        (2, 1, 8)
    );
    assert_eq!(got.task.state, "submitted");

    store
        .create_push_config(&PushConfig {
            id: new_ulid(),
            task_id: root.id.clone(),
            owner_did: "did:s".into(),
            url: "https://example.com/push".into(),
            token_enc: None,
            auth_scheme: None,
            auth_enc: None,
            secret_enc: "sealed".into(),
            created_at: now,
        })
        .await
        .unwrap();
    assert!(
        store
            .mark_read(&root.id, "did:r", now, Some(&root.id))
            .await
            .unwrap()
    );
    let mut reply = message("did:r", "did:s", None);
    reply.thread_id = root.thread_id.clone();
    reply.task_id = root.id.clone();
    reply.in_reply_to = Some(root.id.clone());
    let update = TaskUpdate {
        state: Some("input_required".into()),
        status_message: Some(reply.id.clone()),
        reason: None,
    };
    store
        .insert_message(&reply, &[], None, &update)
        .await
        .unwrap();
    let task = store.get_task(&root.id).await.unwrap().unwrap();
    assert_eq!(task.state, "input_required");
    assert_eq!(task.status_message.as_deref(), Some(reply.id.as_str()));
    assert_eq!(
        store.thread_hop(&root.thread_id, now).await.unwrap(),
        Some(2)
    );
    assert_eq!(store.task_messages(&root.id, now).await.unwrap().len(), 2);
    let listed = store
        .list_tasks(&TaskQuery {
            participant: "did:s",
            sent_to: Some("did:r"),
            context_id: None,
            state: Some("input_required"),
            before: None,
            limit: 10,
            now,
        })
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert!(
        store
            .ack(
                &root.id,
                "did:r",
                now,
                Some((&root.id, "rejected", Some("no")))
            )
            .await
            .unwrap()
    );
    assert_eq!(
        store.get_task(&root.id).await.unwrap().unwrap().state,
        "rejected"
    );
    assert!(!store.cancel_task(&root.id, now).await.unwrap());

    let jobs = store.claim_due(now + 1.0, 60.0, 10).await.unwrap();
    assert_eq!(jobs.len(), 2, "one doorbell, one re-armed push");
    assert!(
        store
            .claim_due(now + 1.0, 60.0, 10)
            .await
            .unwrap()
            .is_empty(),
        "claimed jobs are locked"
    );
    for job in &jobs {
        store
            .finish_job(job, &JobResult::Delivered { status: 200 }, now)
            .await
            .unwrap();
    }
    let states: Vec<String> = sqlx::query_scalar("SELECT state FROM mail.delivery_jobs")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(states.iter().all(|s| s == "delivered"), "{states:?}");

    let blob = Blob {
        id: new_ulid(),
        tenant_id: "usr_a".into(),
        uploader_did: "did:s".into(),
        sha256: "ab".into(),
        size_bytes: 4,
        media_type: "text/plain".into(),
        filename: None,
        created_at: now,
        storage: "db".into(),
        object_key: None,
        content: None,
    };
    let ins = BlobInsert {
        blob: &blob,
        content: b"abcd",
        expires_at: now - 1.0,
        tenant_quota: 10,
        default_cap: None,
        db_quota: 10,
    };
    assert!(matches!(
        store.insert_blob(&ins).await.unwrap(),
        BlobOutcome::Created
    ));
    assert!(matches!(
        store.insert_blob(&ins).await.unwrap(),
        BlobOutcome::Existing(_)
    ));
    let fetched = store.get_blob(&blob.id, true).await.unwrap().unwrap();
    assert_eq!(fetched.content.as_deref(), Some(&b"abcd"[..]));
    let stats = store.purge(now + 1000.0, 0, 0).await.unwrap();
    assert_eq!((stats.messages, stats.blobs), (2, 1));
    scratch.drop_db().await;
}

#[tokio::test]
async fn concurrent_uploads_and_push_configs_respect_quota_cap_and_identity_pg() {
    use assay_mail::store::{Blob, BlobInsert, BlobOutcome, BlobStore, OutboxStore, PushConfig};
    let Some(scratch) = scratch_pool().await else {
        return;
    };
    let pool = scratch.pool.clone();
    PgEngineSchema::new(pool.clone())
        .migrate()
        .await
        .expect("engine schema");
    assay_mail::schema::migrate_postgres(&pool)
        .await
        .expect("mail schema");
    let store = std::sync::Arc::new(PostgresMailStore::new(pool.clone()));
    let now = now_secs();
    let blob = |sha: &str| Blob {
        id: new_ulid(),
        tenant_id: "usr_a".into(),
        uploader_did: "did:s".into(),
        sha256: sha.into(),
        size_bytes: 4,
        media_type: "text/plain".into(),
        filename: None,
        created_at: now,
        storage: "db".into(),
        object_key: None,
        content: None,
    };

    let distinct = (0..8).map(|i| {
        let store = store.clone();
        let b = blob(&format!("sha{i}"));
        tokio::spawn(async move {
            let ins = BlobInsert {
                blob: &b,
                content: b"abcd",
                expires_at: now + 60.0,
                tenant_quota: 10,
                default_cap: None,
                db_quota: 10,
            };
            matches!(store.insert_blob(&ins).await.unwrap(), BlobOutcome::Created)
        })
    });
    let created = futures_util::future::join_all(distinct)
        .await
        .into_iter()
        .filter(|r| *r.as_ref().unwrap())
        .count();
    assert_eq!(created, 2, "a 10-byte quota holds exactly two 4-byte files");

    let same = (0..8).map(|_| {
        let store = store.clone();
        let b = blob("same-bytes");
        tokio::spawn(async move {
            let ins = BlobInsert {
                blob: &b,
                content: b"abcd",
                expires_at: now + 60.0,
                tenant_quota: 1 << 20,
                default_cap: None,
                db_quota: 1 << 20,
            };
            match store.insert_blob(&ins).await.unwrap() {
                BlobOutcome::Created => b.id.clone(),
                BlobOutcome::Existing(prior) => prior.id,
                BlobOutcome::OverQuota | BlobOutcome::OverAgentCap(_) => panic!("quota"),
            }
        })
    });
    let ids: Vec<String> = futures_util::future::join_all(same)
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert!(
        ids.iter().all(|id| *id == ids[0]),
        "every caller gets the one stored id: {ids:?}"
    );
    assert!(
        store.get_blob(&ids[0], false).await.unwrap().is_some(),
        "and it exists"
    );

    let root = message("did:s", "did:r", None);
    store
        .insert_message(&root, &[], None, &Default::default())
        .await
        .unwrap();
    let configs = (0..8).map(|_| {
        let store = store.clone();
        let task_id = root.id.clone();
        tokio::spawn(async move {
            store
                .create_push_config(&PushConfig {
                    id: new_ulid(),
                    task_id,
                    owner_did: "did:s".into(),
                    url: "https://example.com/p".into(),
                    token_enc: None,
                    auth_scheme: None,
                    auth_enc: None,
                    secret_enc: "sealed".into(),
                    created_at: now,
                })
                .await
                .unwrap()
        })
    });
    let stored = futures_util::future::join_all(configs)
        .await
        .into_iter()
        .filter(|r| *r.as_ref().unwrap())
        .count();
    assert_eq!(stored, 4);
    scratch.drop_db().await;
}

/// Per-side deletes, the owner's archive view, the two-sided purge to a
/// stub, and a removed agent's side, on Postgres.
#[tokio::test]
async fn postgres_deletes_one_side_and_purges_to_a_stub_pg() {
    use assay_mail::store::DeleteScope;
    use assay_mail::types::View;
    let Some(scratch) = scratch_pool().await else {
        return;
    };
    let pool = scratch.pool.clone();
    PgEngineSchema::new(pool.clone())
        .migrate()
        .await
        .expect("engine schema");
    assay_mail::schema::migrate_postgres(&pool)
        .await
        .expect("mail schema");
    let store = PostgresMailStore::new(pool.clone());
    let m = Message {
        expires_at: None,
        ..message("did:s", "did:r", Some("k1"))
    };
    store
        .insert_message(&m, &[], None, &Default::default())
        .await
        .unwrap();
    let now = now_secs();

    let n = store
        .delete_messages(DeleteScope::Message(&m.id), "did:r", "agent", now)
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert!(
        store
            .inbox("did:r", None, 10, now, View::Agent)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .inbox("did:r", None, 10, now, View::Owner)
            .await
            .unwrap()
            .len(),
        1,
        "archived"
    );
    assert_eq!(
        store
            .thread(&m.thread_id, "did:s", now, View::Agent)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .delete_messages(DeleteScope::Message(&m.id), "did:r", "agent", now)
            .await
            .unwrap(),
        0,
        "already deleted on that side"
    );
    assert_eq!(
        store
            .purge(now + 30.0 * 86_400.0, 60, 86_400 * 365)
            .await
            .unwrap()
            .deleted,
        0
    );

    store.agent_removed("did:s", now).await.unwrap();
    assert!(
        store
            .thread(&m.thread_id, "did:s", now, View::Owner)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .purge(now + 120.0, 60, 86_400 * 365)
            .await
            .unwrap()
            .deleted,
        0,
        "the agent's own delete waits 7 days"
    );
    assert_eq!(
        store
            .purge(now + 8.0 * 86_400.0, 60, 86_400 * 365)
            .await
            .unwrap()
            .deleted,
        1
    );
    let stub = store
        .get_by_idempotency_key("did:s", "k1")
        .await
        .unwrap()
        .expect("stub");
    assert_eq!(stub.message.body, "");
    assert!(stub.deletion.purged_at.is_some());
    assert!(
        store
            .inbox("did:r", None, 10, now, View::Owner)
            .await
            .unwrap()
            .is_empty()
    );
    scratch.drop_db().await;
}

#[tokio::test]
async fn owner_console_queries_and_wake_routing_work_on_postgres() {
    use assay_mail::store::{
        DeliverySettings, Endpoint, Folder, InboxFilter, OutboxStore, OwnerStore,
    };

    let Some(scratch) = scratch_pool().await else {
        return;
    };
    let pool = scratch.pool.clone();
    PgEngineSchema::new(pool.clone())
        .migrate()
        .await
        .expect("engine schema");
    assay_mail::schema::migrate_postgres(&pool)
        .await
        .expect("mail schema");

    let store = PostgresMailStore::new(pool.clone());
    let now = now_secs();
    store
        .put_endpoint(&Endpoint {
            id: new_ulid(),
            did: "did:r".into(),
            tenant_id: "usr_a".into(),
            kind: "webhook".into(),
            url: "https://example.test/hook".into(),
            secret_enc: "sealed".into(),
            auth_scheme: None,
            auth_enc: None,
            created_by: "did:r".into(),
            created_at: now,
            updated_at: now,
            last_ok_at: None,
            last_error_at: None,
            last_error: None,
            ce_mode: "structured".into(),
        })
        .await
        .unwrap();
    store
        .put_delivery_settings(&DeliverySettings {
            did: "did:r".into(),
            tenant_id: "usr_a".into(),
            mode: "wake".into(),
            wake_command: Some("claude -p --resume".into()),
            wake_host: Some("lab".into()),
            wake_session: None,
            wake_batch_secs: 0,
            wake_timeout_secs: 600,
            wake_cross_tenant: false,
            label: Some("runner".into()),
            updated_by: "user:usr_a".into(),
            updated_at: now,
        })
        .await
        .unwrap();

    let own = message("did:s", "did:r", None);
    let mut foreign = message("did:x", "did:r", None);
    foreign.tenant_id = "usr_b".into();
    for m in [&own, &foreign] {
        store
            .insert_message(m, &[], None, &Default::default())
            .await
            .unwrap();
    }
    let jobs: Vec<(String,)> = sqlx::query_as("SELECT event FROM mail.delivery_jobs")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        jobs,
        [("wake.requested".to_string(),)],
        "the other tenant is held"
    );

    let filter = InboxFilter {
        tenant_id: "usr_a",
        folder: Folder::All,
        recipient_did: Some("did:r"),
        mode: Some("wake"),
        pattern: Some("%hi%".into()),
        before: None,
        limit: 10,
        now,
    };
    let rows = store.owner_inbox(&filter).await.unwrap();
    assert_eq!(rows.len(), 2);
    let held = rows.iter().find(|r| r.id == foreign.id).unwrap();
    assert!(held.held);
    assert_eq!(held.delivery_state, "waiting");
    let counts = store.owner_counts("usr_a", now).await.unwrap();
    assert_eq!((counts.all, counts.unread, counts.cross_tenant), (2, 2, 1));
    let contacts = store.contact_mail("did:r").await.unwrap();
    assert_eq!(
        contacts
            .iter()
            .find(|c| c.contact_did == "did:x")
            .unwrap()
            .waiting,
        1
    );

    store
        .set_contact_wake("usr_a", "did:r", "did:x", true, now)
        .await
        .unwrap();
    assert_eq!(
        store.contact_wake_flags("did:r").await.unwrap(),
        [("did:x".to_string(), true)]
    );
    assert_eq!(
        store.notifications_read_before("usr_a", "u").await.unwrap(),
        0.0
    );
    store
        .mark_notifications_read("usr_a", "u", 5.0)
        .await
        .unwrap();
    store
        .mark_notifications_read("usr_a", "u", 3.0)
        .await
        .unwrap();
    assert_eq!(
        store.notifications_read_before("usr_a", "u").await.unwrap(),
        5.0
    );
    assert!(
        store
            .endpoint_health("usr_a", 0.0)
            .await
            .unwrap()
            .iter()
            .all(|h| h.failures == 0)
    );
    assert!(store.last_reads("usr_a").await.unwrap().is_empty());
    assert_eq!(store.message_jobs(&own.id).await.unwrap().len(), 1);
    assert_eq!(
        store
            .tenant_thread_ids("usr_a", &own.thread_id, now)
            .await
            .unwrap(),
        std::slice::from_ref(&own.id)
    );
    assert_eq!(
        store.owner_unread_by_recipient("usr_a").await.unwrap(),
        [("did:r".to_string(), 2)]
    );

    scratch.drop_db().await;
}

#[macro_use]
#[path = "common/did_domain.rs"]
mod did_domain;

#[tokio::test]
async fn stored_dids_move_to_the_new_domain_and_the_owner_keeps_their_org_pg() {
    let Some(scratch) = scratch_pool().await else {
        return;
    };
    let pool = scratch.pool.clone();
    PgEngineSchema::new(pool.clone())
        .migrate()
        .await
        .expect("engine schema");
    assay_auth::schema::migrate_postgres(&pool)
        .await
        .expect("auth schema");
    assay_mail::schema::migrate_postgres(&pool)
        .await
        .expect("mail schema");
    assert_dids_move!(pool.clone(), |pool: sqlx::PgPool| async move {
        assay_auth::schema::migrate_postgres(&pool)
            .await
            .expect("auth migrate");
        assay_mail::schema::migrate_postgres(&pool)
            .await
            .expect("mail migrate");
    });
    drop(pool);
    scratch.drop_db().await;
}
