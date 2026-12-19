//! Large files on the s3 backend, against the in-memory store: multipart
//! sessions, compare-and-set completion, verification, accounting and the
//! tenant fence.

mod common;

use std::sync::atomic::Ordering;

use assay_mail::files::uploads::LIST_LIMIT;
use assay_mail::files::{FilesConfig, FilesCtx, MIB, verify};
use assay_mail::store::files_sql::{CreateLimits, Upload};
use assay_mail::store::usage_sql::Charge;
use axum::http::StatusCode;
use common::files_lab::*;
use common::{Who, World};
use serde_json::json;

#[tokio::test]
async fn a_large_file_uploads_verifies_and_counts_once() {
    let lab = lab_with(cfg()).await;
    let body = file(12 * MIB as usize + 17);
    let r = lab.begin(&lab.phone_tok, &body, &sha(&body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(r.body["part_count"], 3);
    assert_eq!(r.body["parts"][2]["size"], 2 * MIB + 17);
    assert_eq!(lab.usage(&lab.phone).await, (0, body.len() as i64));

    let first = &r.body["parts"][0];
    assert_eq!(
        lab.store
            .put_url(first["url"].as_str().unwrap(), &body[..10]),
        Err(403),
        "a length the signature does not cover is refused"
    );
    lab.put_parts(&r.body, &body);
    let id = r.body["upload_id"].as_str().unwrap();
    let status = lab
        .world
        .call(
            Who::Token(&lab.phone_tok),
            "GET",
            &format!("/uploads/{id}"),
            None,
        )
        .await;
    assert_eq!(status.body["missing_parts"], json!([]));

    let c = lab.complete(&lab.phone_tok, id).await;
    assert_eq!(c.status, StatusCode::ACCEPTED);
    assert_eq!(c.body["state"], "verifying");
    assert_eq!(
        lab.usage(&lab.phone).await,
        (0, body.len() as i64),
        "verifying stays reserved"
    );
    assert!(verify::run_once(&lab.world.mail).await.unwrap());
    assert_eq!(
        lab.usage(&lab.phone).await,
        (body.len() as i64, 0),
        "ready moves reserved to used"
    );

    let again = lab.complete(&lab.phone_tok, id).await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.body["blob_id"], id);
    let actions = lab.world.audit_actions().await;
    for a in [
        "files.upload_created",
        "files.upload_completed",
        "files.verified",
    ] {
        assert!(
            actions.iter().any(|x| x == a),
            "{a} missing from {actions:?}"
        );
    }
}

#[tokio::test]
async fn ten_concurrent_completes_run_one_store_complete() {
    let lab = lab_with(cfg()).await;
    let body = file(6 * MIB as usize);
    let r = lab.begin(&lab.phone_tok, &body, &sha(&body)).await;
    lab.put_parts(&r.body, &body);
    let id = r.body["upload_id"].as_str().unwrap().to_string();
    let calls = (0..10).map(|_| lab.complete(&lab.phone_tok, &id));
    let replies = futures_util::future::join_all(calls).await;
    assert!(replies.iter().all(|r| r.status == StatusCode::ACCEPTED));
    assert_eq!(lab.store.completes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_digest_mismatch_fails_releases_and_deletes() {
    let lab = lab_with(cfg()).await;
    let body = file(6 * MIB as usize);
    let r = lab
        .begin(&lab.phone_tok, &body, &sha(b"something else"))
        .await;
    lab.put_parts(&r.body, &body);
    let id = r.body["upload_id"].as_str().unwrap().to_string();
    lab.complete(&lab.phone_tok, &id).await;
    assert!(verify::run_once(&lab.world.mail).await.unwrap());
    assert_eq!(lab.usage(&lab.phone).await, (0, 0));
    let s = lab
        .world
        .call(
            Who::Token(&lab.phone_tok),
            "GET",
            &format!("/uploads/{id}"),
            None,
        )
        .await;
    assert_eq!(s.body["state"], "failed");
    assert_eq!(lab.world.mail.store.outbox_depth().await.unwrap(), 1);
}

#[tokio::test]
async fn transient_reads_resume_and_exhaustion_stalls_without_deleting() {
    let lab = lab_with(FilesConfig {
        verify_max_attempts: 1,
        ..cfg()
    })
    .await;
    let body = file(6 * MIB as usize);
    lab.store.fail_reads.store(3, Ordering::SeqCst);
    let id = lab.upload(&lab.phone_tok, &body).await;
    assert_eq!(
        lab.usage(&lab.phone).await.0,
        body.len() as i64,
        "a resumed read is no mismatch"
    );

    let body2 = file(6 * MIB as usize + 1);
    let r = lab.begin(&lab.phone_tok, &body2, &sha(&body2)).await;
    lab.put_parts(&r.body, &body2);
    let id2 = r.body["upload_id"].as_str().unwrap().to_string();
    lab.complete(&lab.phone_tok, &id2).await;
    lab.store.fail_reads.store(100, Ordering::SeqCst);
    assert!(verify::run_once(&lab.world.mail).await.unwrap());
    let s = lab
        .world
        .call(
            Who::Token(&lab.phone_tok),
            "GET",
            &format!("/uploads/{id2}"),
            None,
        )
        .await;
    assert_eq!(s.body["state"], "verifying");
    assert_eq!(s.body["stalled"], true);
    assert_eq!(lab.world.mail.store.outbox_depth().await.unwrap(), 0);
    assert_ne!(id, id2);
}

#[tokio::test]
async fn another_agents_upload_is_not_found() {
    let lab = lab_with(cfg()).await;
    let body = file(6 * MIB as usize);
    let r = lab.begin(&lab.phone_tok, &body, &sha(&body)).await;
    let id = r.body["upload_id"].as_str().unwrap();
    for (m, p) in [
        ("GET", format!("/uploads/{id}")),
        ("POST", format!("/uploads/{id}/complete")),
        ("DELETE", format!("/uploads/{id}")),
    ] {
        let r = lab
            .world
            .call(Who::Token(&lab.batch_tok), m, &p, None)
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{m} {p}");
    }
}

#[tokio::test]
async fn an_agent_lists_only_its_own_unfinished_uploads() {
    let lab = lab_with(cfg()).await;
    let ids = |r: &common::Reply| -> Vec<String> {
        r.body["uploads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["upload_id"].as_str().unwrap().to_string())
            .collect()
    };
    let body = file(6 * MIB as usize);
    let lost = lab.begin(&lab.phone_tok, &body, &sha(&body)).await.body;
    let lost_id = lost["upload_id"].as_str().unwrap().to_string();
    let aborted = lab.begin(&lab.phone_tok, &body, &sha(&body)).await.body;
    let aborted_id = aborted["upload_id"].as_str().unwrap().to_string();
    let theirs = lab.begin(&lab.batch_tok, &body, &sha(&body)).await.body;
    let done = lab.upload(&lab.phone_tok, &file(5 * MIB as usize)).await;

    let r = raw_get(&lab, &lab.phone_tok, "/uploads").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(ids(&r), vec![lost_id.clone(), aborted_id.clone()]);
    assert!(!ids(&r).contains(&done), "a ready blob is not an upload");
    assert!(!ids(&r).contains(&theirs["upload_id"].as_str().unwrap().to_string()));
    let first = &r.body["uploads"][0];
    assert_eq!(first["state"], "uploading");
    assert_eq!(first["size"], 6 * MIB);
    assert_eq!(first["expires_at"], lost["expires_at"]);

    let del = lab
        .world
        .call(
            Who::Token(&lab.phone_tok),
            "DELETE",
            &format!("/uploads/{aborted_id}"),
            None,
        )
        .await;
    assert!(del.status.is_success(), "{}", del.body);
    assert_eq!(
        ids(&raw_get(&lab, &lab.phone_tok, "/uploads").await),
        vec![lost_id]
    );

    let anon = lab.world.call(Who::Nobody, "GET", "/uploads", None).await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED);
}

async fn seed_upload(lab: &Lab, like: &Upload) -> String {
    let u = Upload {
        id: assay_mail::ids::new_ulid(),
        object_key: format!("p/o/{}", assay_mail::ids::new_ulid()),
        s3_upload_id: assay_mail::ids::new_ulid(),
        ..like.clone()
    };
    let limits = CreateLimits {
        charge: Charge {
            tenant_id: &u.tenant_id,
            did: &u.uploader_did,
            bytes: 1,
            tenant_quota: i64::MAX,
            default_cap: None,
            now: u.created_at,
        },
        max_open_agent: 1000,
        max_open_tenant: 1000,
        failed_verify_agent: 5,
        failed_verify_tenant: 20,
        upload_bytes_tenant_day: i64::MAX,
        dry_run: false,
    };
    lab.world
        .mail
        .store
        .create_upload(&u, &limits)
        .await
        .unwrap();
    u.id
}

#[tokio::test]
async fn the_upload_list_puts_uploading_first_and_flags_a_cut_page() {
    let lab = lab_with(cfg()).await;
    let list = |tok: String| {
        let lab = &lab;
        async move { raw_get(lab, &tok, "/uploads").await }
    };
    let ids = |r: &common::Reply| -> Vec<String> {
        r.body["uploads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["upload_id"].as_str().unwrap().to_string())
            .collect()
    };
    let body = file(6 * MIB as usize);
    let first = lab.begin(&lab.phone_tok, &body, &sha(&body)).await.body;
    let first = first["upload_id"].as_str().unwrap().to_string();
    let store = &lab.world.mail.store;
    let like = store.get_upload_any(&first).await.unwrap().unwrap();
    let verifying = seed_upload(&lab, &like).await;
    let completing = seed_upload(&lab, &like).await;
    let uploading = seed_upload(&lab, &like).await;
    let now = assay_mail::ids::now_secs();
    assert!(
        store
            .cas_upload(&verifying, "uploading", "verifying", now)
            .await
            .unwrap()
    );
    assert!(
        store
            .cas_upload(&completing, "uploading", "completing", now)
            .await
            .unwrap()
    );

    let r = list(lab.phone_tok.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        ids(&r),
        vec![first.clone(), uploading, completing, verifying.clone()]
    );
    assert_eq!(r.body["truncated"], false);

    for _ in 0..(LIST_LIMIT - 2) {
        seed_upload(&lab, &like).await;
    }
    let r = list(lab.phone_tok.clone()).await;
    assert_eq!(ids(&r).len(), LIST_LIMIT);
    assert_eq!(r.body["truncated"], true);
    assert!(
        !ids(&r).contains(&verifying),
        "the cut drops the verifying tail"
    );

    for _ in 2..30 {
        assert_eq!(list(lab.phone_tok.clone()).await.status, StatusCode::OK);
    }
    let over = list(lab.phone_tok.clone()).await;
    assert_eq!(over.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(over.headers.contains_key("retry-after"));
    assert_eq!(
        list(lab.batch_tok.clone()).await.status,
        StatusCode::OK,
        "the budget is per caller"
    );
}

#[tokio::test]
async fn the_db_backend_refuses_large_uploads() {
    let world = World::with_files(FilesCtx::default()).await;
    let a = world.add_agent("usr_a", "agent0000001", "A").await;
    let r = world
        .call(
            Who::Token(&a),
            "POST",
            "/uploads",
            Some(json!({ "size": 10, "sha256": sha(b"x") })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(r.body["error"], "storage_backend_unavailable");
}

async fn raw_get(lab: &Lab, who: &str, path: &str) -> common::Reply {
    lab.world.call(Who::Token(who), "GET", path, None).await
}

#[tokio::test]
async fn downloads_authorize_first_then_redirect_inert() {
    let lab = lab_with(cfg()).await;
    let body = file(6 * MIB as usize);
    let r = lab.begin(&lab.phone_tok, &body, &sha(&body)).await;
    lab.put_parts(&r.body, &body);
    let id = r.body["upload_id"].as_str().unwrap().to_string();
    lab.complete(&lab.phone_tok, &id).await;
    let path = format!("/blobs/{id}");
    assert_eq!(
        raw_get(&lab, &lab.batch, &path).await.status,
        StatusCode::NOT_FOUND,
        "no 409 leak"
    );
    let own = raw_get(&lab, &lab.phone, &path).await;
    assert_eq!(own.status, StatusCode::CONFLICT);
    assert_eq!(own.body["error"], "not_ready");
    while verify::run_once(&lab.world.mail).await.unwrap() {}

    let ok = raw_get(&lab, &lab.phone, &path).await;
    assert_eq!(ok.status, StatusCode::FOUND);
    let loc = ok.headers["location"].to_str().unwrap();
    assert!(loc.contains("response-content-type=video%2Fmp4"), "{loc}");
    assert!(
        loc.contains("response-content-disposition=attachment"),
        "{loc}"
    );
    assert!(loc.contains("IMG%25201.MOV"), "{loc}");
    assert_eq!(ok.headers["cache-control"], "no-store");
    assert_eq!(
        raw_get(&lab, &lab.batch, &path).await.status,
        StatusCode::NOT_FOUND
    );

    lab.world
        .allow(&lab.batch, World::agent_subject(&lab.phone))
        .await;
    let sent = lab
        .world
        .send(Who::Token(&lab.phone), json!({
            "to_did": lab.batch, "parts": [{ "url": format!("https://neutronid.ai/api/v1/engine/messages/blobs/{id}") }],
        }))
        .await;
    assert_eq!(sent.status, StatusCode::CREATED, "{}", sent.body);
    let party = raw_get(&lab, &lab.batch, &format!("{path}?redirect=false")).await;
    assert_eq!(party.status, StatusCode::OK, "{}", party.body);
    assert!(party.body["url"].as_str().unwrap().starts_with("memory://"));
}

#[tokio::test]
async fn renewals_are_capped_and_bytes_charged_once_an_hour() {
    let lab = lab_with(FilesConfig {
        renewals_per_blob_viewer_hour: 3,
        ..cfg()
    })
    .await;
    let body = file(6 * MIB as usize);
    let id = lab.upload(&lab.phone, &body).await;
    let path = format!("/blobs/{id}");
    for _ in 0..3 {
        assert_eq!(
            raw_get(&lab, &lab.phone, &path).await.status,
            StatusCode::FOUND
        );
    }
    let over = raw_get(&lab, &lab.phone, &path).await;
    assert_eq!(over.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(over.body["error"], "too_many_renewals");
    assert!(over.headers.contains_key("retry-after"));
    let now = assay_mail::ids::now_secs();
    let charged = lab
        .world
        .mail
        .store
        .rate_get("db:t:usr_a", assay_mail::store::files_sql::day_window(now))
        .await
        .unwrap();
    assert_eq!(
        charged,
        body.len() as i64,
        "three redirects in one hour charge the bytes once"
    );
}

#[tokio::test]
async fn the_download_budget_charges_the_viewers_tenant() {
    let lab = lab_with(FilesConfig {
        download_bytes_per_tenant_day: 7 * MIB,
        ..cfg()
    })
    .await;
    let outsider = lab.world.add_agent("usr_b", "bob000000003", "Bob").await;
    let body = file(6 * MIB as usize);
    let id = lab.upload(&lab.phone, &body).await;
    lab.world
        .allow(&outsider, World::agent_subject(&lab.phone))
        .await;
    let sent = lab
        .world
        .send(Who::Token(&lab.phone), json!({
            "to_did": outsider, "parts": [{ "url": format!("https://neutronid.ai/api/v1/engine/messages/blobs/{id}") }],
        }))
        .await;
    assert_eq!(sent.status, StatusCode::CREATED, "{}", sent.body);
    let path = format!("/blobs/{id}");
    assert_eq!(
        raw_get(&lab, &outsider, &path).await.status,
        StatusCode::FOUND
    );
    let day = assay_mail::store::files_sql::day_window(assay_mail::ids::now_secs());
    let store = &lab.world.mail.store;
    assert_eq!(
        store.rate_get("db:t:usr_b", day).await.unwrap(),
        body.len() as i64
    );
    assert_eq!(
        store.rate_get("db:t:usr_a", day).await.unwrap(),
        0,
        "never the sender's tenant"
    );
    let id2 = lab.upload(&lab.phone, &file(6 * MIB as usize + 5)).await;
    assert_eq!(
        raw_get(&lab, &lab.phone, &format!("/blobs/{id}"))
            .await
            .status,
        StatusCode::FOUND
    );
    let over = raw_get(&lab, &lab.phone, &format!("/blobs/{id2}")).await;
    assert_eq!(over.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(over.body["error"], "download_budget");
}

#[tokio::test]
async fn mcp_uploads_and_downloads_s3_files_by_url() {
    let lab = lab_with(cfg()).await;
    let agent = lab.world.connect_mcp_agent("usr_a", "Claude").await;
    let body = file(6 * MIB as usize);
    let begun = lab
        .world
        .tool(
            &agent.token,
            "upload_begin",
            json!({ "size": body.len(), "sha256": sha(&body), "part_size": 5 * MIB }),
        )
        .await;
    let created = &begun["structuredContent"];
    assert_eq!(created["part_count"], 2, "{begun}");
    lab.put_parts(created, &body);
    let id = created["upload_id"].as_str().unwrap();
    let done = lab
        .world
        .tool(&agent.token, "upload_complete", json!({ "upload_id": id }))
        .await;
    assert_eq!(done["structuredContent"]["state"], "verifying", "{done}");
    while verify::run_once(&lab.world.mail).await.unwrap() {}
    let got = lab
        .world
        .tool(&agent.token, "download_file", json!({ "blob_id": id }))
        .await;
    let got = &got["structuredContent"];
    assert!(
        got.get("content_base64").is_none(),
        "s3 blobs never go inline: {got}"
    );
    assert!(got["direct_url"].as_str().unwrap().starts_with("memory://"));
    assert!(got["download_url"].as_str().unwrap().ends_with(id));

    let mine = lab
        .world
        .tool(&agent.token, "storage_usage", json!({}))
        .await;
    let mine = &mine["structuredContent"];
    assert_eq!(mine["used_bytes"], body.len() as i64);
    assert!(
        mine.get("agents").is_none() && mine.get("tenant").is_none(),
        "{mine}"
    );
    let listed = lab.world.tool(&agent.token, "files_list", json!({})).await;
    assert_eq!(listed["structuredContent"]["files"][0]["blob_id"], id);
    let other = lab
        .world
        .tool(
            &agent.token,
            "file_delete",
            json!({ "blob_id": lab.upload(&lab.phone, &file(6 * MIB as usize + 3)).await }),
        )
        .await;
    assert_eq!(other["isError"], true, "another agent's file: {other}");
    assert!(other.to_string().contains("not_found"), "{other}");
}
