//! The s3 backend's probe, deployment marker, reaper, sweeps, outbox and
//! tenant close, against the in-memory store.

mod common;

use std::sync::atomic::Ordering;

use assay_mail::files::{FilesConfig, MIB, verify};
use axum::http::StatusCode;
use common::files_lab::*;
use common::{Who, World};
use serde_json::json;

use assay_mail::files::object_store::ObjectStore;
use assay_mail::files::{probe, sweep};
use assay_mail::principal::{Principal, PrincipalKind};

#[tokio::test]
async fn the_probe_disables_a_store_that_ignores_signed_lengths_or_versions() {
    let lab = lab_with(cfg()).await;
    let ctx = &lab.world.mail;
    assert_eq!(probe::run(ctx).await, probe::Probe::Conformant);
    lab.store.versioning_denied.store(true, Ordering::SeqCst);
    assert_eq!(
        probe::run(ctx).await,
        probe::Probe::Conformant,
        "AccessDenied only warns"
    );
    lab.store.versioning_enabled.store(true, Ordering::SeqCst);
    lab.store.versioning_denied.store(false, Ordering::SeqCst);
    assert_eq!(
        probe::run(ctx).await,
        probe::Probe::Nonconformant("versioning")
    );
    lab.store.versioning_enabled.store(false, Ordering::SeqCst);
    lab.store.ignore_signed_length.store(true, Ordering::SeqCst);
    assert_eq!(
        probe::run(ctx).await,
        probe::Probe::Nonconformant("signed_length_ignored")
    );
    assert!(!ctx.files.conformant());
    let body = file(6 * MIB as usize);
    let r = lab.begin(&lab.phone, &body, &sha(&body)).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.headers.contains_key("retry-after"));
}

#[tokio::test]
async fn a_completion_racing_the_fence_ends_aborted_with_its_object_queued() {
    let lab = lab_with(cfg()).await;
    probe::check_marker(&lab.world.mail, true).await.unwrap();
    let body = file(6 * MIB as usize);
    let r = lab.begin(&lab.phone, &body, &sha(&body)).await;
    lab.put_parts(&r.body, &body);
    let id = r.body["upload_id"].as_str().unwrap().to_string();
    let store = &lab.world.mail.store;
    let now = assay_mail::ids::now_secs();
    assert!(
        store
            .cas_upload(&id, "uploading", "completing", now)
            .await
            .unwrap()
    );
    store.fence_tenant("usr_a", now).await.unwrap();
    let u = store.get_upload_any(&id).await.unwrap().unwrap();
    assay_mail::files::uploads::finish(&lab.world.mail, lab.store.as_ref(), &u)
        .await
        .unwrap();
    let after = store.get_upload_any(&id).await.unwrap().unwrap();
    assert_eq!(after.state, "aborted");
    assert!(
        lab.world
            .audit_actions()
            .await
            .iter()
            .any(|a| a == "files.aborted"),
        "fence abort audited"
    );
    assert_eq!(store.outbox_depth().await.unwrap(), 1);
    assert_eq!(lab.usage(&lab.phone).await, (0, 0));
    assert_eq!(
        lab.begin(&lab.phone, &body, &sha(&body)).await.status,
        StatusCode::CONFLICT
    );
    sweep::drain_outbox(&lab.world.mail).await.unwrap();
    assert!(
        lab.store.object(&u.object_key).is_none(),
        "the object is deleted"
    );
}

#[tokio::test]
async fn the_reaper_recovers_a_completion_lost_before_the_commit() {
    let lab = lab_with(cfg()).await;
    let body = file(6 * MIB as usize);
    let r = lab.begin(&lab.phone, &body, &sha(&body)).await;
    lab.put_parts(&r.body, &body);
    let id = r.body["upload_id"].as_str().unwrap().to_string();
    let store = &lab.world.mail.store;
    let u = store.get_upload_any(&id).await.unwrap().unwrap();
    let parts = lab
        .store
        .list_parts(&u.object_key, &u.s3_upload_id)
        .await
        .unwrap();
    lab.store
        .complete(&u.object_key, &u.s3_upload_id, &parts)
        .await
        .unwrap();
    assert!(
        store
            .cas_upload(&id, "uploading", "completing", 1.0)
            .await
            .unwrap()
    );
    sqlx::query("UPDATE mail.uploads SET updated_at = 1 WHERE id = ?1")
        .bind(&id)
        .execute(&lab.world.pool)
        .await
        .unwrap();
    sweep::reap(&lab.world.mail).await.unwrap();
    assert!(verify::run_once(&lab.world.mail).await.unwrap());
    assert_eq!(lab.usage(&lab.phone).await, (body.len() as i64, 0));
}

