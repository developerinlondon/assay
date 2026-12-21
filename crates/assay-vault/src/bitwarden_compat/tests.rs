//! The Bitwarden-compatible API runs the same per-request agent check as
//! the rest of the engine: a revoked key's token is refused here too.

use std::str::FromStr;
use std::sync::Arc;

use assay_auth::AuthCtx;
use assay_auth::jwt::{JwtConfig, generate_ephemeral_ed25519};
use assay_auth::store::{
    AgentIdentityStore, AgentInstance, AgentLifecycleStore, Blueprint, SqliteAgentIdentityStore,
    SqliteSessionStore, SqliteUserStore, User, UserStore,
};
use axum::http::{HeaderMap, StatusCode, header};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

const TENANT: &str = "usr_bw01";
const DID: &str = "did:web:identity.example.test:usr_bw01:abcdefabcdef";

async fn pool() -> sqlx::SqlitePool {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let auth_uri = format!("file:bw_auth_{n}?mode=memory&cache=shared");
    let engine_uri = format!("file:bw_eng_{n}?mode=memory&cache=shared");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let (a, e) = (auth_uri.clone(), engine_uri.clone());
            Box::pin(async move {
                use sqlx::Executor;
                conn.execute(format!("ATTACH DATABASE '{e}' AS engine").as_str())
                    .await?;
                conn.execute(format!("ATTACH DATABASE '{a}' AS auth").as_str())
                    .await?;
                Ok(())
            })
        })
        .connect_with(SqliteConnectOptions::from_str("sqlite::memory:").unwrap())
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE engine.migrations (module TEXT NOT NULL, version INTEGER NOT NULL,
         PRIMARY KEY (module, version))",
    )
    .execute(&pool)
    .await
    .unwrap();
    assay_auth::store::configure_did_host("identity.example.test", None).unwrap();
    assay_auth::schema::migrate_sqlite(&pool).await.unwrap();
    pool
}

#[derive(serde::Serialize)]
struct Claims {
    sub: String,
    iss: String,
    aud: String,
    agent_key: String,
    iat: u64,
    exp: u64,
}

fn bearer(token: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    h
}

#[tokio::test]
async fn a_revoked_agent_key_is_refused_by_the_bitwarden_api() {
    let pool = pool().await;
    let users = Arc::new(SqliteUserStore::new(pool.clone()));
    users
        .create_user(&User {
            id: TENANT.to_string(),
            email: None,
            email_verified: false,
            display_name: None,
            created_at: 0.0,
            did_slug: None,
        })
        .await
        .unwrap();
    let store = SqliteAgentIdentityStore::new(pool.clone());
    store
        .create_blueprint(&Blueprint {
            id: "bpt_bw".to_string(),
            tenant_id: TENANT.to_string(),
            display_name: "bw".to_string(),
            harness: "claude-code".to_string(),
            default_skills: vec![],
            transport: "mcp".to_string(),
            grants: vec![],
            policy: serde_json::json!({}),
            skills_manifest: vec![],
            created_at: 0.0,
            updated_at: 0.0,
        })
        .await
        .unwrap();
    store
        .create_instance(&AgentInstance {
            id: "inst_bw".to_string(),
            blueprint_id: "bpt_bw".to_string(),
            tenant_id: TENANT.to_string(),
            slug: "abcdefabcdef".to_string(),
            display_name: "bw".to_string(),
            did: DID.to_string(),
            public_key: "pk".to_string(),
            status: "active".to_string(),
            card_signature: None,
            card_statement: None,
            custody: "client".to_string(),
            enrolled_by: None,
            created_at: 1.0,
        })
        .await
        .unwrap();
    let jwt = JwtConfig::new("https://auth.example.com".into(), vec!["engine".into()]);
    jwt.set_active(generate_ephemeral_ed25519("k1").unwrap(), Vec::new());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let token = jwt
        .issue(&Claims {
            sub: DID.to_string(),
            iss: jwt.issuer(),
            aud: "engine".to_string(),
            agent_key: "key-1".to_string(),
            iat: now,
            exp: now + 900,
        })
        .unwrap();
    let ctx = AuthCtx::new(users, Arc::new(SqliteSessionStore::new(pool.clone())))
        .with_jwt(jwt)
        .with_agent_identity(Arc::new(store.clone()));

    let live = super::extract_user_id(&ctx, &bearer(&token)).await;
    assert_eq!(live.ok().as_deref(), Some(DID));

    assert!(
        store
            .revoke_key(TENANT, "inst_bw", "key-1", 5.0)
            .await
            .unwrap()
    );
    let refused = super::extract_user_id(&ctx, &bearer(&token))
        .await
        .expect_err("revoked key refused");
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
}
