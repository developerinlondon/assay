//! The files tier's transactions on Postgres: reservations under
//! concurrency, the stale-approval compare-and-set, the tenant-scoped
//! request lookup, and delete against send. Skipped without
//! `TEST_DATABASE_URL`.

use std::sync::Arc;

use assay_domain::engine::PgEngineSchema;
use assay_mail::ids::{new_ulid, now_secs};
use assay_mail::parts::Part;
use assay_mail::store::file_sql::{FileDelete, Scope};
use assay_mail::store::files_sql::{Create, CreateLimits, Settle, Upload, day_window};
use assay_mail::store::usage_sql::{Approve, Charge, RequestCreate, StorageRequest};
use assay_mail::store::{
    Blob, BlobInsert, BlobOutcome, BlobStore, FileStore, MailStore, PostgresMailStore, SweepStore,
    UploadStore, UsageStore,
};
use assay_mail::types::{InsertOutcome, Message};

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

async fn store() -> Option<(Scratch, Arc<PostgresMailStore>)> {
    let scratch = scratch_pool().await?;
    PgEngineSchema::new(scratch.pool.clone())
        .migrate()
        .await
        .expect("engine schema");
    assay_mail::schema::migrate_postgres(&scratch.pool)
        .await
        .expect("mail schema");
    assay_mail::schema::migrate_postgres(&scratch.pool)
        .await
        .expect("mail schema is idempotent");
    let s = Arc::new(PostgresMailStore::new(scratch.pool.clone()));
    Some((scratch, s))
}

fn upload(tenant: &str, did: &str, size: i64) -> Upload {
    let now = now_secs();
    Upload {
        id: new_ulid(),
        tenant_id: tenant.into(),
        uploader_did: did.into(),
        state: "uploading".into(),
        size_bytes: size,
        sha256: "0".repeat(64),
        media_type: "video/mp4".into(),
        filename: None,
        part_size: size,
        part_count: 1,
        object_key: format!("p/o/{}", new_ulid()),
        s3_upload_id: new_ulid(),
        budget_window: day_window(now),
        created_at: now,
        updated_at: now,
        expires_at: now + 3600.0,
        last_listparts_at: now,
        error: None,
    }
}

async fn create(s: &PostgresMailStore, u: Upload, quota: i64, cap: Option<i64>) -> Create {
    let l = CreateLimits {
        charge: Charge {
            tenant_id: &u.tenant_id,
            did: &u.uploader_did,
            bytes: u.size_bytes,
            tenant_quota: quota,
            default_cap: cap,
            now: now_secs(),
        },
        max_open_agent: 1000,
        max_open_tenant: 1000,
        failed_verify_agent: 5,
        failed_verify_tenant: 20,
        upload_bytes_tenant_day: i64::MAX,
        dry_run: false,
    };
    s.create_upload(&u, &l).await.expect("create upload")
}

#[tokio::test]
async fn fifty_concurrent_reservations_fit_exactly_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    let capped = (0..50).map(|_| {
        let s = s.clone();
        tokio::spawn(async move { create(&s, upload("t1", "did:a", 10), 10_000, Some(30)).await })
    });
    let created = futures_util::future::join_all(capped)
        .await
        .into_iter()
        .filter(|r| matches!(r.as_ref().unwrap(), Create::Created))
        .count();
    assert_eq!(created, 3, "agent cap fits 3");
    let spread = (0..50).map(|i| {
        let s = s.clone();
        tokio::spawn(async move {
            create(&s, upload("t2", &format!("did:b{i}"), 100), 1000, None).await
        })
    });
    let created = futures_util::future::join_all(spread)
        .await
        .into_iter()
        .filter(|r| matches!(r.as_ref().unwrap(), Create::Created))
        .count();
    assert_eq!(created, 10, "tenant quota fits 10");
    let t = s.tenant_usage("t2").await.unwrap();
    assert_eq!((t.reserved_bytes, t.used()), (1000, 0));
    assert_eq!(
        s.recompute_usage("t2").await.unwrap(),
        0,
        "counters match the rows"
    );
    scratch.drop_db().await;
}

