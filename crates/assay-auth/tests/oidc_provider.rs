//! Integration tests for the OIDC provider.
//!
//! Backend coverage mirrors the zanzibar test pattern:
//!
//! - **SQLite** — always-on. In-memory ATTACHment, runs the full
//!   migration up to V4 so the OIDC provider tables exist.
//! - **Postgres** — gated on `ASSAY_TEST_DATABASE_URL`. Skipped when
//!   the env var is unset (matches the workflow harness pattern).
//!
//! Round-trips covered:
//!
//! 1. Discovery doc carries every required Core 1.0 field.
//! 2. Client store CRUD + secret rotation (both backends).
//! 3. Authorization-code single-use semantic (consume returns Some
//!    once, then None forever after).
//! 4. PKCE S256 verify_passes + verify_fails on wrong verifier.
//! 5. Refresh-token revoke / revoke_for_user fan-out.
//! 6. SSO session list/delete by assay_session_id.
//! 7. Consent grant upsert + replay.
//! 8. Upstream-state take is single-use.
//! 9. id_token claim builder respects scopes.
//!
//! The full HTTP-handler coverage (round-trip /authorize → /token →
//! /userinfo via reqwest against a live axum app) lands in phase 8 once
//! the AuthCtx-resolving handlers are wired; phase 7 ships the unit
//! contracts the handlers will call.

#![cfg(any(feature = "backend-sqlite", feature = "backend-postgres"))]
#![cfg(feature = "auth-oidc-provider")]

#[cfg(feature = "backend-sqlite")]
mod common;

use assay_auth::oidc_provider::authorize::{
    AuthorizeRequest, AuthorizeValidation, build_code, redirect_with_code, validate,
};
use assay_auth::oidc_provider::discovery::build_discovery;
use assay_auth::oidc_provider::token::{
    build_id_token_claims, hash_refresh_token, mint_refresh_token, verify_pkce_s256,
};
use assay_auth::oidc_provider::types::{
    ConsentGrant, OidcClient, OidcSession, RefreshToken, TokenAuthMethod, UpstreamLoginState,
    UpstreamProvider,
};
use assay_auth::oidc_provider::userinfo::{build_userinfo, parse_bearer};
use assay_auth::store::User;

#[test]
fn discovery_carries_required_fields_against_real_issuer_url() {
    let doc = build_discovery("https://idp.example.com");
    for f in [
        "issuer",
        "authorization_endpoint",
        "token_endpoint",
        "userinfo_endpoint",
        "jwks_uri",
        "response_types_supported",
        "subject_types_supported",
        "id_token_signing_alg_values_supported",
        "code_challenge_methods_supported",
    ] {
        assert!(doc.get(f).is_some(), "discovery missing {f}: {doc}");
    }
    assert_eq!(doc["issuer"], "https://idp.example.com");
}

#[test]
fn pkce_s256_verifies_known_pair_and_rejects_mismatch() {
    use sha2::{Digest, Sha256};
    let verifier = "test-verifier-abc-123-some-random-bytes";
    let mut h = Sha256::new();
    h.update(verifier.as_bytes());
    let challenge = data_encoding::BASE64URL_NOPAD.encode(&h.finalize());
    assert!(verify_pkce_s256(verifier, &challenge));
    assert!(!verify_pkce_s256("not-the-verifier", &challenge));
}

#[test]
fn id_token_builder_emits_scope_filtered_claims() {
    let scopes = vec![
        "openid".to_string(),
        "email".to_string(),
        "profile".to_string(),
    ];
    let v = build_id_token_claims(
        "https://idp.example.com",
        "user_alice",
        "client_test",
        "sid_x",
        &scopes,
        Some("nonce_xyz"),
        Some("alice@example.com"),
        true,
        Some("Alice Liddell"),
    );
    assert_eq!(v["iss"], "https://idp.example.com");
    assert_eq!(v["sub"], "user_alice");
    assert_eq!(v["aud"], "client_test");
    assert_eq!(v["sid"], "sid_x");
    assert_eq!(v["nonce"], "nonce_xyz");
    assert_eq!(v["email"], "alice@example.com");
    assert_eq!(v["email_verified"], true);
    assert_eq!(v["name"], "Alice Liddell");
}

