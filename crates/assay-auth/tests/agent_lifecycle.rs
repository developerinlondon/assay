//! Agent runtime, profile and key changes on a stable DID, driven over
//! HTTP. Each test pins a rule an agent, its owner or an attacker relies on.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-jwt",
    feature = "auth-session"
))]

mod common;
#[path = "lifecycle/lab.rs"]
mod lab;
#[path = "lifecycle/persona.rs"]
mod persona;

use axum::http::{StatusCode, header};
use ed25519_dalek::SigningKey;
use lab::*;
use serde_json::json;

#[tokio::test]
async fn an_agent_updates_only_its_own_runtime() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let b = l.agent(OWNER, "Bob", 2).await;
    let token_a = l.token(&a.did, &a.key).await;

    let r = l
        .call(
            "PATCH",
            "/api/agent-self",
            Auth::Bearer(&token_a),
            Some(json!({
                "runtime": "codex", "transport": "a2a",
                "model_backends": [
                    { "provider": "anthropic", "model": "claude", "primary": true },
                    { "provider": "xai", "model": "grok" }
                ]
            })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["did"], json!(a.did));
    assert_eq!(r.body["harness"], json!("codex"));
    assert_eq!(r.body["runtime"], json!("codex"));
    assert_eq!(r.body["model_backends"].as_array().unwrap().len(), 2);

    let other = l
        .call(
            "GET",
            &format!("/api/agent-instances/{}", b.id),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(other.body["runtime"], json!("claude-code"));

    // No body field can retarget the update at another agent.
    let retarget = l
        .call(
            "PATCH",
            "/api/agent-self",
            Auth::Bearer(&token_a),
            Some(json!({ "did": b.did, "runtime": "codex" })),
        )
        .await;
    assert!(retarget.status.is_client_error());
    let b_after = l
        .call(
            "GET",
            &format!("/api/agent-instances/{}", b.id),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(b_after.body["runtime"], json!("claude-code"));

    let kind = l
        .call(
            "PATCH",
            "/api/agent-self",
            Auth::Bearer(&token_a),
            Some(json!({ "kind": "service" })),
        )
        .await;
    assert_eq!(kind.status, StatusCode::FORBIDDEN);

    let bad = l
        .call(
            "PATCH",
            "/api/agent-self",
            Auth::Bearer(&token_a),
            Some(json!({ "model_backends": [{ "provider": "openai", "api_key": "sk-x" }] })),
        )
        .await;
    assert!(bad.status.is_client_error());

    let anonymous = l
        .call(
            "PATCH",
            "/api/agent-self",
            Auth::None,
            Some(json!({ "runtime": "x" })),
        )
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let as_owner = l
        .call(
            "PATCH",
            "/api/agent-self",
            Auth::Session(OWNER),
            Some(json!({ "runtime": "x" })),
        )
        .await;
    assert_eq!(as_owner.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn owner_updates_are_tenant_scoped() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let uri = format!("/api/agent-instances/{}", a.id);

    let r = l
        .call(
            "PATCH",
            &uri,
            Auth::Session(OWNER),
            Some(json!({ "runtime": "aider", "kind": "service", "description": "Desktops" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["kind"], json!("service"));

    let stranger = l
        .call(
            "PATCH",
            &uri,
            Auth::Session(STRANGER),
            Some(json!({ "runtime": "codex" })),
        )
        .await;
    assert_eq!(stranger.status, StatusCode::NOT_FOUND);

    let token = l.token(&a.did, &a.key).await;
    let agent_on_owner_route = l
        .call(
            "PATCH",
            &uri,
            Auth::Bearer(&token),
            Some(json!({ "runtime": "codex" })),
        )
        .await;
    assert_eq!(agent_on_owner_route.status, StatusCode::FORBIDDEN);

    let after = l.call("GET", &uri, Auth::Session(OWNER), None).await;
    assert_eq!(after.body["runtime"], json!("aider"));
    for path in ["events", "reenrol-code"] {
        let method = if path == "events" { "GET" } else { "POST" };
        let r = l
            .call(
                method,
                &format!("{uri}/{path}"),
                Auth::Session(STRANGER),
                (method == "POST").then(|| json!({})),
            )
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        l.revoke(STRANGER, &a.id, "key-1").await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn whoami_accepts_an_agent_token() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let token = l.token(&a.did, &a.key).await;
    let r = l
        .call("GET", "/api/whoami", Auth::Bearer(&token), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["did"], json!(a.did));
    assert_eq!(r.body["principal"], json!("agent"));
    assert_eq!(r.body["instance_id"], json!(a.id));
    assert_eq!(r.body["harness"], json!("claude-code"));
    assert_eq!(r.body["key_id"], json!("key-1"));

    let garbage = l
        .call("GET", "/api/whoami", Auth::Bearer("not-a-jwt"), None)
        .await;
    assert_eq!(garbage.status, StatusCode::UNAUTHORIZED);
    let none = l.call("GET", "/api/whoami", Auth::None, None).await;
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);
    let session = l
        .call("GET", "/api/whoami", Auth::Session(OWNER), None)
        .await;
    assert_eq!(session.body["user_id"], json!(OWNER));
}

#[tokio::test]
async fn signed_rotation_keeps_the_did_and_kills_the_old_keys_tokens() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let old_token = l.token(&a.did, &a.key).await;
    assert_eq!(l.gate(&a, &old_token).await, StatusCode::OK);

    let new_key = SigningKey::from_bytes(&[42; 32]);
    let r = l.rotate(&a.did, "key-1", &a.key, &new_key).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["did"], json!(a.did));
    assert_eq!(r.body["runtime"], json!("codex"));
    let active = active_key_ids(&r.body);
    assert_eq!(active.len(), 1);
    assert_ne!(active[0], "key-1");

    // Outstanding tokens of the old key stop at once, on every path.
    assert_eq!(l.gate(&a, &old_token).await, StatusCode::UNAUTHORIZED);
    let who = l
        .call("GET", "/api/whoami", Auth::Bearer(&old_token), None)
        .await;
    assert_eq!(who.status, StatusCode::UNAUTHORIZED);
    let me = l
        .call("GET", "/api/agent-self", Auth::Bearer(&old_token), None)
        .await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED);
    let headers = {
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            format!("Bearer {old_token}").parse().unwrap(),
        );
        h
    };
    assert!(
        assay_auth::gate::require_admin_or_jwt(
            &headers,
            &l.ctx,
            &assay_auth::state::AdminApiKeys::empty()
        )
        .await
        .is_err()
    );

    assert_eq!(
        l.exchange(&a.did, &a.key).await.status,
        StatusCode::BAD_REQUEST
    );
    let fresh = l.exchange(&a.did, &new_key).await;
    assert_eq!(fresh.status, StatusCode::OK);
    assert_eq!(fresh.body["grants"], json!(["mail:send"]));
    let new_token = fresh.body["access_token"].as_str().unwrap().to_string();
    assert_eq!(l.gate(&a, &new_token).await, StatusCode::OK);

    let (tenant, slug) = did_parts(&a.did);
    let doc = l
        .call(
            "GET",
            &format!("/pub/{tenant}/{slug}/did.json"),
            Auth::None,
            None,
        )
        .await;
    assert_eq!(doc.body["id"], json!(a.did));
    let methods = doc.body["assertionMethod"].as_array().unwrap();
    assert_eq!(methods.len(), 1);
    assert_eq!(methods[0]["publicKeyJwk"]["x"], json!(public(&new_key)));
    assert_eq!(doc.body["service"][0]["agentRuntime"], json!("codex"));

    // A revoked key cannot rotate again.
    let thief = SigningKey::from_bytes(&[66; 32]);
    let again = l.rotate(&a.did, "key-1", &a.key, &thief).await;
    assert_eq!(again.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn rotation_needs_both_keys_and_the_agents_own_key() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let b = l.agent(OWNER, "Bob", 2).await;
    let new_key = SigningKey::from_bytes(&[42; 32]);

    // B's key cannot rotate A.
    let cross = l.rotate(&a.did, "key-1", &b.key, &new_key).await;
    assert_eq!(cross.status, StatusCode::BAD_REQUEST);

    // The new key must sign too: no binding a key the caller does not hold.
    let statement = format!(
        "agentid-key-rotation/v1\n{}\nkey-1\n{}\n{}",
        a.did,
        public(&new_key),
        now() + 120
    );
    let unproven = l
        .call(
            "POST",
            "/api/agent-key-rotation",
            Auth::None,
            Some(json!({
                "did": a.did, "statement": statement,
                "signature": sign(&a.key, &statement),
                "new_key_signature": sign(&b.key, &statement),
            })),
        )
        .await;
    assert_eq!(unproven.status, StatusCode::BAD_REQUEST);

    // A bearer token alone never rotates a key.
    let token = l.token(&a.did, &a.key).await;
    let with_token_only = l
        .call(
            "POST",
            "/api/agent-key-rotation",
            Auth::Bearer(&token),
            Some(json!({
                "did": a.did, "statement": statement,
                "signature": "", "new_key_signature": sign(&new_key, &statement),
            })),
        )
        .await;
    assert_eq!(with_token_only.status, StatusCode::BAD_REQUEST);

    let a_rec = l
        .call(
            "GET",
            &format!("/api/agent-instances/{}", a.id),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(active_key_ids(&a_rec.body), vec!["key-1".to_string()]);
}

#[tokio::test]
async fn a_reenrol_code_is_single_use_bound_and_expires() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let b = l.agent(OWNER, "Bob", 2).await;
    let old_token = l.token(&a.did, &a.key).await;

    let issued = l
        .issue_code(OWNER, &a.id, json!({ "runtime": "codex" }))
        .await;
    assert_eq!(issued.status, StatusCode::CREATED, "{:?}", issued.body);
    let code = issued.body["code"].as_str().unwrap().to_string();

    // Bound to A: B's DID cannot use it.
    let b_new = SigningKey::from_bytes(&[50; 32]);
    assert_eq!(
        l.reenrol(&b.did, &code, &b_new).await.status,
        StatusCode::FORBIDDEN
    );

    let machine = SigningKey::from_bytes(&[51; 32]);
    let r = l.reenrol(&a.did, &code, &machine).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["did"], json!(a.did));
    assert_eq!(r.body["runtime"], json!("codex"));
    assert_eq!(active_key_ids(&r.body).len(), 1);
    assert_eq!(l.gate(&a, &old_token).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        l.exchange(&a.did, &a.key).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(l.exchange(&a.did, &machine).await.status, StatusCode::OK);

    // Single use.
    let second = SigningKey::from_bytes(&[52; 32]);
    assert_eq!(
        l.reenrol(&a.did, &code, &second).await.status,
        StatusCode::FORBIDDEN
    );

    // Expired.
    let issued = l.issue_code(OWNER, &a.id, json!({ "ttl_secs": 60 })).await;
    let expiring = issued.body["code"].as_str().unwrap().to_string();
    sqlx::query("UPDATE auth.agent_reenrol_codes SET expires_at = 1.0 WHERE used_at IS NULL")
        .execute(&l.pool)
        .await
        .unwrap();
    assert_eq!(
        l.reenrol(&a.did, &expiring, &second).await.status,
        StatusCode::FORBIDDEN
    );

    // A newer code voids an older unused one.
    let first = l.issue_code(OWNER, &a.id, json!({})).await.body["code"]
        .as_str()
        .unwrap()
        .to_string();
    let latest = l.issue_code(OWNER, &a.id, json!({})).await.body["code"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        l.reenrol(&a.did, &first, &second).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        l.reenrol(&a.did, &latest, &second).await.status,
        StatusCode::OK
    );

    // Out-of-range ttl and a stranger's attempt are refused.
    let bad_ttl = l.issue_code(OWNER, &a.id, json!({ "ttl_secs": 5 })).await;
    assert_eq!(bad_ttl.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        l.issue_code(STRANGER, &a.id, json!({})).await.status,
        StatusCode::NOT_FOUND
    );
    let token = l.token(&a.did, &second).await;
    let agent_issues = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/reenrol-code", a.id),
            Auth::Bearer(&token),
            Some(json!({})),
        )
        .await;
    assert_eq!(agent_issues.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn two_live_runtimes_keep_separate_keys() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let code = l
        .issue_code(
            OWNER,
            &a.id,
            json!({ "keep_existing_keys": true, "runtime": "codex" }),
        )
        .await
        .body["code"]
        .as_str()
        .unwrap()
        .to_string();
    let second = SigningKey::from_bytes(&[60; 32]);
    let r = l.reenrol(&a.did, &code, &second).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let active = active_key_ids(&r.body);
    assert_eq!(active.len(), 2);
    let second_id = active.iter().find(|k| *k != "key-1").unwrap().clone();

    let token_one = l.token(&a.did, &a.key).await;
    let token_two = l.token(&a.did, &second).await;
    assert_eq!(l.revoke(OWNER, &a.id, &second_id).await, StatusCode::OK);
    assert_eq!(l.gate(&a, &token_two).await, StatusCode::UNAUTHORIZED);
    assert_eq!(l.gate(&a, &token_one).await, StatusCode::OK);

    assert_eq!(
        l.revoke(OWNER, &a.id, &second_id).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_revoked_agents_token_stops_at_the_gate() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let other = l.agent(OWNER, "Other", 2).await;
    let token = l.token(&a.did, &a.key).await;
    // Live: the gate passes, and the route then refuses a foreign service.
    assert_eq!(l.gate(&other, &token).await, StatusCode::FORBIDDEN);
    let r = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/status", a.id),
            Auth::Session(OWNER),
            Some(json!({ "status": "revoked" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let refused = l
        .call("GET", "/api/whoami", Auth::Bearer(&token), None)
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.body["error"], json!("agent instance is not active"));
    let via_gate = l
        .call(
            "GET",
            &format!("/api/agent-instances/{}", a.id),
            Auth::Bearer(&token),
            None,
        )
        .await;
    assert_eq!(
        via_gate.body["error"],
        json!("agent instance is not active")
    );
    let code = l.issue_code(OWNER, &a.id, json!({})).await;
    assert_eq!(code.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_token_without_a_key_claim_dies_on_a_later_revocation() {
    #[derive(serde::Serialize)]
    struct Claims {
        sub: String,
        iss: String,
        aud: String,
        iat: u64,
        exp: u64,
    }
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let jwt = l.ctx.jwt.as_ref().unwrap();
    let t = now() as u64 - 30;
    let unbound = jwt
        .issue(&Claims {
            sub: a.did.clone(),
            iss: jwt.issuer(),
            aud: jwt.audience().remove(0),
            iat: t,
            exp: t + 900,
        })
        .unwrap();
    assert_eq!(l.gate(&a, &unbound).await, StatusCode::OK);
    let new_key = SigningKey::from_bytes(&[42; 32]);
    assert_eq!(
        l.rotate(&a.did, "key-1", &a.key, &new_key).await.status,
        StatusCode::OK
    );
    assert_eq!(l.gate(&a, &unbound).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_token_on_the_retired_did_domain_is_refused_even_when_stored() {
    #[derive(serde::Serialize)]
    struct Claims {
        sub: String,
        iss: String,
        aud: String,
        iat: u64,
        exp: u64,
    }
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let old = a.did.replace(
        "did:web:identity.example.test:",
        "did:web:previous.example.test:",
    );
    l.exec(
        "UPDATE auth.agent_instances SET did = ? WHERE id = ?",
        &[&old, &a.id],
    )
    .await;
    let jwt = l.ctx.jwt.as_ref().unwrap();
    let t = now() as u64;
    let token = jwt
        .issue(&Claims {
            sub: old,
            iss: jwt.issuer(),
            aud: jwt.audience().remove(0),
            iat: t,
            exp: t + 900,
        })
        .unwrap();
    assert_eq!(l.gate(&a, &token).await, StatusCode::UNAUTHORIZED);
    for path in ["/api/whoami", "/api/agent-self"] {
        let r = l.call("GET", path, Auth::Bearer(&token), None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{path}: {:?}", r.body);
    }
}

const BROKER: &str = "http://10.0.0.5:8790";

/// A service with a description, a private broker endpoint and
/// `kind = service`, all set by its owner. Returns it and its endpoints path.
async fn private_service(l: &Lab) -> (Agent, String) {
    let svc = l.agent(OWNER, "Desktops", 1).await;
    let r = l
        .call(
            "PATCH",
            &format!("/api/agent-instances/{}", svc.id),
            Auth::Session(OWNER),
            Some(json!({
                "kind": "service",
                "description": "Fresh, time-limited agent desktops",
                "service_endpoints": [{ "name": "broker", "url": BROKER, "protocol": "http" }],
            })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let (tenant, slug) = did_parts(&svc.did);
    (svc, format!("/api/services/{tenant}/{slug}/endpoints"))
}

#[tokio::test]
async fn service_endpoints_never_reach_public_documents_or_outsiders() {
    let l = lab().await;
    let (svc, endpoints) = private_service(&l).await;
    let (tenant, slug) = did_parts(&svc.did);
    let card = l
        .call(
            "GET",
            &format!("/pub/{tenant}/{slug}/agent-card.json"),
            Auth::None,
            None,
        )
        .await;
    assert_eq!(
        card.body["description"],
        json!("Fresh, time-limited agent desktops")
    );
    assert_eq!(
        card.body["capabilities"]["extensions"][1]["params"]["kind"],
        json!("service")
    );
    let doc = l
        .call(
            "GET",
            &format!("/pub/{tenant}/{slug}/did.json"),
            Auth::None,
            None,
        )
        .await;
    for public in [&card.body, &doc.body] {
        assert!(!public.to_string().contains("10.0.0.5"), "{public}");
    }

    let peer = l.agent(OWNER, "Peer", 2).await;
    let peer_token = l.token(&peer.did, &peer.key).await;
    let same_tenant = l
        .call("GET", &endpoints, Auth::Bearer(&peer_token), None)
        .await;
    assert_eq!(same_tenant.status, StatusCode::OK);
    assert_eq!(same_tenant.body["endpoints"][0]["url"], json!(BROKER));

    let outsider = l.agent(STRANGER, "Outsider", 3).await;
    let outsider_token = l.token(&outsider.did, &outsider.key).await;
    let denied = l
        .call("GET", &endpoints, Auth::Bearer(&outsider_token), None)
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert!(!denied.body.to_string().contains("10.0.0.5"));
    let anonymous = l.call("GET", &endpoints, Auth::None, None).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn service_endpoints_follow_an_active_subscription() {
    let l = lab().await;
    let (svc, endpoints) = private_service(&l).await;
    let (tenant, slug) = did_parts(&svc.did);
    let outsider = l.agent(STRANGER, "Outsider", 3).await;
    let outsider_token = l.token(&outsider.did, &outsider.key).await;
    let install = l
        .call(
            "POST",
            &format!("/api/services/{tenant}/{slug}/install"),
            Auth::Session(STRANGER),
            Some(json!({})),
        )
        .await;
    assert_eq!(install.status, StatusCode::CREATED);
    let sub_id = install.body["id"].as_str().unwrap().to_string();
    let unapproved = l
        .call("GET", &endpoints, Auth::Bearer(&outsider_token), None)
        .await;
    assert_eq!(unapproved.status, StatusCode::FORBIDDEN);
    let not_theirs = l
        .call(
            "POST",
            &format!("/api/service-subscriptions/{sub_id}/approval"),
            Auth::Session(STRANGER),
            Some(json!({ "approved": true })),
        )
        .await;
    assert_eq!(
        not_theirs.status,
        StatusCode::NOT_FOUND,
        "a subscriber cannot approve itself"
    );
    let approve = l
        .call(
            "POST",
            &format!("/api/service-subscriptions/{sub_id}/approval"),
            Auth::Session(OWNER),
            Some(json!({ "approved": true })),
        )
        .await;
    assert_eq!(approve.status, StatusCode::OK, "{:?}", approve.body);
    let entitled = l
        .call("GET", &endpoints, Auth::Bearer(&outsider_token), None)
        .await;
    assert_eq!(entitled.status, StatusCode::OK);
    let as_session = l
        .call("GET", &endpoints, Auth::Session(STRANGER), None)
        .await;
    assert_eq!(as_session.status, StatusCode::OK);

    let revoked = l
        .call(
            "POST",
            &format!("/api/subscriptions/{sub_id}/revoke"),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(revoked.status, StatusCode::OK);
    let lapsed = l
        .call("GET", &endpoints, Auth::Bearer(&outsider_token), None)
        .await;
    assert_eq!(lapsed.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn every_change_lands_in_the_owners_audit_trail() {
    let l = lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let token = l.token(&a.did, &a.key).await;
    l.call(
        "PATCH",
        "/api/agent-self",
        Auth::Bearer(&token),
        Some(json!({ "runtime": "codex" })),
    )
    .await;
    let new_key = SigningKey::from_bytes(&[42; 32]);
    l.rotate(&a.did, "key-1", &a.key, &new_key).await;
    l.issue_code(OWNER, &a.id, json!({})).await;
    let events = l
        .call(
            "GET",
            &format!("/api/agent-instances/{}/events", a.id),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(events.status, StatusCode::OK);
    let names: Vec<&str> = events
        .body
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    for expected in ["profile.updated", "key.rotated", "reenrol_code.issued"] {
        assert!(names.contains(&expected), "{names:?}");
    }
    assert!(
        !events.body.to_string().contains("rec_"),
        "the code itself is never logged"
    );
    let actor = events
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"] == "profile.updated")
        .unwrap()["actor"]
        .clone();
    assert_eq!(actor, json!(a.did));
}