#[tokio::test]
async fn approvals_compare_the_cap_and_requests_stay_in_their_tenant_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    let req = |id: &str, did: &str| StorageRequest {
        id: id.into(),
        tenant_id: "t1".into(),
        did: did.into(),
        current_cap_bytes: None,
        requested_cap_bytes: 500,
        reason: "r".into(),
        state: "pending".into(),
        decided_by: None,
        decided_cap_bytes: None,
        decided_at: None,
        created_at: now_secs(),
    };
    assert!(matches!(
        s.create_request(&req("r1", "did:a"), 3).await.unwrap(),
        RequestCreate::Created
    ));
    assert!(matches!(
        s.create_request(&req("r2", "did:a"), 3).await.unwrap(),
        RequestCreate::PendingExists
    ));
    assert!(s.get_request("r1", "t2").await.unwrap().is_none());
    assert!(matches!(
        s.approve_request("r1", "t2", 400, "u", now_secs())
            .await
            .unwrap(),
        Approve::NotPending
    ));
    sqlx::query(
        "INSERT INTO mail.agent_file_usage (tenant_id, did, cap_bytes) VALUES ('t1', 'did:a', 50) \
        ON CONFLICT (tenant_id, did) DO UPDATE SET cap_bytes = 50",
    )
    .execute(&scratch.pool)
    .await
    .unwrap();
    assert!(matches!(
        s.approve_request("r1", "t1", 400, "u", now_secs())
            .await
            .unwrap(),
        Approve::Stale
    ));
    assert_eq!(
        s.agent_usage("t1", "did:a").await.unwrap().cap_bytes,
        Some(50)
    );
    assert_eq!(
        s.get_request("r1", "t1").await.unwrap().unwrap().state,
        "withdrawn"
    );
    scratch.drop_db().await;
}

#[tokio::test]
async fn deletes_and_sends_of_one_blob_serialize_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    let (a, b) = (
        "did:web:neutronid.ai:t1:aaaa00000001",
        "did:web:neutronid.ai:t1:bbbb00000002",
    );
    for round in 0..100u32 {
        let content = format!("race {round}").into_bytes();
        let blob = Blob {
            id: new_ulid(),
            tenant_id: "t1".into(),
            uploader_did: a.into(),
            sha256: format!("{round:064}"),
            size_bytes: content.len() as i64,
            media_type: "text/plain".into(),
            filename: None,
            created_at: now_secs(),
            storage: "db".into(),
            object_key: None,
            content: None,
        };
        let ins = BlobInsert {
            blob: &blob,
            content: &content,
            expires_at: now_secs() + 3600.0,
            tenant_quota: 1 << 30,
            default_cap: None,
            db_quota: 1 << 30,
        };
        assert!(matches!(
            s.insert_blob(&ins).await.unwrap(),
            BlobOutcome::Created
        ));
        let mut m = message(a, b, None);
        m.tenant_id = "t1".into();
        let mut part = Part::text("file", "text/plain");
        part.blob_id = Some(blob.id.clone());
        let (s1, s2) = (s.clone(), s.clone());
        let id = blob.id.clone();
        let send = tokio::spawn(async move {
            s1.insert_message(&m, &[part], None, &Default::default())
                .await
                .unwrap()
        });
        let del = tokio::spawn(async move {
            s2.delete_file(
                &id,
                Scope {
                    tenant_id: "t1",
                    uploader_did: Some(a),
                },
                false,
                now_secs(),
            )
            .await
            .unwrap()
        });
        let (sent, deleted) = (send.await.unwrap(), del.await.unwrap());
        let ok = matches!(
            (&sent, &deleted),
            (InsertOutcome::Created, FileDelete::InUse(_))
                | (InsertOutcome::UnknownBlob, FileDelete::Deleted { .. })
        );
        assert!(ok, "round {round}: {:?}", deleted);
    }
    scratch.drop_db().await;
}

