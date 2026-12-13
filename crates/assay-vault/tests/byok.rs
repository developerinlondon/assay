//! Retail BYOK tests: register, locked fail-closed, unlock, lock,
//! and both conflict guards (server rows block registration,
//! BYOK rows block unregister).

#![cfg(all(feature = "backend-sqlite", feature = "vault-kv"))]

use std::sync::Arc;

use assay_vault::byok::{ByokResolver, ByokSessions, DynRealmByokStore, seal_probe};
use assay_vault::crypto::seal_state::SealState;
use assay_vault::crypto::sealing::SealingMethod;
use assay_vault::store::sqlite::SqliteKvStore;
use assay_vault::{KekHandle, KvService, VaultError};
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Executor, SqlitePool};
use std::str::FromStr;

const ALICE_KEK: [u8; 32] = [7u8; 32];
const WRONG_KEK: [u8; 32] = [9u8; 32];
const WRAPPED: [u8; 48] = [3u8; 48];

async fn boot_pool() -> SqlitePool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let suffix = format!(
        "{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let v = format!("file:assay_vault_byok_{suffix}?mode=memory&cache=shared");
    let e = format!("file:assay_vault_byok_e_{suffix}?mode=memory&cache=shared");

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

fn service(pool: SqlitePool) -> KvService<SqliteKvStore> {
    let kek = KekHandle::generate_ephemeral();
    let seal_state = SealState::unsealed(SealingMethod::Plaintext, kek.kid().to_string(), kek);
    let byok_store: DynRealmByokStore = Arc::new(SqliteKvStore::new(pool.clone()));
    let resolver = ByokResolver::new(byok_store, ByokSessions::new());
    KvService::new(SqliteKvStore::new(pool), seal_state).with_byok(resolver)
}

#[tokio::test]
async fn registered_realm_is_locked_until_unlocked() {
    let svc = service(boot_pool().await);
    let probe = seal_probe(&ALICE_KEK, "alice").unwrap();
    svc.register_byok("alice", &WRAPPED, &probe).await.unwrap();
    assert_eq!(svc.byok_status("alice").await.unwrap(), (true, false));

    let err = svc
        .put_for_tenant("alice", "api/key", b"secret", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, VaultError::Sealed), "locked put: {err:?}");

    let err = svc.unlock_byok("alice", &WRONG_KEK).await.unwrap_err();
    assert!(matches!(err, VaultError::Invalid(_)), "wrong kek: {err:?}");
    assert_eq!(svc.byok_status("alice").await.unwrap(), (true, false));

    svc.unlock_byok("alice", &ALICE_KEK).await.unwrap();
    assert_eq!(svc.byok_status("alice").await.unwrap(), (true, true));
    svc.put_for_tenant("alice", "api/key", b"secret", json!({}))
        .await
        .unwrap();
    let read = svc.get_for_tenant("alice", "api/key", None).await.unwrap();
    assert_eq!(read.plaintext, b"secret");

    svc.lock_byok("alice").unwrap();
    let err = svc
        .get_for_tenant("alice", "api/key", None)
        .await
        .unwrap_err();
    assert!(matches!(err, VaultError::Sealed), "locked get: {err:?}");
}

#[tokio::test]
async fn registration_refused_when_server_sealed_rows_exist() {
    let svc = service(boot_pool().await);
    svc.put_for_tenant("bob", "k", b"v", json!({}))
        .await
        .unwrap();
    let probe = seal_probe(&ALICE_KEK, "bob").unwrap();
    let err = svc
        .register_byok("bob", &WRAPPED, &probe)
        .await
        .unwrap_err();
    assert!(matches!(err, VaultError::Conflict(_)), "register: {err:?}");
    // The server-key realm keeps working untouched.
    let read = svc.get_for_tenant("bob", "k", None).await.unwrap();
    assert_eq!(read.plaintext, b"v");
}