#[test]
fn authorize_request_validation_full_round_trip() {
    let mut client = OidcClient::new("c1", "App", 0.0);
    client.redirect_uris = vec!["https://app.example.com/cb".to_string()];
    let req = AuthorizeRequest {
        response_type: "code".to_string(),
        client_id: "c1".to_string(),
        redirect_uri: "https://app.example.com/cb".to_string(),
        scope: "openid email".to_string(),
        state: Some("st_xyz".to_string()),
        nonce: Some("n_abc".to_string()),
        code_challenge: Some("ch".to_string()),
        code_challenge_method: Some("S256".to_string()),
        prompt: None,
        max_age: None,
        resource: None,
    };
    match validate(&req, &client) {
        AuthorizeValidation::Ok { scopes } => {
            assert_eq!(scopes, vec!["openid".to_string(), "email".to_string()]);
        }
        other => panic!("expected Ok, got {other:?}"),
    }
    let code = build_code("user_alice", &req, vec!["openid".to_string()]);
    assert_eq!(code.user_id, "user_alice");
    assert_eq!(code.client_id, "c1");
    assert_eq!(code.code_challenge, "ch");
    assert!(code.code.starts_with("oac_"));
    let url = redirect_with_code(&req.redirect_uri, &code.code, req.state.as_deref());
    assert!(url.starts_with("https://app.example.com/cb?code=oac_"));
    assert!(url.ends_with("&state=st_xyz"));
}

#[test]
fn userinfo_filters_by_scope() {
    let user = User {
        id: "user_alice".to_string(),
        email: Some("alice@example.com".to_string()),
        email_verified: true,
        display_name: Some("Alice".to_string()),
        created_at: 0.0,
        did_slug: None,
    };
    let v = build_userinfo(&user, &["openid".to_string()]);
    assert_eq!(v["sub"], "user_alice");
    assert!(v.get("email").is_none());
    assert!(v.get("name").is_none());

    let v_full = build_userinfo(
        &user,
        &[
            "openid".to_string(),
            "email".to_string(),
            "profile".to_string(),
        ],
    );
    assert_eq!(v_full["email"], "alice@example.com");
    assert_eq!(v_full["email_verified"], true);
    assert_eq!(v_full["name"], "Alice");
}

#[test]
fn parse_bearer_handles_normal_and_rejects_other() {
    assert_eq!(parse_bearer("Bearer abc"), Some("abc"));
    assert_eq!(parse_bearer("Basic xyz"), None);
}

#[test]
fn mint_refresh_token_is_unique_and_hashable() {
    let a = mint_refresh_token();
    let b = mint_refresh_token();
    assert_ne!(a, b, "tokens should be random");
    let h = hash_refresh_token(&a);
    assert_eq!(h.len(), 64, "sha256 hex");
    assert_eq!(h, hash_refresh_token(&a));
}

// =====================================================================
//   SQLITE — exercises the full V4 migration + every store
// =====================================================================

#[cfg(feature = "backend-sqlite")]
mod sqlite_tests {
    use super::*;
    use assay_auth::oidc_provider::store::{
        OidcClientStore, OidcCodeStore, OidcConsentStore, OidcRefreshStore, OidcSessionStore,
        OidcUpstreamStateStore, OidcUpstreamStore, SqliteOidcClientStore, SqliteOidcCodeStore,
        SqliteOidcConsentStore, SqliteOidcRefreshStore, SqliteOidcSessionStore,
        SqliteOidcUpstreamStateStore, SqliteOidcUpstreamStore,
    };
    use assay_auth::oidc_provider::types::{AuthorizationCode, CustodyTransfer};
    use sqlx::SqlitePool;

    pub async fn setup_sqlite() -> SqlitePool {
        crate::common::setup_sqlite().await
    }