#[tokio::test]
async fn an_upload_runs_its_whole_lifecycle_on_postgres_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    let u = upload("t1", "did:a", 10);
    assert_eq!(create(&s, u.clone(), 1000, None).await, Create::Created);
    assert!(s.get_upload(&u.id, "did:a").await.unwrap().is_some());
    assert!(s.get_upload(&u.id, "did:b").await.unwrap().is_none());
    assert_eq!(s.unfinished_uploads("did:a", 10).await.unwrap().len(), 1);
    assert!(s.unfinished_uploads("did:b", 10).await.unwrap().is_empty());
    assert_eq!(
        s.uploads_due_listparts(now_secs() + 1.0, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    s.touch_listparts(&u.id, now_secs()).await.unwrap();
    assert!(
        s.cas_upload(&u.id, "uploading", "completing", now_secs())
            .await
            .unwrap()
    );
    assert_eq!(
        s.open_uploads("completing", now_secs() + 1.0, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        s.to_verifying(&u.id, now_secs()).await.unwrap(),
        Settle::Moved
    );
    let claimed = s
        .claim_verify("w1", now_secs(), 600.0, 1)
        .await
        .unwrap()
        .expect("the job is claimed");
    assert_eq!(
        (claimed.upload.id.as_str(), claimed.attempts),
        (u.id.as_str(), 1)
    );
    s.renew_lease(&u.id, "w1", now_secs() + 600.0)
        .await
        .unwrap();
    assert!(
        s.claim_verify("w2", now_secs(), 600.0, 1)
            .await
            .unwrap()
            .is_none(),
        "leased"
    );
    s.verify_retry(&u.id, now_secs() - 1.0, "x", false)
        .await
        .unwrap();
    assert!(!s.is_stalled(&u.id).await.unwrap());
    assert_eq!(s.stalled_verifies().await.unwrap(), 0);
    assert_eq!(
        s.verifying_totals("t1", Some("did:a")).await.unwrap(),
        (1, 10)
    );
    assert_eq!(
        s.to_ready(&u.id, Some("video/mp4"), now_secs())
            .await
            .unwrap(),
        Settle::Moved
    );
    let a = s.agent_usage("t1", "did:a").await.unwrap();
    assert_eq!((a.usage.s3_bytes, a.usage.reserved_bytes), (10, 0));
    let listed = s
        .list_files(
            Scope {
                tenant_id: "t1",
                uploader_did: Some("did:a"),
            },
            None,
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(listed[0].backend, "s3");
    assert!(s.file_refs(&u.id, now_secs()).await.unwrap().is_empty());
    assert_eq!(
        s.live_keys(std::slice::from_ref(&u.object_key))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        s.live_upload_ids(std::slice::from_ref(&u.s3_upload_id))
            .await
            .unwrap()
            .is_empty()
    );
    let deleted = s
        .delete_file(
            &u.id,
            Scope {
                tenant_id: "t1",
                uploader_did: None,
            },
            false,
            now_secs(),
        )
        .await
        .unwrap();
    assert!(matches!(deleted, FileDelete::Deleted { .. }));
    let jobs = s.due_deletes(now_secs() + 1.0, 10).await.unwrap();
    assert_eq!(jobs.len(), 1);
    s.delete_retry(&jobs[0].id, now_secs() - 1.0).await.unwrap();
    assert_eq!(
        s.due_deletes(now_secs() + 1.0, 10).await.unwrap()[0].attempts,
        1
    );
    s.delete_done(&jobs[0].id).await.unwrap();
    assert_eq!(s.outbox_depth().await.unwrap(), 0);

    let failing = upload("t1", "did:a", 7);
    create(&s, failing.clone(), 1000, None).await;
    s.cas_upload(&failing.id, "uploading", "completing", now_secs())
        .await
        .unwrap();
    s.to_verifying(&failing.id, now_secs()).await.unwrap();
    assert!(
        s.fail_upload(&failing.id, "digest_mismatch", now_secs())
            .await
            .unwrap()
    );
    assert_eq!(
        s.rate_get("fv:a:did:a", day_window(now_secs()))
            .await
            .unwrap(),
        1
    );
    let aborted = upload("t1", "did:a", 5);
    create(&s, aborted.clone(), 1000, None).await;
    assert!(
        s.abort_upload(&aborted.id, "uploading", "client_abort", false, now_secs())
            .await
            .unwrap()
    );
    assert_eq!(s.rate_take("k", 0.0, 2, 2).await.unwrap(), Some(2));
    assert_eq!(s.rate_take("k", 0.0, 1, 2).await.unwrap(), None);
    assert_eq!(s.prune_rates(1.0).await.unwrap(), 1);
    s.put_marker("p", "m1", now_secs()).await.unwrap();
    assert_eq!(s.marker("p").await.unwrap().as_deref(), Some("m1"));
    s.put_marker("p", "pending:m2", now_secs()).await.unwrap();
    assert!(!s.confirm_marker("p", "m1", now_secs()).await.unwrap());
    assert!(s.confirm_marker("p", "m2", now_secs()).await.unwrap());
    assert!(s.confirm_marker("p", "m2", now_secs()).await.unwrap());
    assert_eq!(s.marker("p").await.unwrap().as_deref(), Some("m2"));
    assert_eq!(s.alert_level("t:t1").await.unwrap(), 0);
    s.set_alert_level("t:t1", 80, now_secs()).await.unwrap();
    assert_eq!(s.alert_level("t:t1").await.unwrap(), 80);
    assert!(s.usage_tenants().await.unwrap().contains(&"t1".to_string()));
    assert_eq!(
        s.recompute_usage("t1").await.unwrap(),
        0,
        "counters match the rows"
    );
    assert!(s.tenant_settings("t1").await.unwrap().quota_bytes.is_none());
    assert_eq!(s.agent_usages("t1", 10, 0).await.unwrap().len(), 1);
    s.fence_tenant("t1", now_secs()).await.unwrap();
    assert!(s.is_fenced("t1").await.unwrap());
    assert_eq!(
        create(&s, upload("t1", "did:a", 1), 1000, None).await,
        Create::Fenced
    );
    s.tenant_teardown("t1", now_secs()).await.unwrap();
    assert_eq!(s.tenant_usage("t1").await.unwrap().used(), 0);
    scratch.drop_db().await;
}

#[tokio::test]
async fn open_caps_and_the_upload_budget_hold_under_concurrency_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    let limited = |did: String, budget: i64, open: i64| {
        let s = s.clone();
        tokio::spawn(async move {
            let u = upload("t1", &did, 10);
            let l = CreateLimits {
                charge: Charge {
                    tenant_id: &u.tenant_id,
                    did: &u.uploader_did,
                    bytes: 10,
                    tenant_quota: i64::MAX / 4,
                    default_cap: None,
                    now: now_secs(),
                },
                max_open_agent: open,
                max_open_tenant: 1000,
                failed_verify_agent: 5,
                failed_verify_tenant: 20,
                upload_bytes_tenant_day: budget,
                dry_run: false,
            };
            s.create_upload(&u, &l).await.unwrap()
        })
    };
    let open: Vec<_> = (0..50)
        .map(|_| limited("did:open".into(), i64::MAX, 4))
        .collect();
    let n = futures_util::future::join_all(open)
        .await
        .into_iter()
        .filter(|r| matches!(r.as_ref().unwrap(), Create::Created))
        .count();
    assert_eq!(n, 4, "at most 4 open uploads per agent");
    let budget: Vec<_> = (0..50)
        .map(|i| limited(format!("did:b{i}"), 40 + 4 * 10, 1000))
        .collect();
    let n = futures_util::future::join_all(budget)
        .await
        .into_iter()
        .filter(|r| matches!(r.as_ref().unwrap(), Create::Created))
        .count();
    assert_eq!(
        n, 4,
        "the daily byte budget (80, 40 already used) admits 4 more"
    );
    scratch.drop_db().await;
}

#[tokio::test]
async fn purge_never_leaves_a_message_without_its_blob_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    let (a, b) = (
        "did:web:neutronid.ai:t1:aaaa00000001",
        "did:web:neutronid.ai:t1:bbbb00000002",
    );
    for round in 0..50u32 {
        let content = format!("purge race {round}").into_bytes();
        let blob = Blob {
            id: new_ulid(),
            tenant_id: "t1".into(),
            uploader_did: a.into(),
            sha256: format!("{:064}", round + 1000),
            size_bytes: content.len() as i64,
            media_type: "text/plain".into(),
            filename: None,
            created_at: now_secs(),
            storage: "db".into(),
            object_key: None,
            content: None,
        };
        let ins = BlobInsert {
            blob: &blob,
            content: &content,
            expires_at: now_secs() - 1.0,
            tenant_quota: 1 << 30,
            default_cap: None,
            db_quota: 1 << 30,
        };
        assert!(matches!(
            s.insert_blob(&ins).await.unwrap(),
            BlobOutcome::Created
        ));
        let mut m = message(a, b, None);
        m.tenant_id = "t1".into();
        let mut part = Part::text("file", "text/plain");
        part.blob_id = Some(blob.id.clone());
        let (s1, s2) = (s.clone(), s.clone());
        let send = tokio::spawn(async move {
            s1.insert_message(&m, &[part], None, &Default::default())
                .await
                .unwrap()
        });
        let purge =
            tokio::spawn(async move { s2.purge(now_secs(), 86_400, 86_400).await.unwrap() });
        let (sent, _) = (send.await.unwrap(), purge.await.unwrap());
        if matches!(sent, InsertOutcome::Created) {
            assert!(
                s.get_blob(&blob.id, false).await.unwrap().is_some(),
                "round {round}: a sent blob was purged"
            );
        }
    }
    assert_eq!(
        s.recompute_usage("t1").await.unwrap(),
        0,
        "counters match the rows"
    );
    scratch.drop_db().await;
}

/// Teardown's exclusive hold on the tenant's usage lock, from another
/// session.
async fn teardown_hold(
    pool: &sqlx::PgPool,
    tenant: &str,
) -> sqlx::pool::PoolConnection<sqlx::Postgres> {
    let mut c = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(hashtext($1))")
        .bind(format!("files-usage:{tenant}"))
        .execute(&mut *c)
        .await
        .unwrap();
    c
}

async fn teardown_release(mut c: sqlx::pool::PoolConnection<sqlx::Postgres>, tenant: &str) {
    sqlx::query("SELECT pg_advisory_unlock(hashtext($1))")
        .bind(format!("files-usage:{tenant}"))
        .execute(&mut *c)
        .await
        .unwrap();
}

/// `op` must queue behind teardown's lock, then finish once it is released:
/// the usage lock comes before any row lock.
async fn waits_for_teardown<T: Send + 'static>(
    pool: &sqlx::PgPool,
    tenant: &str,
    op: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    let held = teardown_hold(pool, tenant).await;
    let task = tokio::spawn(op);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(!task.is_finished(), "ran without the tenant's usage lock");
    teardown_release(held, tenant).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), task)
        .await
        .expect("finishes after the release")
        .unwrap()
}

