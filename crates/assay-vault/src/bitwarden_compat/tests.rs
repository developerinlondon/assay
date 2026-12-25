//! Only a password grant for a current account opens the vault.

use std::str::FromStr;
use std::sync::Arc;

use assay_auth::AuthCtx;
use assay_auth::jwt::{JwtConfig, generate_ephemeral_ed25519};
use assay_auth::store::{SqliteSessionStore, SqliteUserStore, User, UserStore};
use axum::http::{HeaderMap, StatusCode, header};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

const USER: &str = "usr_bw01";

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
    assay_auth::schema::migrate_sqlite(&pool).await.unwrap();
    pool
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
async fn only_current_vault_grants_are_accepted() {
    let pool = pool().await;
    let users = Arc::new(SqliteUserStore::new(pool.clone()));
    users
        .create_user(&User {
            id: USER.to_string(),
            email: None,
            email_verified: false,
            display_name: None,
            created_at: 0.0,
        })
        .await
        .unwrap();
    let jwt = JwtConfig::new("https://auth.example.com".into(), vec!["engine".into()]);
    jwt.set_active(generate_ephemeral_ed25519("k1").unwrap(), Vec::new());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let epoch = users.auth_epoch(USER).await.unwrap().unwrap();
    let mut claims = serde_json::json!({
        "sub": USER, "iss": jwt.issuer(), "aud": "urn:assay:vault:bitwarden",
        "scope": "api", "iat": now, "exp": now + 900, "epoch": epoch,
    });
    let grant = bearer(&jwt.issue(&claims).unwrap());
    claims["aud"] = "engine".into();
    let wrong_audience = bearer(&jwt.issue(&claims).unwrap());
    let ctx = AuthCtx::new(
        users.clone(),
        Arc::new(SqliteSessionStore::new(pool.clone())),
    )
    .with_jwt(jwt);
    assert_eq!(super::extract_user_id(&ctx, &grant).await.unwrap(), USER);
    let refused = super::extract_user_id(&ctx, &wrong_audience)
        .await
        .unwrap_err();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

    sqlx::query("UPDATE auth.users SET auth_epoch = auth_epoch + 1 WHERE id = ?")
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    let stale = super::extract_user_id(&ctx, &grant).await.unwrap_err();
    assert_eq!(stale.status(), StatusCode::UNAUTHORIZED);

    assert!(users.delete_user(USER).await.unwrap());
    let deleted = super::extract_user_id(&ctx, &grant).await.unwrap_err();
    assert_eq!(deleted.status(), StatusCode::UNAUTHORIZED);
}
