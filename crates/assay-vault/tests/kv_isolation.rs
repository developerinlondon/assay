//! Realm-partition tests for the machine KV store: the same path
//! in two tenants holds independent values, cross-tenant access
//! fails closed, the legacy operator realm stays separate, and
//! pre-realm databases migrate with rows intact and decryptable.

#![cfg(all(feature = "backend-sqlite", feature = "vault-kv"))]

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
use sqlx::{Executor, SqlitePool};
use std::str::FromStr;
use tower::ServiceExt;

async fn boot_pool(migrate: bool) -> SqlitePool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let suffix = format!(
        "{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let v = format!("file:assay_vault_kviso_{suffix}?mode=memory&cache=shared");
    let e = format!("file:assay_vault_kviso_e_{suffix}?mode=memory&cache=shared");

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
    if migrate {
        assay_vault::schema::migrate_sqlite(&pool).await.unwrap();
    }
    pool
}

fn ctx_for(pool: SqlitePool, kek: KekHandle) -> VaultCtx {
    VaultCtx::new()
        .with_kek(kek)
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

async fn put(app: Router, uri: &str, data: &str) -> (StatusCode, Value) {
    call(app, req(Method::PUT, uri, Some(json!({ "data": data })))).await
}

async fn get(app: Router, uri: &str) -> (StatusCode, Value) {
    call(app, req(Method::GET, uri, None)).await
}

#[tokio::test]
async fn kv_realm_isolation() {
    let pool = boot_pool(true).await;
    let kek = KekHandle::generate_ephemeral();
    let alice = app_as(
        ctx_for(pool.clone(), kek.clone()),
        VaultCaller::User("alice".into()),
    );
    let bob = app_as(
        ctx_for(pool.clone(), kek.clone()),
        VaultCaller::User("bob".into()),
    );
    let admin = app_as(ctx_for(pool.clone(), kek.clone()), VaultCaller::Admin);
    let legacy = app_legacy(ctx_for(pool, kek));

    let (status, _) = put(alice.clone(), "/kv/team/token", "alice-value").await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, bob_put) = put(bob.clone(), "/kv/team/token", "bob-value").await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(bob_put["version"], 1, "bob gets his own version sequence");
    let (status, _) = put(alice.clone(), "/kv/alice-only", "a-secret").await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = get(alice.clone(), "/kv/team/token").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], "alice-value");
    let (status, body) = get(bob.clone(), "/kv/team/token").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], "bob-value", "same path, independent realms");

    let (status, _) = get(bob.clone(), "/kv/alice-only").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "cross-realm read fails closed"
    );
    let (status, _) = get(bob.clone(), "/kv-meta/alice-only").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = call(
        bob.clone(),
        req(Method::DELETE, "/kv/alice-only?version=1", None),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "cross-realm delete fails closed"
    );
    let (status, body) = get(alice.clone(), "/kv/alice-only").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], "a-secret", "owner row untouched");

    let (status, body) = get(bob.clone(), "/kv-list").await;
    assert_eq!(status, StatusCode::OK);
    let paths: Vec<&str> = body["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|e| e["path"].as_str())
        .collect();
    assert_eq!(paths, ["team/token"], "list is realm-scoped");

    let (status, _) = get(admin.clone(), "/kv/team/token").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "admin reads the legacy realm"
    );

    let (status, _) = put(legacy, "/kv/shared", "legacy-value").await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = get(admin, "/kv/shared").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], "legacy-value");
    let (status, _) = get(alice, "/kv/shared").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "JWT tenant cannot read legacy rows"
    );
}

const OLD_KV_META_DDL: &str = "CREATE TABLE vault.kv_meta (
    path TEXT PRIMARY KEY,
    latest_version INTEGER NOT NULL DEFAULT 0,
    custom_md TEXT NOT NULL DEFAULT '{}',
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL
)";
const OLD_KV_DDL: &str = "CREATE TABLE vault.kv (
    path TEXT NOT NULL,
    version INTEGER NOT NULL,
    ciphertext BLOB NOT NULL,
    nonce BLOB NOT NULL,
    wrapped_dek BLOB NOT NULL,
    kek_kid TEXT NOT NULL,
    deleted_at REAL,
    destroyed INTEGER NOT NULL DEFAULT 0,
    created_at REAL NOT NULL,
    PRIMARY KEY (path, version)
)";

#[tokio::test]
async fn sqlite_realm_migration_preserves_legacy_rows() {
    use assay_vault::kv::KvStore;

    let kek = KekHandle::generate_ephemeral();

    // Encrypt a legacy-realm row through the real service, then
    // transplant its raw bytes into a pre-realm shaped database.
    let fresh_pool = boot_pool(true).await;
    let fresh_svc = ctx_for(fresh_pool, kek.clone()).kv.expect("kv wired");
    fresh_svc
        .put("legacy/path", b"legacy-secret", json!({}))
        .await
        .unwrap();
    let row = fresh_svc
        .store()
        .get_latest_row("", "legacy/path")
        .await
        .unwrap()
        .expect("row present");
    assert_eq!(row.tenant_id, "");

    let pool = boot_pool(false).await;
    sqlx::query(OLD_KV_META_DDL).execute(&pool).await.unwrap();
    sqlx::query(OLD_KV_DDL).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO vault.kv_meta (path, latest_version, custom_md, created_at, updated_at)
         VALUES ('legacy/path', 1, '{}', 1.0, 1.0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO vault.kv
            (path, version, ciphertext, nonce, wrapped_dek, kek_kid, created_at)
         VALUES ('legacy/path', 1, ?, ?, ?, ?, 1.0)",
    )
    .bind(&row.ciphertext)
    .bind(&row.nonce)
    .bind(&row.wrapped_dek)
    .bind(&row.kek_kid)
    .execute(&pool)
    .await
    .unwrap();

    assay_vault::schema::migrate_sqlite(&pool).await.unwrap();
    assay_vault::schema::migrate_sqlite(&pool).await.unwrap();

    let tenant: String =
        sqlx::query_scalar("SELECT tenant_id FROM vault.kv_meta WHERE path = 'legacy/path'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(tenant, "", "migrated rows land in the legacy realm");

    let svc = ctx_for(pool, kek).kv.expect("kv wired");
    let read = svc.get("legacy/path", None).await.unwrap();
    assert_eq!(
        read.plaintext, b"legacy-secret",
        "legacy rows still decrypt"
    );

    svc.put_for_tenant("alice", "legacy/path", b"alice-new", json!({}))
        .await
        .unwrap();
    let alice_read = svc
        .get_for_tenant("alice", "legacy/path", None)
        .await
        .unwrap();
    assert_eq!(alice_read.plaintext, b"alice-new");
    let legacy_read = svc.get("legacy/path", None).await.unwrap();
    assert_eq!(legacy_read.plaintext, b"legacy-secret");

    let err = svc.soft_delete_for_tenant("bob", "legacy/path", 1).await;
    assert!(err.is_err(), "cross-realm delete fails after migration");
}