async fn verifying(s: &PostgresMailStore, tenant: &str) -> Upload {
    let u = upload(tenant, "did:a", 10);
    assert_eq!(create(s, u.clone(), 1000, None).await, Create::Created);
    assert!(
        s.cas_upload(&u.id, "uploading", "completing", now_secs())
            .await
            .unwrap()
    );
    assert_eq!(
        s.to_verifying(&u.id, now_secs()).await.unwrap(),
        Settle::Moved
    );
    u
}

#[tokio::test]
async fn upload_transitions_take_the_usage_lock_before_the_row_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    let pool = scratch.pool.clone();

    let u = upload("tl", "did:a", 10);
    assert_eq!(create(&s, u.clone(), 1000, None).await, Create::Created);
    let st = s.clone();
    let id = u.id.clone();
    let aborted = waits_for_teardown(&pool, "tl", async move {
        st.abort_upload(&id, "uploading", "client_abort", false, now_secs())
            .await
            .unwrap()
    })
    .await;
    assert!(aborted);

    let u = upload("tl", "did:a", 10);
    assert_eq!(create(&s, u.clone(), 1000, None).await, Create::Created);
    assert!(
        s.cas_upload(&u.id, "uploading", "completing", now_secs())
            .await
            .unwrap()
    );
    let st = s.clone();
    let id = u.id.clone();
    let moved = waits_for_teardown(&pool, "tl", async move {
        st.to_verifying(&id, now_secs()).await.unwrap()
    })
    .await;
    assert_eq!(moved, Settle::Moved);

    let st = s.clone();
    let id = u.id.clone();
    let failed = waits_for_teardown(&pool, "tl", async move {
        st.fail_upload(&id, "digest_mismatch", now_secs())
            .await
            .unwrap()
    })
    .await;
    assert!(failed);
    scratch.drop_db().await;
}

