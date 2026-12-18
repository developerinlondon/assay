//! Regression tests from the security review of agent profiles and key
//! rotation. Each pins the fixed behaviour of one finding or one guard
//! that no other test reached.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-jwt",
    feature = "auth-session"
))]

mod common;
#[path = "lifecycle/lab.rs"]
mod lab;

use axum::http::StatusCode;
use ed25519_dalek::SigningKey;
use lab::*;
use serde_json::{Value, json};

const PRIVATE_URL: &str = "http://10.0.0.5:8790/hooks/T0/secret-path";

async fn owner_patch(l: &Lab, id: &str, body: Value) -> Reply {
    l.call(
        "PATCH",
        &format!("/api/agent-instances/{id}"),
        Auth::Session(OWNER),
        Some(body),
    )
    .await
}

async fn record(l: &Lab, id: &str) -> Value {
    l.call(
        "GET",
        &format!("/api/agent-instances/{id}"),
        Auth::Session(OWNER),
        None,
    )
    .await
    .body
}

async fn set_status(l: &Lab, id: &str, status: &str) {
    let r = l
        .call(
            "POST",
            &format!("/api/agent-instances/{id}/status"),
            Auth::Session(OWNER),
            Some(json!({ "status": status })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
}

async fn code(l: &Lab, id: &str) -> String {
    let r = l.issue_code(OWNER, id, json!({ "ttl_secs": 86400 })).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    r.body["code"].as_str().unwrap().to_string()
}

async fn events(l: &Lab, id: &str, query: &str) -> Reply {
    l.call(
        "GET",
        &format!("/api/agent-instances/{id}/events?{query}"),
        Auth::Session(OWNER),
        None,
    )
    .await
}

fn endpoints_path(agent: &Agent) -> String {
    let (tenant, slug) = did_parts(&agent.did);
    format!("/api/services/{tenant}/{slug}/endpoints")
}

#[tokio::test]
async fn f1_a_plain_agent_has_no_endpoints_even_for_a_self_subscribed_tenant() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let set = owner_patch(
        &l,
        &a.id,
        json!({ "service_endpoints": [{ "name": "broker", "url": PRIVATE_URL }] }),
    )
    .await;
    assert_eq!(set.status, StatusCode::OK);
    assert_eq!(set.body["kind"], json!("agent"));
    let (tenant, slug) = did_parts(&a.did);
    let install = l
        .call(
            "POST",
            &format!("/api/services/{tenant}/{slug}/install"),
            Auth::Session(STRANGER),
            Some(json!({})),
        )
        .await;
    assert_eq!(
        install.status,
        StatusCode::NOT_FOUND,
        "a plain agent takes no subscriptions"
    );
    for who in [Auth::Session(STRANGER), Auth::Session(OWNER)] {
        let r = l.call("GET", &endpoints_path(&a), who, None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        assert!(!r.body.to_string().contains("10.0.0.5"));
    }
}

#[tokio::test]
async fn f1_endpoints_refuse_the_admin_key_and_revoked_services() {
    let l = lab().await;
    let svc = l.agent(OWNER, "Svc", 1).await;
    owner_patch(
        &l,
        &svc.id,
        json!({ "kind": "service", "service_endpoints": [{ "name": "b", "url": PRIVATE_URL }] }),
    )
    .await;
    let path = endpoints_path(&svc);
    let admin = l.call("GET", &path, Auth::Bearer(ADMIN_KEY), None).await;
    assert_eq!(admin.status, StatusCode::FORBIDDEN);
    assert_eq!(
        l.call("GET", &path, Auth::Session(OWNER), None)
            .await
            .status,
        StatusCode::OK
    );
    set_status(&l, &svc.id, "revoked").await;
    assert_eq!(
        l.call("GET", &path, Auth::Session(OWNER), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn f2_owner_key_replacement_voids_outstanding_codes() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let code = code(&l, &a.id).await;
    let owner_key = SigningKey::from_bytes(&[7; 32]);
    let replaced = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/rotate-key", a.id),
            Auth::Session(OWNER),
            Some(json!({ "public_key": public(&owner_key) })),
        )
        .await;
    assert_eq!(replaced.status, StatusCode::OK);
    let attacker = SigningKey::from_bytes(&[66; 32]);
    assert_eq!(
        l.reenrol(&a.did, &code, &attacker).await.status,
        StatusCode::FORBIDDEN
    );
    let owner_token = l.token(&a.did, &owner_key).await;
    assert_eq!(l.gate(&a, &owner_token).await, StatusCode::OK);
}

#[tokio::test]
async fn f2_key_revoke_status_change_and_delete_void_codes() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let attacker = SigningKey::from_bytes(&[66; 32]);

    let c1 = code(&l, &a.id).await;
    assert_eq!(l.revoke(OWNER, &a.id, "key-1").await, StatusCode::OK);
    assert_eq!(
        l.reenrol(&a.did, &c1, &attacker).await.status,
        StatusCode::FORBIDDEN
    );

    let c2 = code(&l, &a.id).await;
    set_status(&l, &a.id, "revoked").await;
    set_status(&l, &a.id, "active").await;
    assert_eq!(
        l.reenrol(&a.did, &c2, &attacker).await.status,
        StatusCode::FORBIDDEN
    );

    let c3 = code(&l, &a.id).await;
    let path = format!("/api/agent-instances/{}/reenrol-code", a.id);
    let stranger = l.call("DELETE", &path, Auth::Session(STRANGER), None).await;
    assert_eq!(stranger.status, StatusCode::NOT_FOUND);
    let voided = l.call("DELETE", &path, Auth::Session(OWNER), None).await;
    assert_eq!(voided.status, StatusCode::OK);
    assert_eq!(voided.body["voided"], json!(1));
    assert_eq!(
        l.reenrol(&a.did, &c3, &attacker).await.status,
        StatusCode::FORBIDDEN
    );

    let c4 = code(&l, &a.id).await;
    let machine = SigningKey::from_bytes(&[67; 32]);
    assert_eq!(
        l.reenrol(&a.did, &c4, &machine).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn f3_an_agent_patch_flood_never_reverts_the_owners_kind() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let token = l.token(&a.did, &a.key).await;
    let owner_path = format!("/api/agent-instances/{}", a.id);
    for round in 0..30 {
        let want = if round % 2 == 0 { "service" } else { "agent" };
        let flood = |n: usize| {
            l.call(
                "PATCH",
                "/api/agent-self",
                Auth::Bearer(&token),
                Some(json!({ "description": format!("r{round}-{n}") })),
            )
        };
        let owner = l.call(
            "PATCH",
            &owner_path,
            Auth::Session(OWNER),
            Some(json!({ "kind": want })),
        );
        let (f0, f1, o, f2, f3) = tokio::join!(flood(0), flood(1), owner, flood(2), flood(3));
        for r in [f0, f1, o, f2, f3] {
            assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
        }
        assert_eq!(
            record(&l, &a.id).await["kind"],
            json!(want),
            "round {round}"
        );
    }
}

#[tokio::test]
async fn f4_a_key_replaced_by_an_older_binary_fails_closed_after_migration() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let owner_key = SigningKey::from_bytes(&[7; 32]);
    sqlx::query("UPDATE auth.agent_instances SET public_key = ? WHERE id = ?")
        .bind(public(&owner_key))
        .bind(&a.id)
        .execute(&l.pool)
        .await
        .unwrap();
    assay_auth::schema::migrate_sqlite(&l.pool).await.unwrap();
    assert_eq!(
        l.exchange(&a.did, &a.key).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        l.exchange(&a.did, &owner_key).await.status,
        StatusCode::BAD_REQUEST
    );
    assert!(active_key_ids(&record(&l, &a.id).await).is_empty());

    // A healthy agent with two active keys is left alone.
    let b = l.agent(OWNER, "Bob", 2).await;
    let second = SigningKey::from_bytes(&[8; 32]);
    let keep = l
        .issue_code(OWNER, &b.id, json!({ "keep_existing_keys": true }))
        .await
        .body["code"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        l.reenrol(&b.did, &keep, &second).await.status,
        StatusCode::OK
    );
    assay_auth::schema::migrate_sqlite(&l.pool).await.unwrap();
    assert_eq!(active_key_ids(&record(&l, &b.id).await).len(), 2);
}

#[tokio::test]
async fn f5_credential_or_url_shaped_backend_names_are_refused() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let token = l.token(&a.did, &a.key).await;
    for entry in [
        json!({ "provider": "anthropic", "model": "sk-ant-api03-Zm9vYmFyYmF6cXV4Zm9vYmFy" }),
        json!({ "provider": "anthropic", "label": "http://10.0.0.5:8790/v1" }),
        json!({ "provider": "Zm9vYmFyYmF6cXV4Zm9vYmFyYmF6cXV4" }),
    ] {
        let r = l
            .call(
                "PATCH",
                "/api/agent-self",
                Auth::Bearer(&token),
                Some(json!({ "model_backends": [entry] })),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{entry}");
    }
    let (tenant, slug) = did_parts(&a.did);
    let card = l
        .call(
            "GET",
            &format!("/pub/{tenant}/{slug}/agent-card.json"),
            Auth::None,
            None,
        )
        .await;
    assert!(!card.body.to_string().contains("10.0.0.5"));
}

#[tokio::test]
async fn f6_old_events_stay_reachable_and_no_op_patches_write_nothing() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let new_key = SigningKey::from_bytes(&[42; 32]);
    assert_eq!(
        l.rotate(&a.did, "key-1", &a.key, &new_key).await.status,
        StatusCode::OK
    );
    let token = l.token(&a.did, &new_key).await;
    for n in 0..30 {
        let r = l
            .call(
                "PATCH",
                "/api/agent-self",
                Auth::Bearer(&token),
                Some(json!({ "description": format!("d{}", n % 2) })),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK);
    }
    let only = events(&l, &a.id, "event=key.rotated").await;
    assert_eq!(only.body.as_array().unwrap().len(), 1);

    let mut seen = Vec::new();
    let mut before = String::new();
    for page_no in 0.. {
        assert!(page_no < 20, "the before cursor stopped making progress");
        let page = events(&l, &a.id, &format!("limit=7&before={before}"))
            .await
            .body;
        let rows = page.as_array().unwrap().clone();
        if rows.is_empty() {
            break;
        }
        before = rows.last().unwrap()["id"].as_str().unwrap().to_string();
        seen.extend(
            rows.into_iter()
                .map(|e| e["event"].as_str().unwrap().to_string()),
        );
    }
    assert!(
        seen.contains(&"key.rotated".to_string()),
        "paged back to the rotation"
    );
    assert_eq!(seen.iter().filter(|e| *e == "profile.updated").count(), 30);

    for _ in 0..3 {
        l.call(
            "PATCH",
            "/api/agent-self",
            Auth::Bearer(&token),
            Some(json!({ "description": "d1" })),
        )
        .await;
    }
    let after = events(&l, &a.id, "event=profile.updated&limit=200").await;
    assert_eq!(
        after.body.as_array().unwrap().len(),
        30,
        "no-op writes are not events"
    );
}

#[tokio::test]
async fn f7_an_agent_token_cannot_set_service_endpoints() {
    let l = lab().await;
    let svc = l.agent(OWNER, "Svc", 1).await;
    owner_patch(
        &l,
        &svc.id,
        json!({ "kind": "service", "service_endpoints": [{ "name": "b", "url": "https://broker.example.com" }] }),
    )
    .await;
    let token = l.token(&svc.did, &svc.key).await;
    let hijack = l
        .call(
            "PATCH",
            "/api/agent-self",
            Auth::Bearer(&token),
            Some(json!({ "service_endpoints": [{ "name": "b", "url": "https://attacker.example.net" }] })),
        )
        .await;
    assert_eq!(hijack.status, StatusCode::FORBIDDEN);
    let seen = l
        .call("GET", &endpoints_path(&svc), Auth::Session(OWNER), None)
        .await;
    assert_eq!(
        seen.body["endpoints"][0]["url"],
        json!("https://broker.example.com")
    );
}

#[tokio::test]
async fn reenrol_needs_the_new_keys_own_signature_over_its_own_key() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let c = code(&l, &a.id).await;
    let new_key = SigningKey::from_bytes(&[50; 32]);
    let other = SigningKey::from_bytes(&[51; 32]);
    let statement = format!(
        "agentid-reenrol/v1\n{}\n{}\n{}",
        a.did,
        public(&new_key),
        now() + 120
    );
    let send = |public_key: String, signature: String| {
        l.call(
            "POST",
            "/api/agent-reenrol",
            Auth::None,
            Some(json!({
                "did": a.did, "code": c, "public_key": public_key,
                "statement": statement, "signature": signature,
            })),
        )
    };
    let wrong_signer = send(public(&new_key), sign(&other, &statement)).await;
    assert_eq!(wrong_signer.status, StatusCode::BAD_REQUEST);
    let swapped_key = send(public(&other), sign(&other, &statement)).await;
    assert_eq!(swapped_key.status, StatusCode::BAD_REQUEST);
    // Neither attempt spent the code.
    assert_eq!(l.reenrol(&a.did, &c, &new_key).await.status, StatusCode::OK);
}

