//! Two-user isolation tests for the collections router guards.
//!
//! Alice's personal vault and collection items must be invisible and
//! immutable to Bob (a different JWT subject), visible to alice and
//! to collection members, and still reachable by the admin caller.

#![cfg(all(feature = "backend-sqlite", feature = "vault-collections"))]

use assay_vault::ctx::VaultCaller;
use assay_vault::router::vault_router;
use assay_vault::store::sqlite::{
    SqliteCollectionStore, SqliteFolderStore, SqliteItemStore, SqlitePersonalVaultStore,
};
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

const KEY_B64: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

async fn boot_pool() -> SqlitePool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let suffix = format!(
        "{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let v = format!("file:assay_vault_iso_{suffix}?mode=memory&cache=shared");
    let e = format!("file:assay_vault_iso_e_{suffix}?mode=memory&cache=shared");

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

async fn ctx() -> VaultCtx {
    let pool = boot_pool().await;
    VaultCtx::new()
        .with_kek(KekHandle::generate_ephemeral())
        .with_personal_vaults(SqlitePersonalVaultStore::new(pool.clone()))
        .with_collections(SqliteCollectionStore::new(pool.clone()))
        .with_items(SqliteItemStore::new(pool.clone()))
        .with_folders(SqliteFolderStore::new(pool))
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

async fn add_member(app: Router, collection_id: &str, user_id: &str) -> StatusCode {
    let (status, _) = call(
        app,
        req(
            Method::POST,
            &format!("/collections/{collection_id}/members"),
            Some(json!({ "user_id": user_id, "wrapped_key_b64": KEY_B64 })),
        ),
    )
    .await;
    status
}

fn item_body(name: &str) -> Value {
    json!({
        "item_type": "login",
        "name": name,
        "ciphertext_b64": "AA==",
        "nonce_b64": "AA==",
    })
}

#[tokio::test]
async fn personal_vault_isolation() {
    let ctx = ctx().await;
    let alice = app_as(ctx.clone(), VaultCaller::User("alice".into()));
    let bob = app_as(ctx.clone(), VaultCaller::User("bob".into()));
    let admin = app_as(ctx.clone(), VaultCaller::Admin);
    let legacy = app_legacy(ctx);

    let (status, _) = call(
        alice.clone(),
        req(
            Method::POST,
            "/me/alice",
            Some(json!({ "public_key_b64": KEY_B64 })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        bob.clone(),
        req(
            Method::POST,
            "/me/alice",
            Some(json!({ "public_key_b64": KEY_B64 })),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "bob must not manage alice's vault"
    );

    let (status, created) = call(
        alice.clone(),
        req(
            Method::POST,
            "/me/alice/items",
            Some(item_body("alice-secret")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let item_id = created["id"].as_str().expect("item id").to_string();

    let (status, _) = call(bob.clone(), req(Method::GET, "/me/alice/items", None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        bob.clone(),
        req(Method::GET, &format!("/items/{item_id}"), None),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "bob must not read alice's item"
    );

    let (status, _) = call(
        bob.clone(),
        req(
            Method::PUT,
            &format!("/items/{item_id}"),
            Some(item_body("pwned")),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "bob must not update alice's item"
    );

    let (status, _) = call(
        bob.clone(),
        req(Method::DELETE, &format!("/items/{item_id}"), None),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "bob must not delete alice's item"
    );

    let (status, _) = call(
        alice.clone(),
        req(Method::GET, &format!("/items/{item_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner still reads her item");

    let (status, _) = call(admin, req(Method::GET, &format!("/items/{item_id}"), None)).await;
    assert_eq!(status, StatusCode::OK, "admin break-glass preserved");

    let (status, _) = call(legacy, req(Method::GET, &format!("/items/{item_id}"), None)).await;
    assert_eq!(status, StatusCode::OK, "pass-through embedders unaffected");
}

#[tokio::test]
async fn collection_membership_isolation() {
    let ctx = ctx().await;
    let alice = app_as(ctx.clone(), VaultCaller::User("alice".into()));
    let bob = app_as(ctx.clone(), VaultCaller::User("bob".into()));
    let carol = app_as(ctx, VaultCaller::User("carol".into()));

    let (status, created) = call(
        alice.clone(),
        req(
            Method::POST,
            "/collections",
            Some(json!({ "name": "team", "created_by": "bob" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        created["created_by"], "alice",
        "JWT subject wins over spoofed created_by"
    );
    let collection_id = created["id"].as_str().expect("collection id").to_string();

    let (status, _) = call(
        bob.clone(),
        req(Method::GET, &format!("/collections/{collection_id}"), None),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "non-member cannot read collection"
    );

    let (status, item) = call(
        alice.clone(),
        req(
            Method::POST,
            &format!("/collections/{collection_id}/items"),
            Some(item_body("shared-secret")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let item_id = item["id"].as_str().expect("item id").to_string();

    let (status, _) = call(
        bob.clone(),
        req(Method::GET, &format!("/items/{item_id}"), None),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "non-member cannot read shared item"
    );

    assert_eq!(
        add_member(alice.clone(), &collection_id, "bob").await,
        StatusCode::NO_CONTENT
    );

    let (status, _) = call(
        bob.clone(),
        req(Method::GET, &format!("/items/{item_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "member reads shared item");

    assert_eq!(
        add_member(bob.clone(), &collection_id, "carol").await,
        StatusCode::FORBIDDEN,
        "member cannot manage membership"
    );

    let (status, _) = call(
        carol.clone(),
        req(Method::GET, &format!("/items/{item_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "carol was never added");

    assert_eq!(
        add_member(alice.clone(), &collection_id, "carol").await,
        StatusCode::NO_CONTENT
    );

    let (status, _) = call(carol, req(Method::GET, &format!("/items/{item_id}"), None)).await;
    assert_eq!(status, StatusCode::OK, "new member reads shared item");
}