#[tokio::test]
async fn purge_takes_each_tenants_usage_lock_before_the_blob_rows_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    let u = verifying(&s, "tp").await;
    assert_eq!(
        s.to_ready(&u.id, Some("video/mp4"), now_secs())
            .await
            .unwrap(),
        Settle::Moved
    );
    sqlx::query("UPDATE mail.blobs SET expires_at = 0 WHERE id = $1")
        .bind(&u.id)
        .execute(&scratch.pool)
        .await
        .unwrap();
    let st = s.clone();
    let stats = waits_for_teardown(&scratch.pool, "tp", async move {
        st.purge(now_secs(), 0, 86_400).await.unwrap()
    })
    .await;
    assert_eq!(stats.blobs, 1);
    scratch.drop_db().await;
}

/// An expired DB blob of `tenant`, with no parts yet.
async fn expired_blob(s: &PostgresMailStore, tenant: &str, seed: u32) -> String {
    let content = format!("expiring {seed}").into_bytes();
    let blob = Blob {
        id: new_ulid(),
        tenant_id: tenant.into(),
        uploader_did: format!("did:web:neutronid.ai:{tenant}:aaaa00000001"),
        sha256: format!("{seed:064}"),
        size_bytes: content.len() as i64,
        media_type: "text/plain".into(),
        filename: None,
        created_at: now_secs(),
        storage: "db".into(),
        object_key: None,
        content: None,
    };
    let ins = BlobInsert {
        blob: &blob,
        content: &content,
        expires_at: now_secs() - 1.0,
        tenant_quota: 1 << 30,
        default_cap: None,
        db_quota: 1 << 30,
    };
    assert!(matches!(
        s.insert_blob(&ins).await.unwrap(),
        BlobOutcome::Created
    ));
    blob.id
}