#[tokio::test]
async fn the_reaper_aborts_a_session_holding_a_part_of_the_wrong_size() {
    let lab = lab_with(cfg()).await;
    let body = file(6 * MIB as usize);
    let r = lab.begin(&lab.phone, &body, &sha(&body)).await;
    let id = r.body["upload_id"].as_str().unwrap().to_string();
    lab.store.ignore_signed_length.store(true, Ordering::SeqCst);
    lab.store
        .put_url(r.body["parts"][0]["url"].as_str().unwrap(), b"short")
        .unwrap();
    sqlx::query("UPDATE mail.uploads SET last_listparts_at = 0")
        .execute(&lab.world.pool)
        .await
        .unwrap();
    sweep::reap(&lab.world.mail).await.unwrap();
    let u = lab
        .world
        .mail
        .store
        .get_upload_any(&id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (u.state.as_str(), u.error.as_deref()),
        ("aborted", Some("nonconformant_part"))
    );
}

#[tokio::test]
async fn orphan_sweeps_delete_strays_only_behind_an_agreeing_marker() {
    let lab = lab_with(FilesConfig {
        sweep_max_delete_fraction: 1.0,
        ..cfg()
    })
    .await;
    let ctx = &lab.world.mail;
    let id = lab.upload(&lab.phone, &file(6 * MIB as usize)).await;
    let live = ctx
        .store
        .get_upload_any(&id)
        .await
        .unwrap()
        .unwrap()
        .object_key;
    lab.store
        .insert_object("agid-test/o/old-stray", b"x", 2.0 * 86_400.0);
    lab.store
        .insert_object("agid-test/o/young-stray", b"x", 60.0);
    lab.store
        .insert_object("other-deploy/o/foreign", b"x", 9.0 * 86_400.0);
    lab.store.insert_upload("agid-test/o/orphan-mp", 7200.0);

    assert!(probe::check_marker(ctx, false).await.is_ok());
    assert!(
        ctx.files.breaker_open(),
        "no marker yet: the breaker is open"
    );
    assert_eq!(sweep::orphan_objects(ctx).await.unwrap(), 0);
    assert!(probe::check_marker(ctx, true).await.unwrap());
    assert_eq!(sweep::orphan_objects(ctx).await.unwrap(), 1);
    assert_eq!(sweep::orphan_uploads(ctx).await.unwrap(), 1);
    let keys = lab.store.object_keys();
    assert!(keys.contains(&live) && keys.contains(&"agid-test/o/young-stray".to_string()));
    assert!(keys.contains(&"other-deploy/o/foreign".to_string()));
    assert!(!keys.contains(&"agid-test/o/old-stray".to_string()));

    lab.store
        .delete("agid-test/_meta/deployment")
        .await
        .unwrap();
    lab.store
        .insert_object("agid-test/o/stray-2", b"x", 2.0 * 86_400.0);
    assert_eq!(
        sweep::orphan_objects(ctx).await.unwrap(),
        0,
        "a missing bucket marker stops the sweep"
    );
    assert!(ctx.files.breaker_open());
    probe::rearm(ctx).await.unwrap();
    assert_eq!(sweep::orphan_objects(ctx).await.unwrap(), 1);
}