#[tokio::test]
async fn unregister_refused_while_byok_rows_exist() {
    let svc = service(boot_pool().await);
    let probe = seal_probe(&ALICE_KEK, "carol").unwrap();
    svc.register_byok("carol", &WRAPPED, &probe).await.unwrap();
    svc.unlock_byok("carol", &ALICE_KEK).await.unwrap();
    svc.put_for_tenant("carol", "k", b"v", json!({}))
        .await
        .unwrap();
    let err = svc.unregister_byok("carol").await.unwrap_err();
    assert!(
        matches!(err, VaultError::Conflict(_)),
        "unregister: {err:?}"
    );

    // A registered realm with no rows unregisters cleanly and the
    // realm falls back to the server-derived key.
    let probe = seal_probe(&ALICE_KEK, "dave").unwrap();
    svc.register_byok("dave", &WRAPPED, &probe).await.unwrap();
    assert!(svc.unregister_byok("dave").await.unwrap());
    assert_eq!(svc.byok_status("dave").await.unwrap(), (false, false));
    svc.put_for_tenant("dave", "k", b"v", json!({}))
        .await
        .unwrap();
    let read = svc.get_for_tenant("dave", "k", None).await.unwrap();
    assert_eq!(read.plaintext, b"v");
}

#[tokio::test]
async fn double_registration_and_unknown_unlock() {
    let svc = service(boot_pool().await);
    let probe = seal_probe(&ALICE_KEK, "erin").unwrap();
    svc.register_byok("erin", &WRAPPED, &probe).await.unwrap();
    let err = svc
        .register_byok("erin", &WRAPPED, &probe)
        .await
        .unwrap_err();
    assert!(
        matches!(err, VaultError::Conflict(_)),
        "re-register: {err:?}"
    );

    let err = svc.unlock_byok("grace", &ALICE_KEK).await.unwrap_err();
    assert!(
        matches!(err, VaultError::NotFound),
        "unlock unknown: {err:?}"
    );
    assert_eq!(svc.byok_status("grace").await.unwrap(), (false, false));
}

#[tokio::test]
async fn byok_realm_cannot_read_other_realms() {
    let svc = service(boot_pool().await);
    let probe = seal_probe(&ALICE_KEK, "alice").unwrap();
    svc.register_byok("alice", &WRAPPED, &probe).await.unwrap();
    svc.unlock_byok("alice", &ALICE_KEK).await.unwrap();
    svc.put_for_tenant("alice", "shared/path", b"alice-value", json!({}))
        .await
        .unwrap();
    svc.put_for_tenant("bob", "shared/path", b"bob-value", json!({}))
        .await
        .unwrap();

    let read = svc
        .get_for_tenant("alice", "shared/path", None)
        .await
        .unwrap();
    assert_eq!(read.plaintext, b"alice-value");
    let read = svc
        .get_for_tenant("bob", "shared/path", None)
        .await
        .unwrap();
    assert_eq!(read.plaintext, b"bob-value");

    // Legacy operator realm is untouched by BYOK state.
    svc.put("legacy/k", b"legacy", json!({})).await.unwrap();
    let read = svc.get("legacy/k", None).await.unwrap();
    assert_eq!(read.plaintext, b"legacy");
}

#[tokio::test]
async fn short_blobs_rejected_at_registration() {
    let svc = service(boot_pool().await);
    let probe = seal_probe(&ALICE_KEK, "heidi").unwrap();
    let err = svc
        .register_byok("heidi", &[1u8; 4], &probe)
        .await
        .unwrap_err();
    assert!(
        matches!(err, VaultError::Invalid(_)),
        "short wrapped: {err:?}"
    );
    let err = svc
        .register_byok("heidi", &WRAPPED, &[1u8; 4])
        .await
        .unwrap_err();
    assert!(
        matches!(err, VaultError::Invalid(_)),
        "short probe: {err:?}"
    );
}