/// An expired blob referenced by an expired message's part.
async fn expired_blob_with_part(
    s: &PostgresMailStore,
    pool: &sqlx::PgPool,
    tenant: &str,
) -> String {
    let id = expired_blob(s, tenant, 7).await;
    let mut m = message(
        &format!("did:web:neutronid.ai:{tenant}:aaaa00000001"),
        &format!("did:web:neutronid.ai:{tenant}:bbbb00000002"),
        None,
    );
    m.tenant_id = tenant.into();
    m.recipient_tenant_id = tenant.into();
    let mut part = Part::text("file", "text/plain");
    part.blob_id = Some(id.clone());
    assert!(matches!(
        s.insert_message(&m, &[part], None, &Default::default())
            .await
            .unwrap(),
        InsertOutcome::Created
    ));
    sqlx::query("UPDATE mail.messages SET expires_at = $1 WHERE id = $2")
        .bind(now_secs() - 10.0)
        .bind(&m.id)
        .execute(pool)
        .await
        .unwrap();
    id
}

/// `holder` holds what teardown or a forced delete holds; purge starts and
/// blocks; then `holder` updates the blob's parts, as both do. Neither side
/// may deadlock.
async fn purge_against(
    s: &Arc<PostgresMailStore>,
    mut holder: sqlx::Transaction<'static, sqlx::Postgres>,
    blob_id: &str,
) {
    let st = s.clone();
    let purge = tokio::spawn(async move { st.purge(now_secs(), 0, 86_400).await });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    sqlx::query("UPDATE mail.parts SET blob_id = NULL WHERE blob_id = $1")
        .bind(blob_id)
        .execute(&mut *holder)
        .await
        .expect("the parts update runs without a deadlock");
    holder.commit().await.unwrap();
    let stats = tokio::time::timeout(std::time::Duration::from_secs(10), purge)
        .await
        .expect("purge finishes")
        .unwrap()
        .expect("purge without a deadlock");
    assert_eq!((stats.messages, stats.blobs), (1, 1));
}