#[tokio::test]
async fn a_pass_over_its_delete_fraction_deletes_nothing() {
    let lab = lab_with(cfg()).await;
    let ctx = &lab.world.mail;
    for i in 0..21 {
        lab.store
            .insert_object(&format!("agid-test/o/stray-{i}"), b"x", 2.0 * 86_400.0);
    }
    probe::check_marker(ctx, true).await.unwrap();
    assert_eq!(sweep::orphan_objects(ctx).await.unwrap(), 0);
    assert!(ctx.files.breaker_open());
    ctx.files.set_breaker(false);
    assert!(
        ctx.store
            .alert_level(&sweep::breaker_key(ctx))
            .await
            .unwrap()
            > 0,
        "the capped breaker is persisted"
    );
    assert_eq!(
        sweep::orphan_objects(ctx).await.unwrap(),
        0,
        "a capped breaker survives a restart"
    );
    assert_eq!(
        lab.store
            .object_keys()
            .iter()
            .filter(|k| k.contains("stray"))
            .count(),
        21
    );
    probe::rearm(ctx).await.unwrap();
    assert!(sweep::orphan_objects(ctx).await.is_ok());
}

#[tokio::test]
async fn one_orphan_among_few_objects_is_deleted() {
    let lab = lab_with(cfg()).await;
    let ctx = &lab.world.mail;
    lab.store
        .insert_object("agid-test/o/stray", b"x", 2.0 * 86_400.0);
    for i in 0..4 {
        lab.store
            .insert_object(&format!("agid-test/o/young-{i}"), b"x", 60.0);
    }
    probe::check_marker(ctx, true).await.unwrap();
    assert_eq!(sweep::orphan_objects(ctx).await.unwrap(), 1);
    assert!(!ctx.files.breaker_open());
}

#[tokio::test]
async fn the_outbox_deletes_only_inside_the_prefix_and_never_with_the_breaker_open() {
    let lab = lab_with(cfg()).await;
    let ctx = &lab.world.mail;
    probe::check_marker(ctx, true).await.unwrap();
    lab.store.insert_object("other-deploy/o/live", b"x", 0.0);
    ctx.store
        .enqueue_delete("key", "other-deploy/o/live", "test", 0.0)
        .await
        .unwrap();
    sweep::drain_outbox(ctx).await.unwrap();
    assert!(
        lab.store.object("other-deploy/o/live").is_some(),
        "a foreign key is never deleted"
    );
    assert_eq!(
        ctx.store.outbox_depth().await.unwrap(),
        0,
        "and the job is dropped"
    );
    lab.store.insert_object("agid-test/o/mine", b"x", 0.0);
    ctx.store
        .enqueue_delete("key", "agid-test/o/mine", "test", 0.0)
        .await
        .unwrap();
    lab.store
        .delete("agid-test/_meta/deployment")
        .await
        .unwrap();
    assert!(
        !probe::check_marker(ctx, false).await.unwrap(),
        "no bucket marker: breaker open"
    );
    sweep::drain_outbox(ctx).await.unwrap();
    assert!(lab.store.object("agid-test/o/mine").is_some());
    assert_eq!(
        ctx.store.outbox_depth().await.unwrap(),
        1,
        "kept for after the re-arm"
    );
    probe::rearm(ctx).await.unwrap();
    sweep::drain_outbox(ctx).await.unwrap();
    assert!(lab.store.object("agid-test/o/mine").is_none());
}

#[tokio::test]
async fn prefix_deletes_name_exactly_the_deployment_prefix() {
    let lab = lab_with(cfg()).await;
    let ctx = &lab.world.mail;
    probe::check_marker(ctx, true).await.unwrap();
    assert!(
        sweep::enqueue_prefix_delete(ctx, "agid-test")
            .await
            .is_err()
    );
    assert!(
        sweep::enqueue_prefix_delete(ctx, "agid-test/o/")
            .await
            .is_err()
    );
    assert!(sweep::enqueue_prefix_delete(ctx, "").await.is_err());
    lab.store.insert_object("other/o/keep", b"x", 0.0);
    ctx.store
        .enqueue_delete("prefix", "other/", "test", 0.0)
        .await
        .unwrap();
    sweep::drain_outbox(ctx).await.unwrap();
    assert!(
        lab.store.object("other/o/keep").is_some(),
        "refused again at execution"
    );
    lab.store.insert_object("agid-test/o/a", b"x", 0.0);
    sweep::enqueue_prefix_delete(ctx, "agid-test/")
        .await
        .unwrap();
    sweep::drain_outbox(ctx).await.unwrap();
    assert!(lab.store.object("agid-test/o/a").is_none());
}

