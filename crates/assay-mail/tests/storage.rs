//! Storage governance on the database tier: accounting, caps, the owner
//! and agent surfaces, increase requests, deletion and notifications.

mod common;

use assay_auth::console::store::PersonalToken;
use assay_mail::blobs::{self, Stored};
use assay_mail::files::{FilesConfig, FilesCtx};
use assay_mail::ids::{new_ulid, now_secs};
use assay_mail::principal::{Principal, PrincipalKind};
use axum::http::StatusCode;
use common::{Who, World};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const BASE: &str = "/api/v1/engine/messages";

struct Lab {
    world: World,
    phone: String,
    batch: String,
}

async fn lab_with(cfg: FilesConfig) -> Lab {
    let world = World::with_files(FilesCtx::new(cfg, None)).await;
    world.add_owner("usr_a", "nayeem").await;
    world.add_owner("usr_b", "eve").await;
    let phone = world.add_agent("usr_a", "paul00000001", "Phone").await;
    let batch = world.add_agent("usr_a", "ada000000002", "Batch").await;
    Lab {
        world,
        phone,
        batch,
    }
}

async fn lab() -> Lab {
    lab_with(FilesConfig {
        default_quota_bytes: 1000,
        ..FilesConfig::default()
    })
    .await
}

fn agent(did: &str) -> Principal {
    Principal {
        did: did.to_string(),
        tenant_id: "usr_a".into(),
        kind: PrincipalKind::Agent,
        name: "a".into(),
    }
}

async fn put(l: &Lab, did: &str, bytes: &[u8]) -> Stored {
    blobs::store(
        &l.world.mail,
        &agent(did),
        bytes,
        Some("text/plain"),
        Some("a.txt".into()),
    )
    .await
    .unwrap()
}

async fn put_id(l: &Lab, did: &str, bytes: &[u8]) -> String {
    match put(l, did, bytes).await {
        Stored::Created(b) => b.id,
        _ => panic!("not stored"),
    }
}

