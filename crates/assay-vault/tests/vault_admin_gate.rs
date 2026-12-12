//! Admin-gate tests: a JWT user caller must not reach operator
//! surfaces (sys seal/init, transit keys/decrypt, dynamic leases,
//! share mint/revoke), while admin and identity-less legacy
//! embedders keep working.

#![cfg(all(feature = "backend-sqlite", feature = "vault-transit"))]

use assay_vault::ctx::VaultCaller;
use assay_vault::router::vault_router;
use assay_vault::store::sqlite::SqliteTransitStore;
use assay_vault::{KekHandle, VaultCtx};
use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, Request};
use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Executor, SqlitePool};
use std::str::FromStr;
use tower::ServiceExt;

async fn boot_pool() -> SqlitePool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let suffix = format!(
        "{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let v = format!("file:assay_vault_gate_{suffix}?mode=memory&cache=shared");
    let e = format!("file:assay_vault_gate_e_{suffix}?mode=memory&cache=shared");

    let opts = SqliteConnectOptions::from_str("sqlite::memory:")
        .unwrap()
        .create_if_missing(true);

    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let v = v.clone();
            let e = e.clone();
            Box::pin(async move {
                conn.execute(format!("ATTACH DATABASE '{e}' AS engine").as_str())
                    .await?;
                conn.execute(format!("ATTACH DATABASE '{v}' AS vault").as_str())
                    .await?;
                Ok(())
            })
        })
        .connect_with(opts)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS engine.migrations (
            module  TEXT NOT NULL,
            version INTEGER NOT NULL,
            PRIMARY KEY (module, version)
        )",
    )
    .execute(&pool)
    .await
    .unwrap();
    assay_vault::schema::migrate_sqlite(&pool).await.unwrap();
    pool
}

fn ctx_for(pool: SqlitePool) -> VaultCtx {
    VaultCtx::new()
        .with_kek(KekHandle::generate_ephemeral())
        .with_transit(SqliteTransitStore::new(pool))
}

fn app_as(ctx: VaultCtx, caller: VaultCaller) -> Router {
    vault_router::<VaultCtx, _>(move |r| r.layer(Extension(caller))).with_state(ctx)
}

fn app_legacy(ctx: VaultCtx) -> Router {
    vault_router::<VaultCtx, _>(|r| r).with_state(ctx)
}

fn req(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
    let mut builder = axum::http::Request::builder().method(method).uri(uri);
    let body = match body {
        Some(v) => {
            builder = builder.header("content-type", "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    builder.body(body).unwrap()
}

async fn call(app: Router, request: Request<Body>) -> StatusCode {
    app.oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn jwt_user_cannot_reach_admin_surfaces() {
    let pool = boot_pool().await;
    let mallory = app_as(ctx_for(pool.clone()), VaultCaller::User("mallory".into()));
    let admin = app_as(ctx_for(pool.clone()), VaultCaller::Admin);
    let legacy = app_legacy(ctx_for(pool));

    let forbidden = [
        (Method::POST, "/sys/seal", None),
        (Method::GET, "/sys/seal-status", None),
        (
            Method::POST,
            "/sys/init",
            Some(json!({ "shares_count": 3, "threshold": 2 })),
        ),
        (
            Method::POST,
            "/sys/unseal",
            Some(json!({ "share_b64": "AA==" })),
        ),
        (Method::POST, "/transit/keys/gatekey", Some(json!({}))),
        (Method::GET, "/transit/keys", None),
        (
            Method::POST,
            "/transit/keys/gatekey/rotate",
            Some(json!({})),
        ),
        (
            Method::POST,
            "/transit/encrypt/gatekey",
            Some(json!({ "plaintext_b64": "AA==" })),
        ),
        (
            Method::POST,
            "/transit/decrypt/gatekey",
            Some(json!({ "ciphertext": "vault:v1:AAAA" })),
        ),
        (Method::POST, "/dynamic/aws/role/lease", Some(json!({}))),
        (Method::GET, "/dynamic/leases", None),
        (Method::DELETE, "/dynamic/leases/some-id", None),
        (
            Method::POST,
            "/share",
            Some(json!({ "target_kind": "item", "target_id": "x", "ttl_secs": 60 })),
        ),
        (
            Method::POST,
            "/share/revoke",
            Some(json!({ "revocation_id": "r1" })),
        ),
    ];
    for (method, uri, body) in forbidden {
        let status = call(mallory.clone(), req(method.clone(), uri, body)).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{method} {uri} must be admin-only"
        );
    }

    let status = call(
        admin.clone(),
        req(Method::POST, "/transit/keys/gatekey", Some(json!({}))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let status = call(
        admin.clone(),
        req(
            Method::POST,
            "/transit/decrypt/gatekey",
            Some(json!({ "ciphertext": "vault:v1:AAAA" })),
        ),
    )
    .await;
    assert_ne!(status, StatusCode::FORBIDDEN, "admin passes the gate");

    let status = call(legacy, req(Method::GET, "/sys/seal-status", None)).await;
    assert_eq!(status, StatusCode::OK, "identity-less embedders unaffected");

    let status = call(admin.clone(), req(Method::POST, "/sys/seal", None)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let status = call(admin, req(Method::GET, "/sys/seal-status", None)).await;
    assert_eq!(status, StatusCode::OK);
}