#[tokio::test]
async fn purge_with_expired_parts_does_not_deadlock_teardown_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    let id = expired_blob_with_part(&s, &scratch.pool, "td").await;
    let mut teardown = scratch.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind("files-usage:td")
        .execute(&mut *teardown)
        .await
        .unwrap();
    purge_against(&s, teardown, &id).await;
    scratch.drop_db().await;
}

#[tokio::test]
async fn purge_with_expired_parts_does_not_deadlock_a_forced_delete_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    let id = expired_blob_with_part(&s, &scratch.pool, "tf").await;
    let mut delete = scratch.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM mail.blobs WHERE id = $1 FOR UPDATE")
        .bind(&id)
        .execute(&mut *delete)
        .await
        .unwrap();
    purge_against(&s, delete, &id).await;
    scratch.drop_db().await;
}

#[tokio::test]
async fn purge_waiting_on_teardown_does_not_revive_the_tenant_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    expired_blob(&s, "tz", 9).await;
    let mut teardown = scratch.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind("files-usage:tz")
        .execute(&mut *teardown)
        .await
        .unwrap();
    for stmt in [
        "DELETE FROM mail.blobs WHERE tenant_id = $1",
        "DELETE FROM mail.tenant_file_usage WHERE tenant_id = $1",
        "DELETE FROM mail.agent_file_usage WHERE tenant_id = $1",
    ] {
        sqlx::query(stmt)
            .bind("tz")
            .execute(&mut *teardown)
            .await
            .unwrap();
    }
    let st = s.clone();
    let purge = tokio::spawn(async move { st.purge(now_secs(), 0, 86_400).await });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    teardown.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), purge)
        .await
        .expect("purge finishes")
        .unwrap()
        .unwrap();
    let (rows,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM mail.tenant_file_usage WHERE tenant_id = 'tz'")
            .fetch_one(&scratch.pool)
            .await
            .unwrap();
    assert_eq!(
        rows, 0,
        "a closed tenant must not reappear for another teardown"
    );
    scratch.drop_db().await;
}

#[tokio::test]
async fn concurrent_marker_claims_agree_pg() {
    let Some((scratch, s)) = store().await else {
        return;
    };
    let claims: Vec<_> = (0..8)
        .map(|i| {
            let st = s.clone();
            tokio::spawn(async move {
                st.claim_marker("agid-pg", &format!("pending:{i}"), now_secs())
                    .await
                    .unwrap()
            })
        })
        .collect();
    let mut won = std::collections::BTreeSet::new();
    for c in claims {
        won.insert(c.await.unwrap());
    }
    assert_eq!(won.len(), 1, "every replica reads back one claim: {won:?}");
    scratch.drop_db().await;
}