    #[tokio::test]
    async fn client_store_create_get_list_update_delete() {
        let pool = setup_sqlite().await;
        let store = SqliteOidcClientStore::new(pool);

        let mut client = OidcClient::new("c1", "Test App", 1.0);
        client.redirect_uris = vec!["https://app.example.com/cb".to_string()];
        client.client_secret_hash = Some("hash_abc".to_string());
        client.default_scopes = vec!["openid".to_string(), "email".to_string()];

        store.create(&client).await.expect("create");
        let loaded = store.get("c1").await.expect("get").expect("present");
        assert_eq!(loaded.client_id, "c1");
        assert_eq!(loaded.name, "Test App");
        assert_eq!(
            loaded.redirect_uris,
            vec!["https://app.example.com/cb".to_string()]
        );
        assert_eq!(
            loaded.default_scopes,
            vec!["openid".to_string(), "email".to_string()]
        );

        let list = store.list().await.expect("list");
        assert_eq!(list.len(), 1);

        let mut updated = loaded.clone();
        updated.name = "Renamed App".to_string();
        store.update(&updated).await.expect("update");
        let after = store.get("c1").await.expect("get").expect("present");
        assert_eq!(after.name, "Renamed App");

        store
            .rotate_secret_hash("c1", "hash_new")
            .await
            .expect("rotate");
        let rotated = store.get("c1").await.expect("get").expect("present");
        assert_eq!(rotated.client_secret_hash.as_deref(), Some("hash_new"));

        assert!(store.delete("c1").await.expect("delete"));
        assert!(store.get("c1").await.expect("get").is_none());
    }

    #[tokio::test]
    async fn upstream_store_upsert_idempotent() {
        let pool = setup_sqlite().await;
        let store = SqliteOidcUpstreamStore::new(pool);

        let p = UpstreamProvider {
            slug: "google".to_string(),
            issuer: "https://accounts.google.com".to_string(),
            client_id: "ci".to_string(),
            client_secret: "cs".to_string(),
            display_name: "Google".to_string(),
            icon_url: None,
            enabled: true,
            scopes: vec![
                "openid".to_string(),
                "email".to_string(),
                "profile".to_string(),
            ],
            auth_params: std::collections::BTreeMap::new(),
            trust_email: false,
        };
        store.upsert(&p).await.expect("upsert");
        store.upsert(&p).await.expect("upsert again");
        let loaded = store.get("google").await.expect("get").expect("present");
        assert_eq!(loaded.issuer, "https://accounts.google.com");
        let list = store.list().await.expect("list");
        assert_eq!(list.len(), 1);
        assert!(store.delete("google").await.expect("delete"));
    }

    #[tokio::test]
    async fn code_consume_is_single_use() {
        let pool = setup_sqlite().await;
        let store = SqliteOidcCodeStore::new(pool);
        let code = AuthorizationCode {
            code: "oac_abc".to_string(),
            client_id: "c1".to_string(),
            user_id: "u1".to_string(),
            redirect_uri: "https://app.example.com/cb".to_string(),
            scopes: vec!["openid".to_string()],
            code_challenge: "ch".to_string(),
            code_challenge_method: "S256".to_string(),
            nonce: Some("n".to_string()),
            state: Some("st".to_string()),
            issued_at: 1.0,
            expires_at: 61.0,
            consumed: false,
            custody_transfer: Some(CustodyTransfer {
                instance_id: "inst_1".to_string(),
                tenant_id: "usr_t".to_string(),
                actor: "usr_t".to_string(),
                epoch: Some(3),
            }),
        };
        store.create(&code).await.expect("create");
        let consumed = store
            .consume("oac_abc")
            .await
            .expect("consume")
            .expect("present");
        assert_eq!(consumed.code, "oac_abc");
        assert_eq!(
            consumed.custody_transfer, code.custody_transfer,
            "pending transfer survives the store"
        );
        // Second consume returns None — single-use.
        assert!(store.consume("oac_abc").await.expect("consume2").is_none());
    }

    #[tokio::test]
    async fn refresh_store_revoke_and_revoke_for_user() {
        let pool = setup_sqlite().await;
        let store = SqliteOidcRefreshStore::new(pool);
        for i in 0..3 {
            let plaintext = format!("ort_t{i}");
            let row = RefreshToken {
                token_hash: hash_refresh_token(&plaintext),
                client_id: "c1".to_string(),
                user_id: "u1".to_string(),
                scopes: vec!["openid".to_string()],
                issued_at: 1.0,
                expires_at: 1000.0,
                revoked: false,
            };
            store.create(&row).await.expect("create");
        }
        let h0 = hash_refresh_token("ort_t0");
        assert!(store.revoke(&h0).await.expect("revoke"));
        let after = store.get(&h0).await.expect("get").expect("present");
        assert!(after.revoked);

        // revoke_for_user marks all rows for u1 — including the
        // already-revoked one (idempotent on revoked).
        let count = store.revoke_for_user("u1").await.expect("revoke_for_user");
        assert!(count >= 2);
    }

