//! Who may call the console, personal access tokens, self-service sessions
//! and passkeys, the tenant audit feed, subscription pause, agent last-seen
//! and connected OAuth clients.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-oidc-provider",
    feature = "auth-zanzibar"
))]

#[path = "console/agents/agent_lookup.rs"]
mod agent_lookup;
mod common;
#[path = "console/deletion.rs"]
mod deletion;
#[path = "console/harness.rs"]
mod harness;
#[path = "lifecycle/lab.rs"]
mod lab;
#[path = "console/signin/methods.rs"]
mod methods;
#[path = "console/profile.rs"]
mod profile;
#[path = "console/agents/service_tokens.rs"]
mod service_tokens;

use assay_auth::store::{PasskeyCred, Session};
use axum::http::StatusCode;
use harness::*;
use lab::{ADMIN_KEY, Auth, OWNER, STRANGER, now};
use serde_json::json;

#[tokio::test]
async fn only_the_owner_session_or_a_scoped_token_gets_in() {
    let l = console_lab().await;
    let agent = l.agent(OWNER, "ada", 1).await;
    let machine = l.token(&agent.did, &agent.key).await;
    let r = l.call("GET", "/api/groups", Auth::None, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    for (who, label, refused) in [
        (ADMIN_KEY, "admin key", StatusCode::FORBIDDEN),
        (machine.as_str(), "agent token", StatusCode::NOT_FOUND),
    ] {
        let r = l.call("GET", "/api/groups", Auth::Bearer(who), None).await;
        assert_eq!(r.status, refused, "{label}");
        let r = l.call("GET", "/api/audit", Auth::Bearer(who), None).await;
        assert_eq!(r.status, refused, "{label}");
    }
}

#[tokio::test]
async fn a_token_does_only_what_its_scopes_say() {
    let l = console_lab().await;
    let token = pat(&l, OWNER, &["grants:read"]).await;
    assert!(token.starts_with("aid_pat_"));
    let r = l
        .call("GET", "/api/groups", Auth::Bearer(&token), None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        group(&l, Auth::Bearer(&token), "ops").await,
        StatusCode::FORBIDDEN
    );
    let r = l
        .call("GET", "/api/audit", Auth::Bearer(&token), None)
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "no audit:read");
    for path in [
        "/api/me/tokens",
        "/api/me/sessions",
        "/api/me/passkeys",
        "/api/me/clients",
    ] {
        let r = l.call("GET", path, Auth::Bearer(&token), None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path} is session-only");
    }
    let r = l
        .call(
            "POST",
            "/api/me/tokens",
            Auth::Bearer(&token),
            Some(json!({ "name": "x", "scopes": ["grants:write"] })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a token cannot mint tokens"
    );
}

#[tokio::test]
async fn a_token_is_shown_once_stored_hashed_and_dies_on_revoke() {
    let l = console_lab().await;
    let token = pat(&l, OWNER, &["audit:read"]).await;
    let listed = l
        .call("GET", "/api/me/tokens", Auth::Session(OWNER), None)
        .await;
    let text = listed.body.to_string();
    assert!(!text.contains(&token), "list never returns the token");
    assert!(!text.contains("token_hash"));
    let id = listed.body["tokens"][0]["id"].as_str().unwrap().to_string();
    let stored: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM auth.personal_tokens")
        .fetch_all(&l.pool)
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_ne!(stored[0], token);
    assert!(!stored[0].contains(&token[8..]));

    let r = l
        .call(
            "DELETE",
            &format!("/api/me/tokens/{id}"),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "B cannot revoke A's token");
    let r = l
        .call("GET", "/api/audit", Auth::Bearer(&token), None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = l
        .call(
            "DELETE",
            &format!("/api/me/tokens/{id}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = l
        .call("GET", "/api/audit", Auth::Bearer(&token), None)
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_token_reads_only_its_owners_tenant() {
    let l = console_lab().await;
    let token = pat(&l, STRANGER, &["grants:read", "audit:read"]).await;
    group(&l, Auth::Session(OWNER), "ops").await;
    let r = l
        .call("GET", "/api/groups", Auth::Bearer(&token), None)
        .await;
    assert_eq!(r.body["groups"], json!([]));
    assert!(
        audit(&l, Auth::Bearer(&token), "?kind=group")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn sessions_are_named_by_handle_and_scoped_to_their_user() {
    let l = console_lab().await;
    let t = now() as f64;
    l.ctx
        .sessions
        .create(&Session {
            id: "sess_laptop".into(),
            user_id: OWNER.into(),
            csrf_token: "c".into(),
            created_at: t,
            expires_at: t + 3600.0,
            ip_hash: None,
            user_agent_hash: None,
        })
        .await
        .unwrap();
    let r = l
        .call("GET", "/api/me/sessions", Auth::Session(OWNER), None)
        .await;
    let rows = r.body["sessions"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 2);
    assert!(!r.body.to_string().contains("sess_"), "ids are secrets");
    let other = rows.iter().find(|s| s["current"] == false).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = l
        .call(
            "DELETE",
            &format!("/api/me/sessions/{other}"),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "B cannot end A's session");
    let r = l
        .call("DELETE", "/api/me/sessions", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.body["revoked"], 1);
    assert!(l.ctx.sessions.get("sess_laptop").await.unwrap().is_none());
    let r = l
        .call("GET", "/api/me/sessions", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "the calling session survives");
}

fn passkey(id: u8) -> PasskeyCred {
    PasskeyCred {
        credential_id: vec![id; 16],
        public_key: vec![1, 2, 3],
        sign_count: 0,
        transports: vec!["internal".into()],
        created_at: 1.0,
        passkey_json: None,
    }
}

#[tokio::test]
async fn passkeys_are_renamed_and_removed_only_by_their_user() {
    let l = console_lab().await;
    l.ctx.users.add_passkey(OWNER, &passkey(7)).await.unwrap();
    l.ctx.users.add_passkey(OWNER, &passkey(8)).await.unwrap();
    let r = l
        .call("GET", "/api/me/passkeys", Auth::Session(OWNER), None)
        .await;
    let id = r.body["passkeys"][0]["id"].as_str().unwrap().to_string();
    let path = format!("/api/me/passkeys/{id}");
    let r = l
        .call(
            "PATCH",
            &path,
            Auth::Session(STRANGER),
            Some(json!({ "name": "mine now" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = l.call("DELETE", &path, Auth::Session(STRANGER), None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = l
        .call(
            "PATCH",
            &path,
            Auth::Session(OWNER),
            Some(json!({ "name": "Laptop" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = l
        .call("GET", "/api/me/passkeys", Auth::Session(OWNER), None)
        .await;
    assert!(
        r.body["passkeys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "Laptop")
    );
    assert_eq!(
        l.call("DELETE", &path, Auth::Session(OWNER), None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    let last = l
        .call("GET", "/api/me/passkeys", Auth::Session(OWNER), None)
        .await
        .body["passkeys"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let r = l
        .call(
            "DELETE",
            &format!("/api/me/passkeys/{last}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::CONFLICT,
        "the only sign-in method stays"
    );
}

#[tokio::test]
async fn refused_exchanges_are_audited_with_their_key_and_collapse() {
    let l = console_lab().await;
    let agent = l.agent(OWNER, "ada", 1).await;
    let ok = l.exchange(&agent.did, &agent.key).await;
    assert_eq!(ok.status, StatusCode::OK);
    let wrong = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    for _ in 0..3 {
        let statement = format!("agentid-token-exchange/v1\n{}\n{}", agent.did, now() + 60);
        let r = l
            .call(
                "POST",
                "/api/agent-token",
                Auth::None,
                Some(json!({
                    "did": agent.did, "statement": statement, "key_id": "key-1",
                    "signature": lab::sign(&wrong, &statement),
                })),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
    }
    let denied = audit(&l, Auth::Session(OWNER), "?outcome=denied").await;
    assert_eq!(denied.len(), 1, "repeats collapse: {denied:?}");
    assert_eq!(denied[0]["count"], 3);
    assert_eq!(denied[0]["key_id"], "key-1");
    assert_eq!(denied[0]["agent_did"], agent.did.as_str());
    let summary = l
        .call("GET", "/api/audit/summary", Auth::Session(OWNER), None)
        .await;
    assert_eq!(summary.body["denied_24h"], 3);
    let theirs = l
        .call("GET", "/api/audit/summary", Auth::Session(STRANGER), None)
        .await;
    assert_eq!(theirs.body["denied_24h"], 0);
    let by_agent = audit(&l, Auth::Session(OWNER), &format!("?agent={}", agent.id)).await;
    assert!(
        by_agent
            .iter()
            .any(|e| e["outcome"] == "ok" && e["action"] == "agent.token_exchange")
    );
    let r = l
        .call(
            "GET",
            &format!("/api/audit?agent={}", agent.id),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "B cannot filter by A's agent id"
    );

    let instances = l
        .call("GET", "/api/agent-instances", Auth::Session(OWNER), None)
        .await;
    assert!(instances.body[0]["last_seen_at"].as_f64().is_some());
    assert_eq!(instances.body[0]["last_seen_key_id"], "key-1");
}

#[tokio::test]
async fn the_audit_feed_pages_and_exports_safe_csv() {
    let l = console_lab().await;
    for slug in ["a", "b", "c"] {
        group(&l, Auth::Session(OWNER), slug).await;
    }
    let r = l
        .call(
            "GET",
            "/api/audit?kind=group&limit=2",
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.body["events"].as_array().unwrap().len(), 2);
    let cursor = r.body["next_cursor"].as_str().unwrap().to_string();
    let r = l
        .call(
            "GET",
            &format!("/api/audit?kind=group&limit=2&cursor={cursor}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.body["events"].as_array().unwrap().len(), 1);
    assert!(r.body["next_cursor"].is_null());

    l.call(
        "PATCH",
        "/api/groups/a",
        Auth::Session(OWNER),
        Some(json!({ "name": "=cmd()" })),
    )
    .await;
    let req = axum::http::Request::builder()
        .uri("/api/audit?format=csv")
        .header("cookie", format!("assay_session=sess_{OWNER}"))
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = tower::ServiceExt::oneshot(l.app.clone(), req)
        .await
        .unwrap();
    assert_eq!(resp.headers()["content-type"], "text/csv; charset=utf-8");
    let csv = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(csv.starts_with("id,created_at,"));
    assert_eq!(csv.lines().count(), 9, "header plus four events and their four permission checks");
}

async fn entitled(l: &lab::Lab, tenant: &str, slug: &str) -> usize {
    let path = format!("/api/services/{tenant}/{slug}/entitlements");
    l.call("GET", &path, Auth::Session(STRANGER), None)
        .await
        .body["entitlements"]
        .as_array()
        .unwrap()
        .len()
}

#[tokio::test]
async fn a_paused_subscription_drops_out_of_entitlements_until_resumed() {
    let l = console_lab().await;
    let service = l.agent(STRANGER, "svc", 4).await;
    l.call(
        "PATCH",
        &format!("/api/agent-instances/{}", service.id),
        Auth::Session(STRANGER),
        Some(json!({ "kind": "service" })),
    )
    .await;
    let (tenant, slug) = lab::did_parts(&service.did);
    let r = l
        .call(
            "POST",
            &format!("/api/services/{tenant}/{slug}/install"),
            Auth::Session(OWNER),
            Some(json!({})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let id = r.body["id"].as_str().unwrap().to_string();
    assert_eq!(entitled(&l, &tenant, &slug).await, 1);
    let r = l
        .call(
            "POST",
            &format!("/api/subscriptions/{id}/pause"),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "only the subscriber pauses"
    );
    let r = l
        .call(
            "POST",
            &format!("/api/subscriptions/{id}/pause"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.body["status"], "paused");
    assert_eq!(entitled(&l, &tenant, &slug).await, 0);
    let r = l
        .call(
            "POST",
            &format!("/api/services/{tenant}/{slug}/install"),
            Auth::Session(OWNER),
            Some(json!({})),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::CONFLICT,
        "pausing is not a way to hold two subscriptions"
    );
    let r = l
        .call(
            "POST",
            &format!("/api/subscriptions/{id}/resume"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.body["status"], "active");
    assert_eq!(entitled(&l, &tenant, &slug).await, 1);
    l.call(
        "POST",
        &format!("/api/subscriptions/{id}/revoke"),
        Auth::Session(OWNER),
        None,
    )
    .await;
    let r = l
        .call(
            "POST",
            &format!("/api/subscriptions/{id}/resume"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "revoked stays revoked");
    let kinds = audit(&l, Auth::Session(OWNER), "?kind=subscription").await;
    assert_eq!(kinds.len(), 2);
}

#[tokio::test]
async fn connected_clients_are_listed_and_disconnected_per_owner() {
    let l = console_lab().await;
    let mcp = l.ctx.oidc_provider.as_ref().unwrap().mcp.as_ref().unwrap();
    let client = "https://app.example.com/client.json";
    mcp.store
        .reserve_connection(OWNER, client, "cimd", now() as f64)
        .await
        .unwrap();
    let r = l
        .call("GET", "/api/me/clients", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.body["clients"][0]["client_id"], client);
    assert_eq!(r.body["metadata_document_clients"]["live"], 1);
    let theirs = l
        .call("GET", "/api/me/clients", Auth::Session(STRANGER), None)
        .await;
    assert_eq!(theirs.body["clients"], json!([]));
    let encoded = "https%3A%2F%2Fapp.example.com%2Fclient.json";
    let r = l
        .call(
            "DELETE",
            &format!("/api/me/clients/{encoded}"),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = l
        .call(
            "DELETE",
            &format!("/api/me/clients/{encoded}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = l
        .call("GET", "/api/me/clients", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.body["clients"], json!([]));
}

#[tokio::test]
async fn a_device_code_the_owner_opened_waits_for_consent_in_their_console_only() {
    use assay_auth::oidc_provider::mcp::store::DeviceGrant;
    let l = console_lab().await;
    let mcp = l.ctx.oidc_provider.as_ref().unwrap().mcp.as_ref().unwrap();
    let t = now() as f64;
    mcp.store
        .create_device(&DeviceGrant {
            device_code_hash: "hash1".into(),
            user_code: "ABCD1234".into(),
            client_id: "https://app.example.com/client.json".into(),
            scopes: vec!["agent".into()],
            status: "pending".into(),
            subject: None,
            interval_secs: 5,
            last_poll_at: 0.0,
            created_at: t,
            expires_at: t + 600.0,
        })
        .await
        .unwrap();
    let none = l
        .call("GET", "/api/me/clients/pending", Auth::Session(OWNER), None)
        .await;
    assert_eq!(
        none.body["pending"],
        json!([]),
        "unopened codes are nobody's"
    );

    assert!(mcp.store.claim_device("ABCD1234", OWNER, t).await.unwrap());
    assert!(
        !mcp.store
            .claim_device("ABCD1234", STRANGER, t)
            .await
            .unwrap(),
        "the first owner to open a code keeps it"
    );
    let mine = l
        .call("GET", "/api/me/clients/pending", Auth::Session(OWNER), None)
        .await;
    assert_eq!(mine.status, StatusCode::OK, "{:?}", mine.body);
    assert_eq!(mine.body["pending"][0]["id"], "ABCD1234");
    let theirs = l
        .call(
            "GET",
            "/api/me/clients/pending",
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(theirs.body["pending"], json!([]));
    let refused = l
        .call(
            "POST",
            "/api/me/clients/pending/ABCD1234/deny",
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);

    let denied = l
        .call(
            "POST",
            "/api/me/clients/pending/ABCD1234/deny",
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(denied.status, StatusCode::OK, "{:?}", denied.body);
    let after = l
        .call("GET", "/api/me/clients/pending", Auth::Session(OWNER), None)
        .await;
    assert_eq!(after.body["pending"], json!([]));
    let grant = mcp
        .store
        .get_device_by_user_code("ABCD1234")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(grant.status, "denied");
}

#[tokio::test]
async fn an_unknown_key_id_from_a_stranger_is_not_written_to_the_feed() {
    let l = console_lab().await;
    let agent = l.agent(OWNER, "ada", 1).await;
    let wrong = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    let statement = format!("agentid-token-exchange/v1\n{}\n{}", agent.did, now() + 60);
    let r = l
        .call(
            "POST",
            "/api/agent-token",
            Auth::None,
            Some(json!({
                "did": agent.did, "statement": statement, "key_id": "=HYPERLINK(\"x\")",
                "signature": lab::sign(&wrong, &statement),
            })),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let denied = audit(&l, Auth::Session(OWNER), "?outcome=denied").await;
    assert_eq!(denied.len(), 1);
    assert!(denied[0]["key_id"].is_null(), "{:?}", denied[0]);
}

#[tokio::test]
async fn an_identity_event_and_its_audit_mirror_commit_together() {
    let l = console_lab().await;
    let agent = l.agent(OWNER, "ada", 1).await;
    let events = |pool: sqlx::SqlitePool| async move {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM auth.agent_identity_events")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = events(l.pool.clone()).await;
    sqlx::query("DROP TABLE auth.tenant_audit")
        .execute(&l.pool)
        .await
        .unwrap();
    let r = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/keys/key-1/revoke", agent.id),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(
        events(l.pool.clone()).await,
        before,
        "no event without its mirror"
    );
}