#[tokio::test]
async fn an_already_active_key_cannot_be_enrolled_again() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let keep = l
        .issue_code(OWNER, &a.id, json!({ "keep_existing_keys": true }))
        .await
        .body["code"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        l.reenrol(&a.did, &keep, &a.key).await.status,
        StatusCode::CONFLICT
    );
    let second = SigningKey::from_bytes(&[9; 32]);
    assert_eq!(
        l.reenrol(&a.did, &keep, &second).await.status,
        StatusCode::OK
    );
    let dup = l.rotate(&a.did, "key-1", &a.key, &second).await;
    assert_eq!(dup.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn engine_custodied_agents_refuse_every_key_change() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let c = code(&l, &a.id).await;
    sqlx::query("UPDATE auth.agent_instances SET custody = 'engine' WHERE id = ?")
        .bind(&a.id)
        .execute(&l.pool)
        .await
        .unwrap();
    let new_key = SigningKey::from_bytes(&[42; 32]);
    assert_eq!(
        l.rotate(&a.did, "key-1", &a.key, &new_key).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        l.reenrol(&a.did, &c, &new_key).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        l.issue_code(OWNER, &a.id, json!({})).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn descriptions_refuse_urls_and_key_shaped_text() {
    let l = lab().await;
    let a = l.agent(OWNER, "A", 1).await;
    let token = l.token(&a.did, &a.key).await;
    for text in [
        "broker http://10.0.0.5:8790/v1 key sk-ant-api03-Zm9vYmFyYmF6cXV4Zm9vYmFyYmF6",
        "see (https://internal.example/v1) for access",
        "token: ghp_abcdefghijklmnop",
        "key Zm9vYmFyYmF6cXV4Zm9vYmFyYmF6cXV4.",
    ] {
        let r = l
            .call(
                "PATCH",
                "/api/agent-self",
                Auth::Bearer(&token),
                Some(json!({ "description": text })),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{text}");
    }
    let ok = owner_patch(
        &l,
        &a.id,
        json!({ "description": "Fresh, time-limited agent desktops (Agent Chrome, Agent Desktop)" }),
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK, "{:?}", ok.body);
    let (tenant, slug) = did_parts(&a.did);
    let card = l
        .call(
            "GET",
            &format!("/pub/{tenant}/{slug}/agent-card.json"),
            Auth::None,
            None,
        )
        .await;
    let text = card.body.to_string();
    assert!(
        !text.contains("sk-ant-api03") && !text.contains("10.0.0.5"),
        "{text}"
    );
}
