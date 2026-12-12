//! Per-realm sealing keys (ADR-008 slice 2): each machine-KV realm
//! wraps its DEKs under a key derived from the master KEK, the
//! legacy realm keeps the master kid, pre-realm rows in a user
//! realm still read, and derivation survives a restart.

#![cfg(all(feature = "backend-sqlite", feature = "vault-kv"))]

use assay_vault::crypto::kek::WrappedDek;
use assay_vault::ctx::VaultCaller;
use assay_vault::router::vault_router;
use assay_vault::store::sqlite::SqliteKvStore;
use assay_vault::{KekHandle, VaultCtx};
use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, Request};
use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Executor, Row, SqlitePool};
use std::str::FromStr;
use tower::ServiceExt;

const MASTER_KID: &str = "kek-realm-test";

fn master() -> KekHandle {
    KekHandle::from_bytes(MASTER_KID, [7u8; 32])
}

async fn boot_pool() -> SqlitePool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let suffix = format!(
        "{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let v = format!("file:assay_vault_realmkeys_{suffix}?mode=memory&cache=shared");
    let e = format!("file:assay_vault_realmkeys_e_{suffix}?mode=memory&cache=shared");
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
        .with_kek(master())
        .with_kv(SqliteKvStore::new(pool))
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

async fn call(app: Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}

async fn put(app: &Router, uri: &str, data: &str) -> StatusCode {
    call(
        app.clone(),
        req(Method::PUT, uri, Some(json!({ "data": data }))),
    )
    .await
    .0
}

async fn get_data(app: &Router, uri: &str) -> (StatusCode, String) {
    let (status, value) = call(app.clone(), req(Method::GET, uri, None)).await;
    let data = value["data"].as_str().unwrap_or("").to_string();
    (status, data)
}

async fn row_kid_and_wrapped(pool: &SqlitePool, tenant: &str, path: &str) -> (String, Vec<u8>) {
    let row = sqlx::query(
        "SELECT kek_kid, wrapped_dek FROM vault.kv \
          WHERE tenant_id = ? AND path = ? ORDER BY version DESC LIMIT 1",
    )
    .bind(tenant)
    .bind(path)
    .fetch_one(pool)
    .await
    .unwrap();
    (row.get("kek_kid"), row.get("wrapped_dek"))
}

async fn set_kid_and_wrapped(
    pool: &SqlitePool,
    tenant: &str,
    path: &str,
    kid: &str,
    wrapped: &[u8],
) {
    sqlx::query(
        "UPDATE vault.kv SET kek_kid = ?, wrapped_dek = ? \
          WHERE tenant_id = ? AND path = ?",
    )
    .bind(kid)
    .bind(wrapped)
    .bind(tenant)
    .bind(path)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn per_realm_keys_isolate_wrapping() {
    let pool = boot_pool().await;
    let alice = app_as(ctx_for(pool.clone()), VaultCaller::User("alice".into()));
    let bob = app_as(ctx_for(pool.clone()), VaultCaller::User("bob".into()));
    let legacy = app_legacy(ctx_for(pool.clone()));

    for (app, secret) in [
        (&alice, "alice-secret"),
        (&bob, "bob-secret"),
        (&legacy, "legacy-secret"),
    ] {
        assert_eq!(
            put(app, "/kv/team/token", secret).await,
            StatusCode::CREATED
        );
    }
    assert_eq!(
        put(&alice, "/kv/restart", "restart-secret").await,
        StatusCode::CREATED
    );
    assert_eq!(
        put(&alice, "/kv/bridge", "bridge-secret").await,
        StatusCode::CREATED
    );

    // Each realm records its own wrapping kid; legacy keeps the master.
    assert_eq!(
        row_kid_and_wrapped(&pool, "", "team/token").await.0,
        MASTER_KID
    );
    assert_eq!(
        row_kid_and_wrapped(&pool, "alice", "team/token").await.0,
        "kek-realm-test#realm:alice"
    );
    assert_eq!(
        row_kid_and_wrapped(&pool, "bob", "team/token").await.0,
        "kek-realm-test#realm:bob"
    );
    assert_eq!(
        get_data(&alice, "/kv/team/token").await,
        (StatusCode::OK, "alice-secret".into())
    );
    assert_eq!(
        get_data(&legacy, "/kv/team/token").await,
        (StatusCode::OK, "legacy-secret".into())
    );

    // A wrapped DEK moved across realms must not unwrap: alice's row
    // carrying bob's wrapped DEK fails instead of decrypting.
    let (_, bob_wrapped) = row_kid_and_wrapped(&pool, "bob", "team/token").await;
    let (alice_kid, _) = row_kid_and_wrapped(&pool, "alice", "team/token").await;
    set_kid_and_wrapped(&pool, "alice", "team/token", &alice_kid, &bob_wrapped).await;
    let (status, _) = get_data(&alice, "/kv/team/token").await;
    assert_ne!(status, StatusCode::OK, "cross-realm wrapped DEK must fail");

    // Bridge: a user-realm row wrapped under the master KEK (the
    // pre-realm-keys shape) still reads.
    let (_, bridge_wrapped) = row_kid_and_wrapped(&pool, "alice", "bridge").await;
    let dek = master()
        .realm_handle("alice")
        .unwrap_dek(&WrappedDek::from_bytes(bridge_wrapped))
        .unwrap();
    let master_wrapped = master().wrap_dek(&dek).unwrap();
    set_kid_and_wrapped(
        &pool,
        "alice",
        "bridge",
        MASTER_KID,
        master_wrapped.as_bytes(),
    )
    .await;
    assert_eq!(
        get_data(&alice, "/kv/bridge").await,
        (StatusCode::OK, "bridge-secret".into())
    );

    // Restart: a fresh context over the same master bytes derives
    // the same realm key and reads the row.
    let alice_after_restart = app_as(ctx_for(pool.clone()), VaultCaller::User("alice".into()));
    assert_eq!(
        get_data(&alice_after_restart, "/kv/restart").await,
        (StatusCode::OK, "restart-secret".into())
    );
}
