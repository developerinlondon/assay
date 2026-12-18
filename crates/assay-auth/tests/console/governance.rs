//! The chained audit: verification, tamper detection, signed heads,
//! rollups, retention and the export sink.

use super::*;
use assay_auth::console::store::AuditRecord;
use std::sync::Arc;

type Deliveries = Arc<std::sync::Mutex<Vec<(axum::http::HeaderMap, Vec<u8>)>>>;

fn row(tenant: &str, id: &str, at: f64, key: Option<&str>) -> AuditRecord {
    AuditRecord {
        id: id.into(),
        tenant_id: tenant.into(),
        created_at: at,
        last_at: at,
        kind: "token".into(),
        action: "agent.token_exchange".into(),
        outcome: "denied".into(),
        actor: "did:x".into(),
        agent_did: None,
        key_id: None,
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

async fn verify(l: &Lab, body: Value) -> Value {
    let r = l
        .call(
            "POST",
            "/api/audit/verify",
            Auth::Session(OWNER),
            Some(body),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    r.body
}

#[tokio::test]
async fn verify_detects_a_changed_or_missing_row_and_checks_signed_heads() {
    let l = with_third().await;
    let store = l.ctx.console.as_ref().unwrap();
    for i in 0..5 {
        store
            .append_audit(&row(OWNER, &format!("r{i}"), 1000.0 + i as f64, None), None)
            .await
            .unwrap();
    }
    let good = verify(&l, json!({})).await;
    assert_eq!(good["ok"], true, "{good}");
    assert_eq!(good["checked"], 6);
    assert_eq!(good["head"]["seq"], 6);
    let signed = good["signed_head"].as_str().unwrap().to_string();
    let r3 = store.audit_chain(OWNER, 2, 1).await.unwrap()[0].clone();

    let again = verify(
        &l,
        json!({ "signed_head": signed, "expect": { "seq": 3, "hash": r3.hash } }),
    )
    .await;
    assert_eq!(again["ok"], true);
    assert_eq!(again["signed_head_valid"], true);
    assert_eq!(again["expect_matched"], true);
    assert!(again["trust_anchor"].as_str().is_some());

    sqlx::query("UPDATE auth.tenant_audit SET detail = '{\"n\":2}' WHERE id = 'r2'")
        .execute(&l.pool)
        .await
        .unwrap();
    let tampered = verify(&l, json!({})).await;
    assert_eq!(tampered["ok"], false);
    assert_eq!(tampered["first_bad_seq"], 3);

    sqlx::query("UPDATE auth.tenant_audit SET detail = '{\"n\":1}' WHERE id = 'r2'")
        .execute(&l.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE auth.tenant_audit SET prev_hash = 'f00' WHERE id = 'r4'")
        .execute(&l.pool)
        .await
        .unwrap();
    assert_eq!(
        verify(&l, json!({})).await["ok"],
        false,
        "a broken link is caught"
    );
    sqlx::query("UPDATE auth.tenant_audit SET prev_hash = (SELECT hash FROM auth.tenant_audit WHERE id = 'r3') WHERE id = 'r4'")
        .execute(&l.pool)
        .await
        .unwrap();
    assert_eq!(verify(&l, json!({})).await["ok"], true);
    sqlx::query("DELETE FROM auth.tenant_audit WHERE id = 'r3'")
        .execute(&l.pool)
        .await
        .unwrap();
    let gap = verify(&l, json!({})).await;
    assert_eq!(gap["ok"], false, "a missing row breaks the chain");

    let forged = l
        .call(
            "POST",
            "/api/audit/verify",
            Auth::Session(OWNER),
            Some(json!({ "signed_head": "e30.e30.sig" })),
        )
        .await;
    assert_eq!(forged.status, StatusCode::BAD_REQUEST);
    let member = l
        .call(
            "POST",
            "/api/audit/verify",
            Auth::Session(STRANGER),
            Some(json!({})),
        )
        .await;
    assert_eq!(
        member.body["checked"].as_i64().unwrap_or(0),
        1,
        "another tenant verifies only its own chain: the check of its own call"
    );
}

#[tokio::test]
async fn concurrent_appends_get_unique_contiguous_seqs() {
    let l = console_lab().await;
    let store = l.ctx.console.clone().unwrap();
    let mut tasks = Vec::new();
    for i in 0..20 {
        let s = Arc::clone(&store);
        tasks.push(tokio::spawn(async move {
            s.append_audit(&row(OWNER, &format!("c{i}"), 2000.0 + i as f64, None), None)
                .await
                .unwrap()
        }));
    }
    let mut seqs: Vec<i64> = Vec::new();
    for t in tasks {
        seqs.push(t.await.unwrap().unwrap());
    }
    seqs.sort();
    assert_eq!(seqs, (1..=20).collect::<Vec<_>>());
    assert_eq!(verify(&l, json!({})).await["ok"], true);
}

#[tokio::test]
async fn a_closed_collapse_window_is_sealed_by_a_chained_rollup() {
    let l = console_lab().await;
    let store = l.ctx.console.as_ref().unwrap();
    assert!(
        store
            .append_audit(&row(OWNER, "d1", 100.0, Some("k")), Some(60.0))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .append_audit(&row(OWNER, "d2", 110.0, Some("k")), Some(60.0))
            .await
            .unwrap()
            .is_none()
    );
    store
        .append_audit(&row(OWNER, "d3", 500.0, Some("k")), Some(60.0))
        .await
        .unwrap();
    let chain = store.audit_chain(OWNER, 0, 10).await.unwrap();
    let actions: Vec<&str> = chain.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "agent.token_exchange",
            "audit.rollup",
            "agent.token_exchange"
        ]
    );
    assert_eq!(chain[1].detail["count"], 2);
    assert_eq!(verify(&l, json!({})).await["ok"], true);
}

#[tokio::test]
async fn retention_decreases_wait_and_pruning_keeps_the_chain_verifiable() {
    let l = console_lab().await;
    let store = l.ctx.console.as_ref().unwrap();
    store
        .append_audit(&row(OWNER, "old1", 1.0, None), None)
        .await
        .unwrap();
    store
        .append_audit(&row(OWNER, "old2", 2.0, None), None)
        .await
        .unwrap();
    let up = l
        .call(
            "PUT",
            "/api/audit/retention",
            Auth::Session(OWNER),
            Some(json!({ "days": 400 })),
        )
        .await;
    assert_eq!(up.body["retention_days"], 400);
    let down = l
        .call(
            "PUT",
            "/api/audit/retention",
            Auth::Session(OWNER),
            Some(json!({ "days": 30 })),
        )
        .await;
    assert_eq!(down.body["retention_days"], 400, "a decrease waits");
    assert_eq!(down.body["pending_days"], 30);
    for bad in [29, 3651] {
        let r = l
            .call(
                "PUT",
                "/api/audit/retention",
                Auth::Session(OWNER),
                Some(json!({ "days": bad })),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
    }
    let cancel = l
        .call(
            "DELETE",
            "/api/audit/retention/pending",
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(cancel.status, StatusCode::OK);
    l.call(
        "PUT",
        "/api/audit/retention",
        Auth::Session(OWNER),
        Some(json!({ "days": 30 })),
    )
    .await;
    sqlx::query("UPDATE auth.audit_settings SET pending_at = 1")
        .execute(&l.pool)
        .await
        .unwrap();

    store
        .append_audit(&row(OWNER, "new1", now() as f64, None), None)
        .await
        .unwrap();
    let before = store.audit_head(OWNER).await.unwrap().unwrap();
    let deleted = assay_auth::console::governance::retention::retention_pass(&l.ctx)
        .await
        .unwrap();
    assert!(deleted >= 2, "{deleted}");
    let head = store.audit_head(OWNER).await.unwrap().unwrap();
    assert!(
        head.anchor_seq > 0 && head.seq > before.seq,
        "anchor moved, prune row chained"
    );
    let report = verify(&l, json!({})).await;
    assert_eq!(report["ok"], true, "{report}");
    let pruned = audit(&l, Auth::Session(OWNER), "?q=audit.retention.prune").await;
    assert_eq!(pruned.len(), 1);
    let changed = audit(&l, Auth::Session(OWNER), "?q=audit.retention.change").await;
    assert!(!changed.is_empty(), "the applied decrease is in the chain");
}

#[tokio::test]
async fn pruning_never_passes_an_undelivered_sink_cursor_within_grace() {
    let l = console_lab().await;
    let store = l.ctx.console.as_ref().unwrap();
    let recent_but_expired = now() as f64 - 40.0 * 86_400.0;
    store
        .append_audit(&row(OWNER, "s1", recent_but_expired, None), None)
        .await
        .unwrap();
    store
        .put_audit_settings(&assay_auth::console::audit_store::AuditSettings {
            tenant_id: OWNER.into(),
            retention_days: 30,
            pending_days: None,
            pending_at: None,
            updated_at: 0.0,
        })
        .await
        .unwrap();
    store
        .put_audit_sink(&assay_auth::console::audit_store::AuditSink {
            tenant_id: OWNER.into(),
            url: "https://sink.example/".into(),
            secret_enc: "x".into(),
            cursor_seq: 0,
            created_at: 0.0,
            updated_at: 0.0,
            last_ok_at: None,
            last_error_at: None,
            last_error: None,
            last_test_at: None,
        })
        .await
        .unwrap();
    assay_auth::console::governance::retention::retention_pass(&l.ctx)
        .await
        .unwrap();
    assert_eq!(
        store.audit_head(OWNER).await.unwrap().unwrap().anchor_seq,
        0,
        "undelivered rows stay"
    );
    store
        .sink_progress(OWNER, Some(1), None, 0.0)
        .await
        .unwrap();
    assay_auth::console::governance::retention::retention_pass(&l.ctx)
        .await
        .unwrap();
    assert_eq!(
        store.audit_head(OWNER).await.unwrap().unwrap().anchor_seq,
        1,
        "delivered rows go"
    );
}

#[tokio::test]
async fn the_sink_needs_an_outbound_key_and_signs_each_batch() {
    use axum::routing::post;
    let l = console_lab().await;
    let r = l
        .call(
            "PUT",
            "/api/audit/sink",
            Auth::Session(OWNER),
            Some(json!({ "url": "https://sink.example/" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);

    let hits: Deliveries = Arc::default();
    let seen = Arc::clone(&hits);
    let app = axum::Router::new().route(
        "/sink",
        post(move |h: axum::http::HeaderMap, raw: axum::body::Bytes| {
            let seen = Arc::clone(&seen);
            async move {
                seen.lock().unwrap().push((h, raw.to_vec()));
                StatusCode::OK
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sink", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let origin = url.trim_end_matches("/sink").to_string();
    let outbound = assay_auth::outbound::Outbound {
        guard: assay_auth::outbound::Guard::new(&[origin]),
        secrets: assay_auth::outbound::SecretBox::new([7u8; 32]),
    };
    let mut ctx = l.ctx.clone();
    ctx.outbound = Some(Arc::new(outbound.clone()));
    let store = ctx.console.as_ref().unwrap();
    for i in 0..3 {
        store
            .append_audit(&row(OWNER, &format!("e{i}"), 3000.0 + i as f64, None), None)
            .await
            .unwrap();
    }
    let secret = assay_auth::outbound::sign::new_secret();
    store
        .put_audit_sink(&assay_auth::console::audit_store::AuditSink {
            tenant_id: OWNER.into(),
            url: url.clone(),
            secret_enc: outbound
                .secrets
                .seal(&assay_auth::console::governance::sink::aad(OWNER), &secret)
                .unwrap(),
            cursor_seq: 0,
            created_at: 0.0,
            updated_at: 0.0,
            last_ok_at: None,
            last_error_at: None,
            last_error: None,
            last_test_at: None,
        })
        .await
        .unwrap();
    assert_eq!(
        assay_auth::console::governance::sink::sink_pass(&ctx)
            .await
            .unwrap(),
        4
    );
    let (headers, raw) = hits.lock().unwrap()[0].clone();
    let body: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(headers["webhook-id"], format!("audit_{OWNER}_1_4").as_str());
    assert_eq!(body["events"].as_array().unwrap().len(), 4);
    assert!(body["signed_head"].as_str().is_some());
    let ts: i64 = headers["webhook-timestamp"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(assay_auth::outbound::sign::verify(
        &secret,
        headers["webhook-id"].to_str().unwrap(),
        ts,
        &raw,
        headers["webhook-signature"].to_str().unwrap()
    ));
    assert_eq!(
        store.audit_sink(OWNER).await.unwrap().unwrap().cursor_seq,
        4,
        "cursor moved on 2xx"
    );
    assert_eq!(
        assay_auth::console::governance::sink::sink_pass(&ctx)
            .await
            .unwrap(),
        0,
        "nothing new"
    );
}

#[tokio::test]
async fn agent_lifecycle_events_join_the_chain_under_the_acting_user() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let path = format!("/api/agent-instances/{}", a.id);
    let code = l.issue_code(OWNER, &a.id, json!({})).await;
    assert_eq!(code.status, StatusCode::CREATED, "{:?}", code.body);
    for (method, uri, body) in [
        ("DELETE", format!("{path}/reenrol-code"), None),
        (
            "PATCH",
            path.clone(),
            Some(json!({ "description": "files reports" })),
        ),
        (
            "POST",
            format!("{path}/rotate-key"),
            Some(
                json!({ "public_key": lab::public(&ed25519_dalek::SigningKey::from_bytes(&[9; 32])) }),
            ),
        ),
    ] {
        let r = l.call(method, &uri, Auth::Session(OWNER), body).await;
        assert!(r.status.is_success(), "{method} {uri}: {:?}", r.body);
    }
    let key = l
        .ctx
        .agent_identity
        .as_ref()
        .unwrap()
        .list_keys(&a.id)
        .await
        .unwrap();
    let live = key.iter().find(|k| k.is_active()).unwrap();
    assert!(l.revoke(OWNER, &a.id, &live.key_id).await.is_success());

    let unchained: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth.tenant_audit WHERE tenant_id = ? AND seq IS NULL",
    )
    .bind(OWNER)
    .fetch_one(&l.pool)
    .await
    .unwrap();
    assert_eq!(unchained, 0, "every row is on the chain");
    let chain = l
        .ctx
        .console
        .as_ref()
        .unwrap()
        .audit_chain(OWNER, 0, 100)
        .await
        .unwrap();
    for action in [
        "reenrol_code.issued",
        "reenrol_code.voided",
        "profile.updated",
        "key.replaced_by_owner",
        "key.revoked",
    ] {
        let row = chain
            .iter()
            .find(|r| r.action == action)
            .unwrap_or_else(|| panic!("{action} is chained, so the sink exports it"));
        assert_eq!(row.actor, format!("user:{OWNER}"), "{action}");
    }
    let v = verify(&l, json!({})).await;
    assert_eq!(v["ok"], true, "{v}");
}