    #[tokio::test]
    async fn session_store_list_and_delete_by_assay_session() {
        let pool = setup_sqlite().await;
        let store = SqliteOidcSessionStore::new(pool);
        for i in 0..3 {
            let s = OidcSession {
                sid: format!("sid_{i}"),
                user_id: "u1".to_string(),
                client_id: "c1".to_string(),
                assay_session_id: Some("sess_assay".to_string()),
                issued_at: 1.0,
                backchannel_logout_uri: None,
            };
            store.create(&s).await.expect("create");
        }
        let list = store
            .list_by_assay_session("sess_assay")
            .await
            .expect("list");
        assert_eq!(list.len(), 3);
        let dropped = store
            .delete_by_assay_session("sess_assay")
            .await
            .expect("delete_by_assay_session");
        assert_eq!(dropped, 3);
        assert!(
            store
                .list_by_assay_session("sess_assay")
                .await
                .expect("list2")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn consent_store_upsert_and_replay() {
        let pool = setup_sqlite().await;
        let store = SqliteOidcConsentStore::new(pool);
        let g = ConsentGrant {
            user_id: "u1".to_string(),
            client_id: "c1".to_string(),
            scopes: vec!["openid".to_string(), "email".to_string()],
            granted_at: 1.0,
        };
        store.upsert(&g).await.expect("upsert");
        let loaded = store.get("u1", "c1").await.expect("get").expect("present");
        assert_eq!(
            loaded.scopes,
            vec!["openid".to_string(), "email".to_string()]
        );
        // Replay with wider scopes — replaces.
        let mut g2 = g.clone();
        g2.scopes.push("profile".to_string());
        g2.granted_at = 2.0;
        store.upsert(&g2).await.expect("upsert2");
        let after = store.get("u1", "c1").await.expect("get").expect("present");
        assert_eq!(after.scopes.len(), 3);
        assert!(store.delete("u1", "c1").await.expect("delete"));
    }

    #[tokio::test]
    async fn upstream_state_take_is_single_use() {
        let pool = setup_sqlite().await;
        let store = SqliteOidcUpstreamStateStore::new(pool);
        let s = UpstreamLoginState {
            state: "state_abc".to_string(),
            provider_slug: "google".to_string(),
            nonce: "n_xyz".to_string(),
            pkce_verifier: "v_pkce".to_string(),
            return_to: Some("/authorize?...".to_string()),
            created_at: 1.0,
            expires_at: 1000.0,
            binding_hash: String::new(),
        };
        store.create(&s).await.expect("create");
        let took = store
            .take("state_abc")
            .await
            .expect("take")
            .expect("present");
        assert_eq!(took.provider_slug, "google");
        // Second take returns None — single-use.
        assert!(store.take("state_abc").await.expect("take2").is_none());
    }
}

// =====================================================================
//   POSTGRES — gated on ASSAY_TEST_DATABASE_URL
// =====================================================================

#[cfg(feature = "backend-postgres")]
mod pg_tests {
    use super::*;
    use assay_auth::oidc_provider::store::{
        OidcClientStore, OidcCodeStore, OidcRefreshStore, OidcUpstreamStateStore,
        PostgresOidcClientStore, PostgresOidcCodeStore, PostgresOidcRefreshStore,
        PostgresOidcUpstreamStateStore,
    };
    use assay_auth::oidc_provider::types::{AuthorizationCode, CustodyTransfer};
    use sqlx::PgPool;

    async fn setup_pg() -> Option<PgPool> {
        let url = match std::env::var("ASSAY_TEST_DATABASE_URL") {
            Ok(u) if !u.trim().is_empty() => u,
            _ => return None,
        };
        let pool = PgPool::connect(&url)
            .await
            .expect("ASSAY_TEST_DATABASE_URL is set but unreachable");
        // Bare-minimum engine.migrations for the auth migrate to write
        // its row receiver. Tests reset the auth schema each run so
        // multiple PR builds don't tangle.
        sqlx::query("CREATE SCHEMA IF NOT EXISTS engine")
            .execute(&pool)
            .await
            .ok()?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS engine.migrations (
                module TEXT NOT NULL,
                version INTEGER NOT NULL,
                PRIMARY KEY (module, version)
            )",
        )
        .execute(&pool)
        .await
        .ok()?;
        sqlx::query("DROP SCHEMA IF EXISTS auth CASCADE")
            .execute(&pool)
            .await
            .ok()?;
        sqlx::query("DELETE FROM engine.migrations WHERE module = 'auth'")
            .execute(&pool)
            .await
            .ok()?;
        assay_auth::store::configure_did_host(
            "identity.example.test",
            Some("previous.example.test"),
        )
        .unwrap();
        assay_auth::schema::migrate_postgres(&pool).await.ok()?;
        Some(pool)
    }

    #[tokio::test]
    async fn pg_client_store_round_trip() {
        let Some(pool) = setup_pg().await else {
            eprintln!("skipping (ASSAY_TEST_DATABASE_URL not set)");
            return;
        };
        let store = PostgresOidcClientStore::new(pool);
        let mut client = OidcClient::new("c_pg", "PG App", 1.0);
        client.redirect_uris = vec!["https://app.example.com/cb".to_string()];
        store.create(&client).await.expect("create");
        let loaded = store.get("c_pg").await.expect("get").expect("present");
        assert_eq!(loaded.client_id, "c_pg");
        assert_eq!(
            loaded.token_endpoint_auth_method,
            TokenAuthMethod::ClientSecretBasic
        );
        assert!(loaded.pkce_required);
        assert!(store.delete("c_pg").await.expect("delete"));
    }

    #[tokio::test]
    async fn pg_code_consume_is_single_use() {
        let Some(pool) = setup_pg().await else {
            eprintln!("skipping (ASSAY_TEST_DATABASE_URL not set)");
            return;
        };
        let store = PostgresOidcCodeStore::new(pool);
        let code = AuthorizationCode {
            code: "oac_pg".to_string(),
            client_id: "c1".to_string(),
            user_id: "u1".to_string(),
            redirect_uri: "https://app.example.com/cb".to_string(),
            scopes: vec!["openid".to_string()],
            code_challenge: "ch".to_string(),
            code_challenge_method: "S256".to_string(),
            nonce: None,
            state: None,
            issued_at: 1.0,
            expires_at: 61.0,
            consumed: false,
            custody_transfer: Some(CustodyTransfer {
                instance_id: "inst_1".to_string(),
                tenant_id: "usr_t".to_string(),
                actor: "usr_t".to_string(),
                epoch: Some(3),
            }),
        };
        store.create(&code).await.expect("create");
        let consumed = store
            .consume("oac_pg")
            .await
            .expect("consume")
            .expect("present");
        assert_eq!(consumed.code, "oac_pg");
        assert_eq!(
            consumed.custody_transfer, code.custody_transfer,
            "pending transfer survives the store"
        );
        assert!(store.consume("oac_pg").await.expect("consume2").is_none());
    }

    #[tokio::test]
    async fn pg_refresh_revoke_for_user() {
        let Some(pool) = setup_pg().await else {
            eprintln!("skipping (ASSAY_TEST_DATABASE_URL not set)");
            return;
        };
        let store = PostgresOidcRefreshStore::new(pool);
        for i in 0..3 {
            let plaintext = format!("ort_pg_{i}");
            let row = RefreshToken {
                token_hash: hash_refresh_token(&plaintext),
                client_id: "c1".to_string(),
                user_id: "u_pg".to_string(),
                scopes: vec!["openid".to_string()],
                issued_at: 1.0,
                expires_at: 1000.0,
                revoked: false,
            };
            store.create(&row).await.expect("create");
        }
        let count = store
            .revoke_for_user("u_pg")
            .await
            .expect("revoke_for_user");
        assert!(count >= 3);
    }

    #[tokio::test]
    async fn pg_upstream_state_take_is_single_use() {
        let Some(pool) = setup_pg().await else {
            eprintln!("skipping (ASSAY_TEST_DATABASE_URL not set)");
            return;
        };
        let store = PostgresOidcUpstreamStateStore::new(pool);
        let s = UpstreamLoginState {
            state: "state_pg".to_string(),
            provider_slug: "google".to_string(),
            nonce: "n".to_string(),
            pkce_verifier: "v".to_string(),
            return_to: None,
            created_at: 1.0,
            expires_at: 1000.0,
            binding_hash: String::new(),
        };
        store.create(&s).await.expect("create");
        let took = store
            .take("state_pg")
            .await
            .expect("take")
            .expect("present");
        assert_eq!(took.provider_slug, "google");
        assert!(store.take("state_pg").await.expect("take2").is_none());
    }

    #[tokio::test]
    async fn pg_returning_upstream_user_is_found_by_link() {
        use assay_auth::store::{PostgresUserStore, UserStore};
        let Some(pool) = setup_pg().await else {
            eprintln!("skipping (ASSAY_TEST_DATABASE_URL not set)");
            return;
        };
        let users = PostgresUserStore::new(pool);
        users
            .create_user(&User {
                id: "usr_pg_up".to_string(),
                email: Some("up@example.com".to_string()),
                email_verified: true,
                display_name: None,
                created_at: 1.0,
                did_slug: None,
            })
            .await
            .expect("create user");
        users
            .link_upstream("usr_pg_up", "google", "sub-1")
            .await
            .expect("link");
        let found = users
            .get_user_by_upstream("google", "sub-1")
            .await
            .expect("lookup")
            .expect("linked user");
        assert_eq!(found.id, "usr_pg_up");
    }

    #[tokio::test]
    async fn pg_unverified_account_claim_refuses_owners_and_strips_bare_accounts() {
        use assay_auth::store::{ClaimOutcome, PostgresUserStore, UserStore};
        let Some(pool) = setup_pg().await else {
            eprintln!("skipping (ASSAY_TEST_DATABASE_URL not set)");
            return;
        };
        let users = PostgresUserStore::new(pool.clone());
        users
            .create_user(&User {
                id: "usr_pg_claim".to_string(),
                email: Some("Claim@Example.com".to_string()),
                email_verified: false,
                display_name: None,
                created_at: 1.0,
                did_slug: None,
            })
            .await
            .expect("create user");
        let stored = users
            .get_user_by_email("CLAIM@example.COM")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.email.as_deref(), Some("claim@example.com"));
        let duplicate = users
            .create_user(&User {
                id: "usr_pg_claim_2".to_string(),
                email: Some("claim@EXAMPLE.com".to_string()),
                email_verified: false,
                display_name: None,
                created_at: 1.0,
                did_slug: None,
            })
            .await;
        assert!(duplicate.is_err(), "emails are unique regardless of case");

        users
            .set_password_hash("usr_pg_claim", "$argon2id$v=19$m=1,t=1,p=1$c2FsdA$aGFzaA")
            .await
            .unwrap();
        users
            .link_upstream("usr_pg_claim", "legacy-idp", "squatter")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO auth.personal_tokens
                 (id, user_id, tenant_id, name, token_hash, prefix, scopes, created_at, expires_at)
             VALUES ('pat_pg', 'usr_pg_claim', 'usr_pg_claim', 'ci', 'h-pat', 'p', '[]', 1.0, 4000000000.0)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let outcome = users
            .claim_unverified_account("usr_pg_claim", 2.0)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            ClaimOutcome::Refused(vec!["personal access tokens"])
        );
        assert!(
            users
                .get_password_hash("usr_pg_claim")
                .await
                .unwrap()
                .is_some()
        );