async fn pat(l: &Lab, user: &str, scopes: &[&str]) -> String {
    let token = format!("aid_pat_{}", new_ulid());
    let now = now_secs();
    l.world
        .auth
        .console
        .as_ref()
        .unwrap()
        .create_token(&PersonalToken {
            id: new_ulid(),
            user_id: user.into(),
            tenant_id: user.into(),
            name: "t".into(),
            token_hash: data_encoding::HEXLOWER.encode(&Sha256::digest(token.as_bytes())),
            prefix: token[..12].to_string(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            created_at: now,
            expires_at: now + 3600.0,
            last_used_at: None,
            revoked_at: None,
        })
        .await
        .unwrap();
    token
}

async fn with_pat(
    l: &Lab,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> common::Reply {
    let auth = format!("Bearer {token}");
    l.world
        .request(
            Who::Nobody,
            method,
            &format!("{BASE}{path}"),
            &[("authorization", &auth)],
            body,
        )
        .await
}

#[tokio::test]
async fn settings_writes_need_a_session_or_a_storage_write_pat() {
    let l = lab().await;
    let body = json!({ "quota_bytes": 500 });
    let put = |who| {
        l.world
            .call(who, "PUT", "/storage/settings", Some(body.clone()))
    };
    assert_eq!(
        put(Who::Token(&l.phone)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(put(Who::Session("usr_a")).await.status, StatusCode::OK);
    let read = pat(&l, "usr_a", &["storage:read"]).await;
    let write = pat(&l, "usr_a", &["storage:write"]).await;
    let r = with_pat(&l, &read, "PUT", "/storage/settings", Some(body.clone())).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let w = with_pat(&l, &write, "PUT", "/storage/settings", Some(body.clone())).await;
    assert_eq!(w.status, StatusCode::OK, "{}", w.body);
    let high = json!({ "quota_bytes": i64::MAX });
    assert_eq!(
        l.world
            .call(
                Who::Session("usr_a"),
                "PUT",
                "/storage/settings",
                Some(high)
            )
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let foreign =
        json!({ "agent_caps": [{ "did": "did:web:neutronid.ai:usr_b:x", "cap_bytes": 1 }] });
    assert_eq!(
        l.world
            .call(
                Who::Session("usr_a"),
                "PUT",
                "/storage/settings",
                Some(foreign)
            )
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert!(
        l.world
            .audit_actions()
            .await
            .iter()
            .any(|a| a == "storage.settings_changed")
    );
}

#[tokio::test]
async fn caps_and_quota_hold_and_agents_see_only_headroom() {
    let l = lab().await;
    let cap = json!({ "agent_caps": [{ "did": l.phone, "cap_bytes": 300 }] });
    assert_eq!(
        l.world
            .call(Who::Session("usr_a"), "PUT", "/storage/settings", Some(cap))
            .await
            .status,
        StatusCode::OK
    );
    put_id(&l, &l.phone, &[1; 200]).await;
    assert!(matches!(
        put(&l, &l.phone, &[2; 200]).await,
        Stored::OverAgentCap(100)
    ));
    put_id(&l, &l.batch, &[3; 700]).await;
    assert!(matches!(
        put(&l, &l.batch, &[4; 200]).await,
        Stored::OverQuota
    ));

    let me = l
        .world
        .call(Who::Token(&l.phone), "GET", "/storage/me", None)
        .await;
    assert_eq!(me.body["used_bytes"], 200);
    assert_eq!(me.body["cap_bytes"], 300);
    assert_eq!(me.body["cap_source"], "agent");
    assert_eq!(me.body["tenant_headroom_bytes"], 100);
    assert!(me.body.get("agents").is_none());

    let usage = l
        .world
        .call(Who::Session("usr_a"), "GET", "/storage/usage", None)
        .await;
    assert_eq!(usage.body["tenant"]["used_bytes"], 900);
    assert_eq!(usage.body["agents"][0]["did"], l.batch, "sorted by use");
    assert_eq!(
        l.world
            .call(Who::Token(&l.phone), "GET", "/storage/usage", None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_owner_branch_follows_the_credential_not_the_query() {
    let l = lab().await;
    let id = put_id(&l, &l.batch, b"batch file").await;
    let other = format!("/files?did={}", l.batch);
    assert_eq!(
        l.world
            .call(Who::Token(&l.phone), "GET", &other, None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let own = l
        .world
        .call(
            Who::Token(&l.phone),
            "GET",
            &format!("/files?did={}", l.phone),
            None,
        )
        .await;
    assert_eq!(own.body["files"], json!([]));
    let owner = l
        .world
        .call(Who::Session("usr_a"), "GET", &other, None)
        .await;
    assert_eq!(owner.body["files"][0]["blob_id"], id, "{}", owner.body);
    let read = pat(&l, "usr_a", &["storage:read"]).await;
    let none = pat(&l, "usr_a", &["mail:read"]).await;
    assert_eq!(
        with_pat(&l, &read, "GET", &other, None).await.status,
        StatusCode::OK
    );
    assert_eq!(
        with_pat(&l, &none, "GET", &other, None).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        with_pat(&l, &read, "DELETE", &format!("/files/{id}"), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        l.world
            .call(
                Who::Token(&l.phone),
                "DELETE",
                &format!("/files/{id}"),
                None
            )
            .await
            .status,
        StatusCode::NOT_FOUND,
        "another agent's file is not found"
    );
    let write = pat(&l, "usr_a", &["storage:write"]).await;
    assert_eq!(
        with_pat(&l, &write, "DELETE", &format!("/files/{id}"), None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        l.world
            .mail
            .store
            .agent_usage("usr_a", &l.batch)
            .await
            .unwrap()
            .usage
            .used(),
        0
    );
}

#[tokio::test]
async fn a_referenced_file_needs_force_and_then_reads_as_removed() {
    let l = lab().await;
    let id = put_id(&l, &l.phone, b"photo").await;
    l.world
        .allow(&l.batch, World::agent_subject(&l.phone))
        .await;
    let url = format!("https://neutronid.ai{BASE}/blobs/{id}");
    let sent = l
        .world
        .send(
            Who::Token(&l.phone),
            json!({ "to_did": l.batch, "parts": [{ "url": url }] }),
        )
        .await;
    assert_eq!(sent.status, StatusCode::CREATED, "{}", sent.body);
    let listed = l
        .world
        .call(Who::Token(&l.phone), "GET", "/files", None)
        .await;
    assert_eq!(
        listed.body["files"][0]["referenced_by"][0]["counterparty_did"],
        l.batch
    );
    let path = format!("/files/{id}");
    let busy = l
        .world
        .call(Who::Token(&l.phone), "DELETE", &path, None)
        .await;
    assert_eq!(busy.status, StatusCode::CONFLICT);
    assert_eq!(busy.body["error"], "file_in_use");
    let forced = l
        .world
        .call(
            Who::Token(&l.phone),
            "DELETE",
            &format!("{path}?force=true"),
            None,
        )
        .await;
    assert_eq!(forced.status, StatusCode::OK, "{}", forced.body);
    let mid = sent.body["id"]
        .as_str()
        .or(sent.body["message_id"].as_str())
        .unwrap()
        .to_string();
    let read = l
        .world
        .call(
            Who::Token(&l.batch),
            "GET",
            &format!("/messages/{mid}"),
            None,
        )
        .await;
    assert!(
        read.body.to_string().contains("attachment removed"),
        "{}",
        read.body
    );
    let again = l
        .world
        .send(
            Who::Token(&l.phone),
            json!({ "to_did": l.batch, "parts": [{ "url": url }] }),
        )
        .await;
    assert_eq!(
        again.status,
        StatusCode::BAD_REQUEST,
        "a deleted blob cannot be sent"
    );
}

#[tokio::test]
async fn increase_requests_flow_and_stale_approvals_fail() {
    let l = lab().await;
    let ask = |b: i64, reason: &str| {
        l.world.call(
            Who::Token(&l.phone),
            "POST",
            "/storage/requests",
            Some(json!({ "requested_cap_bytes": b, "reason": reason })),
        )
    };
    assert_eq!(ask(0, "x").await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        ask(i64::MAX, "x").await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let r = ask(600, "more\u{202E} room\u{200B}\u{0007}").await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(r.body["request"]["reason"], "more room");
    assert_eq!(ask(700, "again").await.status, StatusCode::CONFLICT);
    let id = r.body["request"]["id"].as_str().unwrap().to_string();

    let approve = format!("/storage/requests/{id}/approve");
    assert_eq!(
        l.world
            .call(Who::Token(&l.phone), "POST", &approve, None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    for verb in ["", "/approve", "/deny"] {
        let p = format!("/storage/requests/{id}{verb}");
        let m = if verb.is_empty() { "GET" } else { "POST" };
        assert_eq!(
            l.world
                .call(Who::Session("usr_b"), m, &p, None)
                .await
                .status,
            StatusCode::NOT_FOUND,
            "{p}"
        );
    }
    let cap = json!({ "agent_caps": [{ "did": l.phone, "cap_bytes": 50 }] });
    l.world
        .call(Who::Session("usr_a"), "PUT", "/storage/settings", Some(cap))
        .await;
    let stale = l
        .world
        .call(Who::Session("usr_a"), "POST", &approve, None)
        .await;
    assert_eq!(stale.status, StatusCode::CONFLICT);
    assert_eq!(stale.body["error"], "request_stale");
    assert_eq!(
        l.world
            .mail
            .store
            .agent_usage("usr_a", &l.phone)
            .await
            .unwrap()
            .cap_bytes,
        Some(50)
    );

    let r2 = ask(5000, "bigger").await;
    let id2 = r2.body["request"]["id"].as_str().unwrap();
    let unknown = l
        .world
        .call(
            Who::Session("usr_a"),
            "POST",
            &format!("/storage/requests/{}/approve", new_ulid()),
            Some(json!({ "cap_bytes": 0 })),
        )
        .await;
    assert_eq!(
        unknown.status,
        StatusCode::NOT_FOUND,
        "an unknown request first"
    );
    for zero in [0, -1] {
        let refused = l
            .world
            .call(
                Who::Session("usr_a"),
                "POST",
                &format!("/storage/requests/{id2}/approve"),
                Some(json!({ "cap_bytes": zero })),
            )
            .await;
        assert_eq!(
            refused.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            refused.body
        );
    }
    let ok = l
        .world
        .call(
            Who::Session("usr_a"),
            "POST",
            &format!("/storage/requests/{id2}/approve"),
            None,
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(
        ok.body["request"]["decided_cap_bytes"], 1000,
        "capped at the quota"
    );
    let actions = l.world.audit_actions().await;
    for a in ["storage.request_created", "storage.request_approved"] {
        assert!(actions.iter().any(|x| x == a), "{a}");
    }
    let r3 = ask(2000, "third").await;
    let id3 = r3.body["request"]["id"].as_str().unwrap();
    let denied = l
        .world
        .call(
            Who::Session("usr_a"),
            "POST",
            &format!("/storage/requests/{id3}/deny"),
            None,
        )
        .await;
    assert_eq!(denied.status, StatusCode::OK);
    assert_eq!(
        l.world
            .mail
            .store
            .agent_usage("usr_a", &l.phone)
            .await
            .unwrap()
            .cap_bytes,
        Some(1000)
    );
    assert_eq!(
        ask(3000, "fourth").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn fifty_concurrent_reservations_fit_exactly() {
    let l = lab().await;
    let cap = json!({ "agent_caps": [{ "did": l.phone, "cap_bytes": 30 }] });
    l.world
        .call(Who::Session("usr_a"), "PUT", "/storage/settings", Some(cap))
        .await;
    let bodies: Vec<Vec<u8>> = (0..50u8).map(|i| vec![i; 10]).collect();
    let all = bodies.iter().map(|b| put(&l, &l.phone, b));
    let stored = futures_util::future::join_all(all).await;
    let created = stored
        .iter()
        .filter(|s| matches!(s, Stored::Created(_)))
        .count();
    assert_eq!(created, 3);
    let bodies: Vec<Vec<u8>> = (0..50u8).map(|i| vec![i; 100]).collect();
    let all = bodies.iter().map(|b| put(&l, &l.batch, b));
    let stored = futures_util::future::join_all(all).await;
    let created = stored
        .iter()
        .filter(|s| matches!(s, Stored::Created(_)))
        .count();
    assert_eq!(created, 9, "the tenant quota of 1000 holds 30 + 9 x 100");
}

#[tokio::test]
async fn drift_is_overwritten_from_the_rows() {
    let l = lab().await;
    put_id(&l, &l.phone, &[1; 100]).await;
    sqlx::query("UPDATE mail.tenant_file_usage SET db_bytes = 999, reserved_bytes = 7")
        .execute(&l.world.pool)
        .await
        .unwrap();
    let changed = l.world.mail.store.recompute_usage("usr_a").await.unwrap();
    assert!(changed > 0);
    let t = l.world.mail.store.tenant_usage("usr_a").await.unwrap();
    assert_eq!((t.db_bytes, t.reserved_bytes, t.db_files), (100, 0, 1));
}

#[tokio::test]
async fn an_eighty_percent_crossing_notifies_once_until_rearmed() {
    let l = lab().await;
    let events = || async { l.world.events("storage.threshold").await.len() };
    let a = put_id(&l, &l.phone, &[1; 810]).await;
    assay_mail::files::notify::after_change(&l.world.mail, "usr_a", &l.phone).await;
    assert_eq!(events().await, 1);
    put_id(&l, &l.phone, &[2; 10]).await;
    assay_mail::files::notify::after_change(&l.world.mail, "usr_a", &l.phone).await;
    assert_eq!(events().await, 1, "no second event while above the level");
    l.world
        .call(Who::Token(&l.phone), "DELETE", &format!("/files/{a}"), None)
        .await;
    let _ = put_id(&l, &l.phone, &[3; 800]).await;
    assay_mail::files::notify::after_change(&l.world.mail, "usr_a", &l.phone).await;
    assert_eq!(events().await, 2, "re-armed below 75%");
}

#[tokio::test]
async fn the_fifth_crossing_in_a_day_is_audited_but_not_notified() {
    let l = lab().await;
    for round in 0..5u8 {
        let id = put_id(&l, &l.phone, &[round; 850]).await;
        l.world
            .call(
                Who::Token(&l.phone),
                "DELETE",
                &format!("/files/{id}"),
                None,
            )
            .await;
    }
    assert_eq!(l.world.events("storage.threshold").await.len(), 4);
    let audited = l
        .world
        .audit_actions()
        .await
        .iter()
        .filter(|a| *a == "storage.threshold")
        .count();
    assert_eq!(audited, 5);
}

#[tokio::test]
async fn the_agent_list_holds_only_real_agents() {
    let l = lab().await;
    put_id(&l, &l.phone, b"x").await;
    let usage = l
        .world
        .call(Who::Session("usr_a"), "GET", "/storage/usage", None)
        .await;
    let dids: Vec<&str> = usage.body["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["did"].as_str().unwrap())
        .collect();
    assert_eq!(dids, [l.phone.as_str()], "no empty-DID row");
}

#[tokio::test]
async fn requests_and_decisions_are_published_for_delivery() {
    let l = lab().await;
    let ask = |b: i64| {
        l.world.call(
            Who::Token(&l.phone),
            "POST",
            "/storage/requests",
            Some(json!({ "requested_cap_bytes": b, "reason": "r" })),
        )
    };
    let id = ask(600).await.body["request"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let created = l.world.events("storage.request_created").await;
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].payload["audience"], json!(["owner"]));
    l.world
        .call(
            Who::Session("usr_a"),
            "POST",
            &format!("/storage/requests/{id}/deny"),
            None,
        )
        .await;
    let id2 = ask(700).await.body["request"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let cap = json!({ "agent_caps": [{ "did": l.phone, "cap_bytes": 50 }] });
    l.world
        .call(Who::Session("usr_a"), "PUT", "/storage/settings", Some(cap))
        .await;
    l.world
        .call(
            Who::Session("usr_a"),
            "POST",
            &format!("/storage/requests/{id2}/approve"),
            None,
        )
        .await;
    let decided: Vec<String> = l
        .world
        .events("storage.request_decided")
        .await
        .iter()
        .map(|e| e.payload["decision"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(decided, ["denied", "withdrawn"]);
    assert!(
        l.world
            .audit_actions()
            .await
            .iter()
            .any(|a| a == "storage.request_withdrawn")
    );
}

#[tokio::test]
async fn database_tier_downloads_are_audited() {
    let l = lab().await;
    let id = put_id(&l, &l.phone, b"db file").await;
    let r = l
        .world
        .call(Who::Token(&l.phone), "GET", &format!("/blobs/{id}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(
        l.world
            .audit_actions()
            .await
            .iter()
            .any(|a| a == "files.download")
    );
}

#[tokio::test]
async fn a_storage_read_token_sees_no_mail_metadata() {
    let l = lab().await;
    let id = put_id(&l, &l.phone, b"shared").await;
    l.world
        .allow(&l.batch, World::agent_subject(&l.phone))
        .await;
    let url = format!("https://neutronid.ai{BASE}/blobs/{id}");
    l.world
        .send(
            Who::Token(&l.phone),
            json!({ "to_did": l.batch, "parts": [{ "url": url }] }),
        )
        .await;
    let only = pat(&l, "usr_a", &["storage:read"]).await;
    let both = pat(&l, "usr_a", &["storage:read", "mail:read"]).await;
    let refs = |r: &common::Reply| {
        r.body["files"][0]["referenced_by"]
            .as_array()
            .unwrap()
            .len()
    };
    assert_eq!(refs(&with_pat(&l, &only, "GET", "/files", None).await), 0);
    assert_eq!(refs(&with_pat(&l, &both, "GET", "/files", None).await), 1);
    assert_eq!(
        refs(
            &l.world
                .call(Who::Session("usr_a"), "GET", "/files", None)
                .await
        ),
        1
    );
}

#[tokio::test]
async fn bodies_are_read_only_after_authentication() {
    let l = lab().await;
    for (m, p) in [
        ("POST", "/uploads"),
        ("PUT", "/storage/settings"),
        ("POST", "/storage/requests"),
    ] {
        let r = l
            .world
            .call(Who::Nobody, m, p, Some(json!("not an object")))
            .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{m} {p}: {}", r.body);
    }
}

#[tokio::test]
async fn an_unauthenticated_caller_is_refused_before_its_body_arrives() {
    use tower::ServiceExt;
    let l = lab().await;
    for (m, p) in [
        ("POST", "/uploads"),
        ("PUT", "/storage/settings"),
        ("POST", "/storage/requests"),
    ] {
        let never = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
        let req = axum::http::Request::builder()
            .method(m)
            .uri(format!("{BASE}{p}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from_stream(never))
            .unwrap();
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            l.world.app.clone().oneshot(req),
        )
        .await
        .unwrap_or_else(|_| panic!("{m} {p} waited for the body before authenticating"))
        .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{m} {p}");
    }
}

#[tokio::test]
async fn a_storage_write_token_deletes_without_seeing_message_ids() {
    let l = lab().await;
    let id = put_id(&l, &l.phone, b"shared").await;
    l.world
        .allow(&l.batch, World::agent_subject(&l.phone))
        .await;
    let url = format!("https://neutronid.ai{BASE}/blobs/{id}");
    let sent = l
        .world
        .send(
            Who::Token(&l.phone),
            json!({ "to_did": l.batch, "parts": [{ "url": url }] }),
        )
        .await;
    assert_eq!(sent.status, StatusCode::CREATED, "{}", sent.body);
    let path = format!("/files/{id}");
    let only = pat(&l, "usr_a", &["storage:write"]).await;
    let busy = with_pat(&l, &only, "DELETE", &path, None).await;
    assert_eq!(busy.status, StatusCode::CONFLICT);
    assert_eq!(busy.body["message_count"], 1, "{}", busy.body);
    assert!(busy.body.get("message_ids").is_none(), "{}", busy.body);
    let both = pat(&l, "usr_a", &["storage:write", "mail:read"]).await;
    let busy = with_pat(&l, &both, "DELETE", &path, None).await;
    assert_eq!(busy.body["message_ids"].as_array().map(Vec::len), Some(1));
    let forced = with_pat(&l, &only, "DELETE", &format!("{path}?force=true"), None).await;
    assert_eq!(forced.status, StatusCode::OK, "{}", forced.body);
    assert_eq!(forced.body["removed_from_count"], 1, "{}", forced.body);
    assert!(forced.body.get("removed_from").is_none(), "{}", forced.body);
}

#[tokio::test]
async fn database_tier_downloads_are_audited_once_per_viewer_and_hour() {
    let l = lab().await;
    let id = put_id(&l, &l.phone, b"db file").await;
    for _ in 0..3 {
        let r = l
            .world
            .call(Who::Token(&l.phone), "GET", &format!("/blobs/{id}"), None)
            .await;
        assert_eq!(r.status, StatusCode::OK);
    }
    let rows = l
        .world
        .audit_actions()
        .await
        .iter()
        .filter(|a| *a == "files.download")
        .count();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn a_database_tier_download_survives_a_broken_audit_window() {
    let l = lab().await;
    let id = put_id(&l, &l.phone, b"db file").await;
    sqlx::query("DROP TABLE mail.file_rate")
        .execute(&l.world.pool)
        .await
        .unwrap();
    let r = l
        .world
        .call(Who::Token(&l.phone), "GET", &format!("/blobs/{id}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(
        l.world
            .audit_actions()
            .await
            .iter()
            .any(|a| a == "files.download")
    );
}