#[tokio::test]
async fn probe_leftovers_older_than_an_hour_are_swept() {
    let lab = lab_with(cfg()).await;
    lab.store
        .insert_object("agid-test/_probe/old", b"x", 7200.0);
    lab.store.insert_object("agid-test/_probe/new", b"x", 10.0);
    lab.store.insert_upload("agid-test/_probe/mp", 7200.0);
    assert_eq!(sweep::probe_leftovers(&lab.world.mail).await.unwrap(), 2);
    assert!(lab.store.object("agid-test/_probe/new").is_some());
    assert_eq!(lab.store.open_uploads(), 0);
}

#[tokio::test]
async fn closing_a_tenant_queues_every_object_and_blocks_new_work() {
    let lab = lab_with(cfg()).await;
    let ctx = &lab.world.mail;
    probe::check_marker(ctx, true).await.unwrap();
    let id = lab.upload(&lab.phone, &file(6 * MIB as usize)).await;
    let key = ctx
        .store
        .get_upload_any(&id)
        .await
        .unwrap()
        .unwrap()
        .object_key;
    let body = file(6 * MIB as usize + 9);
    let open = lab.begin(&lab.batch, &body, &sha(&body)).await;
    assert_eq!(open.status, StatusCode::CREATED);
    sweep::close_tenant(ctx, "usr_a").await.unwrap();
    assert_eq!(lab.store.open_uploads(), 0, "open multiparts aborted");
    assert_eq!(ctx.store.outbox_depth().await.unwrap(), 2);
    sweep::drain_outbox(ctx).await.unwrap();
    assert!(lab.store.object(&key).is_none());
    assert_eq!(
        lab.begin(&lab.batch, &body, &sha(&body)).await.status,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn deletes_and_sends_of_one_blob_never_leave_a_dangling_reference() {
    let lab = lab_with(cfg()).await;
    lab.world
        .allow(&lab.batch, World::agent_subject(&lab.phone))
        .await;
    for round in 0..100u32 {
        let body: Vec<u8> = round.to_le_bytes().iter().chain(b"race").copied().collect();
        let p = Principal {
            did: lab.phone.clone(),
            tenant_id: "usr_a".into(),
            kind: PrincipalKind::Agent,
            name: "p".into(),
        };
        let id = match assay_mail::blobs::store(&lab.world.mail, &p, &body, None, None)
            .await
            .unwrap()
        {
            assay_mail::blobs::Stored::Created(b) => b.id,
            _ => panic!("store"),
        };
        let url = format!("https://agentid.rs/api/v1/engine/messages/blobs/{id}");
        let send = lab.world.send(
            Who::Token(&lab.phone),
            json!({ "to_did": lab.batch, "parts": [{ "url": url }] }),
        );
        let del_path = format!("/files/{id}");
        let del = lab
            .world
            .call(Who::Token(&lab.phone), "DELETE", &del_path, None);
        let (s, d) = futures_util::future::join(send, del).await;
        let ok = matches!(
            (s.status, d.status),
            (StatusCode::CREATED, StatusCode::CONFLICT) | (StatusCode::BAD_REQUEST, StatusCode::OK)
        );
        assert!(ok, "round {round}: send {} delete {}", s.status, d.status);
    }
}

#[tokio::test]
async fn a_verify_finishing_after_the_fence_aborts_instead_of_landing() {
    let lab = lab_with(cfg()).await;
    let body = file(6 * MIB as usize);
    let r = lab.begin(&lab.phone, &body, &sha(&body)).await;
    lab.put_parts(&r.body, &body);
    let id = r.body["upload_id"].as_str().unwrap().to_string();
    lab.complete(&lab.phone, &id).await;
    let store = &lab.world.mail.store;
    store
        .fence_tenant("usr_a", assay_mail::ids::now_secs())
        .await
        .unwrap();
    assert!(verify::run_once(&lab.world.mail).await.unwrap());
    assert_eq!(
        store.get_upload_any(&id).await.unwrap().unwrap().state,
        "aborted"
    );
    assert_eq!(lab.usage(&lab.phone).await, (0, 0));
    assert_eq!(store.outbox_depth().await.unwrap(), 1);
    let (jobs,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM mail.verify_jobs")
        .fetch_one(&lab.world.pool)
        .await
        .unwrap();
    assert_eq!(jobs, 0, "a fenced verify leaves no job behind");
}

#[tokio::test]
async fn a_short_or_misaligned_read_is_never_a_mismatch() {
    let lab = lab_with(cfg()).await;
    for knob in ["short", "range"] {
        let body = file(6 * MIB as usize + if knob == "short" { 1 } else { 2 });
        let r = lab.begin(&lab.phone, &body, &sha(&body)).await;
        lab.put_parts(&r.body, &body);
        let id = r.body["upload_id"].as_str().unwrap().to_string();
        lab.complete(&lab.phone, &id).await;
        if knob == "short" {
            lab.store.short_reads.store(true, Ordering::SeqCst);
        } else {
            lab.store.ignore_range.store(true, Ordering::SeqCst);
            lab.store.fail_reads.store(1, Ordering::SeqCst);
        }
        assert!(verify::run_once(&lab.world.mail).await.unwrap());
        let u = lab
            .world
            .mail
            .store
            .get_upload_any(&id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(u.state, "verifying", "{knob}: a bad read is transient");
        assert_eq!(
            lab.world.mail.store.outbox_depth().await.unwrap(),
            0,
            "{knob}: nothing deleted"
        );
        lab.store.short_reads.store(false, Ordering::SeqCst);
        lab.store.ignore_range.store(false, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn finished_sessions_are_pruned_and_live_ones_kept() {
    let lab = lab_with(cfg()).await;
    let store = &lab.world.mail.store;
    let body = file(6 * MIB as usize);
    let done = lab.upload(&lab.phone, &body).await;
    let open = lab.begin(&lab.batch, &body, &sha(&body)).await;
    let open = open.body["upload_id"].as_str().unwrap().to_string();
    sqlx::query("UPDATE mail.uploads SET updated_at = 1")
        .execute(&lab.world.pool)
        .await
        .unwrap();
    assert_eq!(store.prune_uploads(1000.0).await.unwrap(), 1);
    assert!(store.get_upload_any(&done).await.unwrap().is_none());
    assert!(
        store.get_upload_any(&open).await.unwrap().is_some(),
        "an open session stays"
    );
    assert_eq!(
        lab.usage(&lab.phone).await.0,
        body.len() as i64,
        "the blob itself stays"
    );
}

#[tokio::test]
async fn a_refused_create_spends_no_store_call_and_complete_is_rate_limited() {
    let lab = lab_with(FilesConfig {
        default_quota_bytes: 80 * MIB,
        ..cfg()
    })
    .await;
    let big = file(45 * MIB as usize);
    let r = lab.begin(&lab.phone, &big, &sha(b"x")).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let before = lab.store.creates.load(Ordering::SeqCst);
    let over = lab.begin(&lab.batch, &big, &sha(b"y")).await;
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", over.body);
    assert_eq!(
        lab.store.creates.load(Ordering::SeqCst),
        before,
        "no CreateMultipartUpload for a refusal"
    );
    let id = r.body["upload_id"].as_str().unwrap();
    let mut last = StatusCode::OK;
    for _ in 0..31 {
        last = lab.complete(&lab.phone, id).await.status;
    }
    assert_eq!(
        last,
        StatusCode::TOO_MANY_REQUESTS,
        "the 31st complete in a minute"
    );
}

#[tokio::test]
async fn the_outbox_waits_for_the_boot_marker_check() {
    let lab = lab_with(cfg()).await;
    let ctx = &lab.world.mail;
    lab.store.insert_object("agid-test/o/mine", b"x", 0.0);
    ctx.store
        .enqueue_delete("key", "agid-test/o/mine", "test", 0.0)
        .await
        .unwrap();
    assert_eq!(sweep::drain_outbox(ctx).await.unwrap(), 0);
    assert!(lab.store.object("agid-test/o/mine").is_some());
    probe::check_marker(ctx, true).await.unwrap();
    assert_eq!(sweep::drain_outbox(ctx).await.unwrap(), 1);
    assert!(lab.store.object("agid-test/o/mine").is_none());
}

#[tokio::test]
async fn a_marker_check_that_fails_opens_the_breaker_until_one_succeeds() {
    let lab = lab_with(cfg()).await;
    let ctx = &lab.world.mail;
    probe::check_marker(ctx, true).await.unwrap();
    lab.store.insert_object("agid-test/o/mine", b"x", 0.0);
    ctx.store
        .enqueue_delete("key", "agid-test/o/mine", "test", 0.0)
        .await
        .unwrap();
    lab.store.fail_calls.store(1, Ordering::SeqCst);
    assert!(probe::check_marker(ctx, false).await.is_err());
    assert!(ctx.files.breaker_open(), "a failed check fails closed");
    lab.store.fail_calls.store(1, Ordering::SeqCst);
    assert!(sweep::drain_outbox(ctx).await.is_err());
    assert!(lab.store.object("agid-test/o/mine").is_some());
    assert_eq!(
        sweep::drain_outbox(ctx).await.unwrap(),
        1,
        "retried, then drained"
    );
    assert!(!ctx.files.breaker_open());
}

/// Teardown and an outbox pass run while `CompleteMultipartUpload` is in
/// flight; the object (`trim` bytes short) appears afterwards.
async fn completion_after_teardown(trim: usize) {
    let lab = lab_with(cfg()).await;
    let ctx = &lab.world.mail;
    probe::check_marker(ctx, true).await.unwrap();
    let body = file(6 * MIB as usize);
    let r = lab.begin(&lab.phone, &body, &sha(&body)).await;
    lab.put_parts(&r.body, &body);
    let id = r.body["upload_id"].as_str().unwrap().to_string();
    let now = assay_mail::ids::now_secs();
    assert!(
        ctx.store
            .cas_upload(&id, "uploading", "completing", now)
            .await
            .unwrap()
    );
    let u = ctx.store.get_upload_any(&id).await.unwrap().unwrap();
    sweep::close_tenant(ctx, "usr_a").await.unwrap();
    sweep::drain_outbox(ctx).await.unwrap();
    lab.store.insert_object(&u.object_key, &body[trim..], 0.0);
    assay_mail::files::uploads::finish(ctx, lab.store.as_ref(), &u)
        .await
        .unwrap();
    assert_eq!(sweep::drain_outbox(ctx).await.unwrap(), 1);
    assert!(
        lab.store.object(&u.object_key).is_none(),
        "deleted now, not by the 24 h orphan sweep"
    );
}

#[tokio::test]
async fn a_completion_landing_after_teardown_queues_its_object_again() {
    completion_after_teardown(0).await;
}

#[tokio::test]
async fn a_wrong_size_completion_landing_after_teardown_queues_its_object_again() {
    completion_after_teardown(1).await;
}

#[tokio::test]
async fn an_interrupted_first_marker_write_is_finished_by_the_next_check() {
    let lab = lab_with(cfg()).await;
    let ctx = &lab.world.mail;
    ctx.store
        .put_marker("agid-test", "pending:01JMARKER0000000000000000", 0.0)
        .await
        .unwrap();
    assert!(probe::check_marker(ctx, true).await.unwrap());
    assert_eq!(
        lab.store.object("agid-test/_meta/deployment").as_deref(),
        Some(&b"01JMARKER0000000000000000"[..])
    );
    assert!(probe::check_marker(ctx, false).await.unwrap(), "confirmed");
    assert!(!ctx.files.breaker_open());
}

#[tokio::test]
async fn a_bucket_marker_without_a_db_row_stays_a_mismatch() {
    let lab = lab_with(cfg()).await;
    let ctx = &lab.world.mail;
    lab.store.insert_object(
        "agid-test/_meta/deployment",
        b"01JOTHER00000000000000000",
        0.0,
    );
    assert!(!probe::check_marker(ctx, true).await.unwrap());
    assert!(
        ctx.files.breaker_open(),
        "a fresh database never adopts a bucket"
    );
}