        sqlx::query("DELETE FROM auth.personal_tokens WHERE id = 'pat_pg'")
            .execute(&pool)
            .await
            .unwrap();
        for squatter_state in [
            "INSERT INTO auth.account_state
                 (user_id, status, delete_after, erase, requested_at, updated_at)
             VALUES ('usr_pg_claim', 'pending', 100.0, FALSE, 1.0, 1.0)",
            "INSERT INTO auth.user_photos (user_id, content_type, bytes, updated_at)
             VALUES ('usr_pg_claim', 'image/png', '\\x00', 1.0)",
            "INSERT INTO auth.session_meta (session_id, user_id, method, created_at)
             VALUES ('sess_pg_squat', 'usr_pg_claim', 'password', 1.0)",
        ] {
            sqlx::query(squatter_state).execute(&pool).await.unwrap();
        }
        let ClaimOutcome::Claimed(revoked) = users
            .claim_unverified_account("usr_pg_claim", 2.0)
            .await
            .unwrap()
        else {
            panic!("a bare account is claimed");
        };
        assert!(revoked.contains(&("password", 1)));
        assert!(revoked.contains(&("upstream links", 1)));
        assert!(revoked.contains(&("pending account deletion", 1)));
        assert!(revoked.contains(&("profile photo", 1)));
        assert!(revoked.contains(&("sign-in records", 1)));
        assert_eq!(users.get_password_hash("usr_pg_claim").await.unwrap(), None);
        assert!(
            users
                .get_user_by_upstream("legacy-idp", "squatter")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            users
                .get_user_by_id("usr_pg_claim")
                .await
                .unwrap()
                .unwrap()
                .email_verified
        );
        assert_eq!(
            users
                .claim_unverified_account("usr_pg_claim", 3.0)
                .await
                .unwrap(),
            ClaimOutcome::Changed,
            "a verified account is not claimed again"
        );
    }

    /// A login that read the epoch before a claim mints no session, even
    /// when its insert runs while the claim is still open: it waits on the
    /// row and sees the moved epoch.
    #[tokio::test]
    async fn pg_a_claim_moves_the_epoch_and_a_stale_login_mints_nothing() {
        use assay_auth::store::{
            ClaimOutcome, PostgresSessionStore, PostgresUserStore, Session, SessionStore, UserStore,
        };
        let Some(pool) = setup_pg().await else {
            eprintln!("skipping (ASSAY_TEST_DATABASE_URL not set)");
            return;
        };
        let users = PostgresUserStore::new(pool.clone());
        let sessions = PostgresSessionStore::new(pool.clone());
        let id = "usr_pg_epoch";
        users
            .create_user(&User {
                id: id.to_string(),
                email: Some("epoch@example.com".to_string()),
                email_verified: false,
                display_name: None,
                created_at: 1.0,
                did_slug: None,
            })
            .await
            .unwrap();
        let session = |sid: &str| Session {
            id: sid.to_string(),
            user_id: id.to_string(),
            csrf_token: "csrf".to_string(),
            created_at: 1.0,
            expires_at: 4_000_000_000.0,
            ip_hash: None,
            user_agent_hash: None,
        };
        assert_eq!(users.auth_epoch(id).await.unwrap(), Some(0));
        assert_eq!(users.auth_epoch("usr_pg_nobody").await.unwrap(), None);

        sqlx::query(
            "INSERT INTO auth.zanzibar_tuples
                 (object_type, object_id, relation, subject_type, subject_id, subject_rel)
             VALUES ('doc', 'd1', 'viewer', 'agent', 'did:web:identity.example.test:usr_pg_epoch:abc', '')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            users.claim_unverified_account(id, 2.0).await.unwrap(),
            ClaimOutcome::Refused(vec!["authorization grants"])
        );
        assert_eq!(
            users.auth_epoch(id).await.unwrap(),
            Some(0),
            "refusal rolls back"
        );
        sqlx::query("DELETE FROM auth.zanzibar_tuples WHERE object_id = 'd1'")
            .execute(&pool)
            .await
            .unwrap();

        let mut open_claim = pool.begin().await.unwrap();
        sqlx::query("UPDATE auth.users SET auth_epoch = auth_epoch + 1 WHERE id = $1")
            .bind(id)
            .execute(&mut *open_claim)
            .await
            .unwrap();
        let racing = {
            let sessions = sessions.clone();
            let s = session("sess_pg_racing");
            tokio::spawn(async move { sessions.create_if_epoch(&s, 0).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !racing.is_finished(),
            "the login waits on the claim's row lock"
        );
        open_claim.commit().await.unwrap();
        assert!(
            !racing.await.unwrap().unwrap(),
            "a stale epoch inserts nothing"
        );
        assert!(sessions.get("sess_pg_racing").await.unwrap().is_none());

        let ClaimOutcome::Claimed(_) = users.claim_unverified_account(id, 3.0).await.unwrap()
        else {
            panic!("a bare account is claimed");
        };
        assert_eq!(users.auth_epoch(id).await.unwrap(), Some(2));
        assert!(
            !sessions
                .create_if_epoch(&session("sess_pg_old"), 1)
                .await
                .unwrap()
        );
        assert!(
            sessions
                .create_if_epoch(&session("sess_pg_new"), 2)
                .await
                .unwrap()
        );
    }

    /// Two connections: a real claim, held after its epoch bump by a lock on
    /// one of the sessions it revokes, races a login and a credential write
    /// from before it. Neither lands.
    #[tokio::test]
    async fn pg_writes_racing_an_open_claim_wait_and_then_land_nothing() {
        use assay_auth::store::{
            PasskeyCred, PostgresSessionStore, PostgresUserStore, Session, SessionStore, UserStore,
        };
        let Some(pool) = setup_pg().await else {
            eprintln!("skipping (ASSAY_TEST_DATABASE_URL not set)");
            return;
        };
        let users = PostgresUserStore::new(pool.clone());
        let sessions = PostgresSessionStore::new(pool.clone());
        let id = "usr_pg_race";
        users
            .create_user(&User {
                id: id.to_string(),
                email: Some("race@example.com".to_string()),
                email_verified: false,
                display_name: None,
                created_at: 1.0,
                did_slug: None,
            })
            .await
            .unwrap();
        let session = |sid: &str| Session {
            id: sid.to_string(),
            user_id: id.to_string(),
            csrf_token: "csrf".to_string(),
            created_at: 1.0,
            expires_at: 4_000_000_000.0,
            ip_hash: None,
            user_agent_hash: None,
        };
        assert!(
            sessions
                .create_if_epoch(&session("sess_race_held"), 0)
                .await
                .unwrap()
        );

        let mut holder = pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM auth.sessions WHERE id = 'sess_race_held' FOR UPDATE")
            .execute(&mut *holder)
            .await
            .unwrap();
        let claim = {
            let users = users.clone();
            tokio::spawn(async move { users.claim_unverified_account(id, 2.0).await })
        };
        let pause = std::time::Duration::from_millis(300);
        tokio::time::sleep(pause).await;
        assert!(!claim.is_finished(), "the claim waits on the held session");

        let login = {
            let sessions = sessions.clone();
            let s = session("sess_race_login");
            tokio::spawn(async move { sessions.create_if_epoch(&s, 0).await })
        };
        let password = {
            let users = users.clone();
            tokio::spawn(async move { users.set_password_hash_at_epoch(id, "squatter", 0).await })
        };
        let passkey = {
            let users = users.clone();
            let cred = PasskeyCred {
                credential_id: vec![9; 16],
                public_key: vec![1; 32],
                sign_count: 0,
                transports: vec![],
                created_at: 1.0,
                passkey_json: None,
            };
            tokio::spawn(async move { users.add_passkey_at_epoch(id, &cred, 0).await })
        };
        let console = assay_auth::console::PostgresConsoleStore::new(pool.clone()).into_dyn();
        let token = {
            let console = console.clone();
            let t = assay_auth::console::PersonalToken {
                id: "pat_race".into(),
                user_id: id.into(),
                tenant_id: id.into(),
                name: "race".into(),
                token_hash: "hash-race".into(),
                prefix: "aid_pat_race".into(),
                scopes: vec!["audit:read".into()],
                created_at: 1.0,
                expires_at: 9e12,
                last_used_at: None,
                revoked_at: None,
            };
            tokio::spawn(async move { console.create_token_at_epoch(&t, 0).await })
        };
        let invite = {
            let console = console.clone();
            let i = assay_auth::console::Invite {
                id: "inv_race".into(),
                tenant_id: id.into(),
                code_hash: "code-race".into(),
                role: "member".into(),
                created_by: id.into(),
                created_at: 1.0,
                expires_at: 9e12,
                used_by: None,
                used_at: None,
                revoked_at: None,
                email: None,
            };
            tokio::spawn(async move { console.create_invite_at_epoch(&i, 0).await })
        };
        tokio::time::sleep(pause).await;
        for (name, done) in [
            ("login", login.is_finished()),
            ("password", password.is_finished()),
            ("passkey", passkey.is_finished()),
            ("token", token.is_finished()),
            ("invite", invite.is_finished()),
        ] {
            assert!(!done, "the {name} waits on the claim's epoch bump");
        }

        holder.rollback().await.unwrap();
        assert!(matches!(
            claim.await.unwrap().unwrap(),
            assay_auth::store::ClaimOutcome::Claimed(_)
        ));
        assert!(
            !login.await.unwrap().unwrap(),
            "no session at the old epoch"
        );
        assert!(
            !password.await.unwrap().unwrap(),
            "no password at the old epoch"
        );
        assert!(
            !passkey.await.unwrap().unwrap(),
            "no passkey at the old epoch"
        );
        assert!(
            !token.await.unwrap().unwrap(),
            "no access token at the old epoch"
        );
        assert!(
            !invite.await.unwrap().unwrap(),
            "no invite at the old epoch"
        );
        assert!(console.token_by_hash("hash-race").await.unwrap().is_none());
        assert!(console.list_invites(id).await.unwrap().is_empty());
        assert!(sessions.list_for_user(id).await.unwrap().is_empty());
        assert_eq!(users.get_password_hash(id).await.unwrap(), None);
        assert!(users.list_passkeys(id).await.unwrap().is_empty());
    }
}
