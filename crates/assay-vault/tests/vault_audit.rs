//! Audit wiring tests: successful vault operations append events
//! to every matching sink with the caller as actor; denied or
//! cross-tenant operations append nothing; no secret material is
//! ever placed in event fields.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "vault-kv",
    feature = "vault-transit",
    feature = "vault-collections"
))]

use assay_vault::audit::{AuditEvent, Sink};
use assay_vault::ctx::VaultCaller;
use assay_vault::error::Result as VaultResult;
use assay_vault::router::vault_router;
use assay_vault::store::sqlite::{
    SqliteCollectionStore, SqliteFolderStore, SqliteItemStore, SqliteKvStore,
    SqlitePersonalVaultStore, SqliteTransitStore,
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
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

#[derive(Clone, Default)]
struct CaptureSink {
    events: Arc<Mutex<Vec<AuditEvent>>>,
}

#[async_trait::async_trait]
impl Sink for CaptureSink {
    fn name(&self) -> &str {
        "capture"
    }
    fn filter(&self) -> &str {
        "vault.*"
    }
    async fn forward(&self, event: &AuditEvent) -> VaultResult<()> {
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }
}

async fn boot_pool() -> SqlitePool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let suffix = format!(
        "{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let v = format!("file:assay_vault_audit_{suffix}?mode=memory&cache=shared");
    let e = format!("file:assay_vault_audit_e_{suffix}?mode=memory&cache=shared");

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

fn ctx_for(pool: SqlitePool, sink: CaptureSink) -> VaultCtx {
    VaultCtx::new()
        .with_kek(KekHandle::generate_ephemeral())
        .with_audit_sinks(vec![Arc::new(sink)])
        .with_kv(SqliteKvStore::new(pool.clone()))
        .with_transit(SqliteTransitStore::new(pool.clone()))
        .with_personal_vaults(SqlitePersonalVaultStore::new(pool.clone()))
        .with_collections(SqliteCollectionStore::new(pool.clone()))
        .with_items(SqliteItemStore::new(pool.clone()))
        .with_folders(SqliteFolderStore::new(pool))
}

fn app_as(ctx: VaultCtx, caller: VaultCaller) -> Router {
    vault_router::<VaultCtx, _>(move |r| r.layer(Extension(caller))).with_state(ctx)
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

async fn transit_round_trip(admin: &Router) -> (StatusCode, StatusCode, StatusCode) {
    let created = call(
        admin.clone(),
        req(Method::POST, "/transit/keys/auditkey", Some(json!({}))),
    )
    .await;
    let response = admin
        .clone()
        .oneshot(req(
            Method::POST,
            "/transit/encrypt/auditkey",
            Some(json!({ "plaintext_b64": "aGVsbG8=" })),
        ))
        .await
        .unwrap();
    let encrypted_status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    let ciphertext = value["ciphertext"].as_str().unwrap().to_string();
    let decrypted = call(
        admin.clone(),
        req(
            Method::POST,
            "/transit/decrypt/auditkey",
            Some(json!({ "ciphertext": ciphertext })),
        ),
    )
    .await;
    (created, encrypted_status, decrypted)
}

#[tokio::test]
async fn vault_operations_are_audited() {
    let pool = boot_pool().await;
    let sink = CaptureSink::default();
    let captured = sink.events.clone();
    let alice = app_as(
        ctx_for(pool.clone(), sink.clone()),
        VaultCaller::User("alice".into()),
    );
    let bob = app_as(
        ctx_for(pool.clone(), sink.clone()),
        VaultCaller::User("bob".into()),
    );
    let admin = app_as(ctx_for(pool.clone(), sink), VaultCaller::Admin);

    assert_eq!(
        call(
            alice.clone(),
            req(
                Method::PUT,
                "/kv/team/token",
                Some(json!({ "data": "alice-secret-value" })),
            ),
        )
        .await,
        StatusCode::CREATED
    );
    assert_eq!(
        call(alice.clone(), req(Method::GET, "/kv/team/token", None)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(bob.clone(), req(Method::GET, "/kv/team/token", None),).await,
        StatusCode::NOT_FOUND,
        "cross-tenant read is denied before audit"
    );
    assert_eq!(
        call(
            alice.clone(),
            req(Method::DELETE, "/kv/team/token?version=1", None),
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let (created, encrypted, decrypted) = transit_round_trip(&admin).await;
    assert_eq!(
        (created, encrypted, decrypted),
        (StatusCode::CREATED, StatusCode::OK, StatusCode::OK)
    );
    assert_eq!(
        call(
            bob.clone(),
            req(
                Method::POST,
                "/transit/decrypt/auditkey",
                Some(json!({ "ciphertext": "vault:v1:AAAA" })),
            ),
        )
        .await,
        StatusCode::FORBIDDEN,
        "denied admin-surface call appends nothing"
    );

    let events = captured.lock().unwrap();
    let names: Vec<&str> = events.iter().map(|e| e.event.as_str()).collect();
    assert_eq!(
        names,
        [
            "vault.kv.put",
            "vault.kv.get",
            "vault.kv.delete",
            "vault.transit.create",
            "vault.transit.encrypt",
            "vault.transit.decrypt",
        ],
        "exactly the successful operations, in order"
    );
    assert_eq!(events[0].actor.as_deref(), Some("alice"));
    assert_eq!(events[0].fields["path"], "team/token");
    assert_eq!(events[0].fields["tenant_id"], "alice");
    assert_eq!(events[3].actor.as_deref(), Some("admin"));
    assert_eq!(events[3].fields["key"], "auditkey");
    let serialized = serde_json::to_string(&*events).unwrap();
    assert!(
        !serialized.contains("alice-secret-value"),
        "audit events never carry secret material"
    );
    assert!(
        !serialized.contains("aGVsbG8="),
        "audit events never carry plaintext"
    );
}
