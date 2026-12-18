//! Server-side state of passkey ceremonies between `start` and `finish`.
//!
//! `start` stores the serialised webauthn state in `auth.passkey_ceremonies`
//! under the SHA-256 of a random single-use nonce and gives the client only
//! the nonce. `finish` deletes the row in the same statement that reads it,
//! so any engine instance sharing the database can complete the ceremony.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use rand::RngCore;
use sha2::{Digest, Sha256};
use webauthn_rs::prelude::{PasskeyAuthentication, PasskeyRegistration};

use super::PasskeyManager;

/// How long a started ceremony stays redeemable.
pub const CEREMONY_TTL: Duration = Duration::from_secs(300);

/// Upper bound on live rows across all users.
pub const MAX_PENDING_CEREMONIES: i64 = 10_000;

/// Upper bound on live rows bound to one user.
pub const MAX_PENDING_CEREMONIES_PER_USER: i64 = 8;

/// One stored ceremony. `kind` is `"register"` or `"auth"`.
#[derive(Clone, Debug, PartialEq)]
pub struct CeremonyRow {
    pub nonce_hash: String,
    pub kind: String,
    pub user_id: String,
    pub state_json: String,
    pub created_at: f64,
    pub expires_at: f64,
}

/// Row caps enforced on every insert; the oldest rows go first.
#[derive(Clone, Copy, Debug)]
pub struct CeremonyLimits {
    pub total: i64,
    pub per_user: i64,
}

impl Default for CeremonyLimits {
    fn default() -> Self {
        Self {
            total: MAX_PENDING_CEREMONIES,
            per_user: MAX_PENDING_CEREMONIES_PER_USER,
        }
    }
}

#[async_trait::async_trait]
pub trait PasskeyCeremonyStore: Send + Sync + 'static {
    /// Purge expired rows, evict the oldest rows past `limits`, then insert.
    async fn insert(&self, row: &CeremonyRow, limits: CeremonyLimits) -> anyhow::Result<()>;

    /// Delete the row for `nonce_hash` and return it if it was still live.
    async fn take(&self, nonce_hash: &str, now: f64) -> anyhow::Result<Option<CeremonyRow>>;
}

/// Discoverable sign-ins have no account, so they park under a client-address
/// key with this prefix. The ceremony table only allows the kinds `register`
/// and `auth`; the prefix, which no account id carries, tells the two `auth`
/// shapes apart.
pub(crate) const ANON_PREFIX: &str = "anon:";

pub(crate) enum CeremonyState {
    Register(PasskeyRegistration),
    Auth(PasskeyAuthentication),
    Discoverable(webauthn_rs::prelude::DiscoverableAuthentication),
}

pub(crate) struct Ceremony {
    /// The user the ceremony was started for, fixed at `start`.
    pub user_id: String,
    pub state: CeremonyState,
}

pub(crate) type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

pub(crate) fn wall_clock() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

impl PasskeyManager {
    /// Store `state` for `user_id` and return the nonce the client gets.
    pub(crate) async fn park_ceremony(
        &self,
        user_id: &str,
        state: CeremonyState,
    ) -> anyhow::Result<String> {
        let (kind, state_json) = match &state {
            CeremonyState::Register(s) => ("register", serde_json::to_string(s)),
            CeremonyState::Auth(s) => ("auth", serde_json::to_string(s)),
            CeremonyState::Discoverable(s) => ("auth", serde_json::to_string(s)),
        };
        let nonce = random_nonce();
        let now = (self.clock)();
        let row = CeremonyRow {
            nonce_hash: nonce_hash(&nonce),
            kind: kind.to_string(),
            user_id: user_id.to_string(),
            state_json: state_json.context("serialise ceremony state")?,
            created_at: now,
            expires_at: now + self.ceremony_ttl.as_secs_f64(),
        };
        self.ceremonies.insert(&row, self.ceremony_limits).await?;
        Ok(nonce)
    }

    /// Consume the ceremony named by `nonce`. `None` when it is unknown,
    /// spent or expired; the row is gone afterwards in every case.
    pub(crate) async fn take_ceremony(&self, nonce: &str) -> anyhow::Result<Option<Ceremony>> {
        let Some(row) = self
            .ceremonies
            .take(&nonce_hash(nonce), (self.clock)())
            .await?
        else {
            return Ok(None);
        };
        let state = match row.kind.as_str() {
            "register" => CeremonyState::Register(serde_json::from_str(&row.state_json)?),
            "auth" if row.user_id.starts_with(ANON_PREFIX) => {
                CeremonyState::Discoverable(serde_json::from_str(&row.state_json)?)
            }
            "auth" => CeremonyState::Auth(serde_json::from_str(&row.state_json)?),
            other => anyhow::bail!("unknown ceremony kind {other:?}"),
        };
        Ok(Some(Ceremony {
            user_id: row.user_id,
            state,
        }))
    }
}

fn random_nonce() -> String {
    let mut buf = [0u8; 32];
    rand::rng().fill_bytes(&mut buf);
    format!("pkc_{}", data_encoding::BASE64URL_NOPAD.encode(&buf))
}

fn nonce_hash(nonce: &str) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(nonce.as_bytes()))
}

// The SQL uses `$n` placeholders numbered in order of first use, which
// SQLite binds positionally just as Postgres does, so one body serves both.
macro_rules! ceremony_store {
    ($name:ident, $pool:ty, $feature:literal, $lock:expr) => {
        #[cfg(feature = $feature)]
        #[derive(Clone)]
        pub struct $name {
            pool: $pool,
        }

        #[cfg(feature = $feature)]
        impl $name {
            pub fn new(pool: $pool) -> Self {
                Self { pool }
            }

            pub fn into_dyn(self) -> Arc<dyn PasskeyCeremonyStore> {
                Arc::new(self)
            }
        }

        #[cfg(feature = $feature)]
        #[async_trait::async_trait]
        impl PasskeyCeremonyStore for $name {
            async fn insert(
                &self,
                row: &CeremonyRow,
                limits: CeremonyLimits,
            ) -> anyhow::Result<()> {
                let mut tx = self.pool.begin().await.context("begin ceremony insert")?;
                if let Some(lock) = $lock {
                    sqlx::query(lock)
                        .execute(&mut *tx)
                        .await
                        .context("lock ceremony table")?;
                }
                sqlx::query("DELETE FROM auth.passkey_ceremonies WHERE expires_at <= $1")
                    .bind(row.created_at)
                    .execute(&mut *tx)
                    .await
                    .context("purge expired ceremonies")?;
                sqlx::query(
                    "DELETE FROM auth.passkey_ceremonies
                     WHERE user_id = $1 AND kind = $2 AND nonce_hash NOT IN (
                         SELECT nonce_hash FROM auth.passkey_ceremonies
                         WHERE user_id = $1 AND kind = $2
                         ORDER BY expires_at DESC LIMIT $3)",
                )
                .bind(&row.user_id)
                .bind(&row.kind)
                .bind(limits.per_user - 1)
                .execute(&mut *tx)
                .await
                .context("evict ceremonies past the per-user limit")?;
                let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth.passkey_ceremonies")
                    .fetch_one(&mut *tx)
                    .await
                    .context("count ceremonies")?;
                if total >= limits.total {
                    sqlx::query(
                        "DELETE FROM auth.passkey_ceremonies WHERE nonce_hash NOT IN (
                             SELECT nonce_hash FROM auth.passkey_ceremonies
                             ORDER BY expires_at DESC LIMIT $1)",
                    )
                    .bind(limits.total - 1)
                    .execute(&mut *tx)
                    .await
                    .context("evict ceremonies past the total limit")?;
                }
                sqlx::query(
                    "INSERT INTO auth.passkey_ceremonies
                         (nonce_hash, kind, user_id, state_json, created_at, expires_at)
                     VALUES ($1, $2, $3, $4, $5, $6)",
                )
                .bind(&row.nonce_hash)
                .bind(&row.kind)
                .bind(&row.user_id)
                .bind(&row.state_json)
                .bind(row.created_at)
                .bind(row.expires_at)
                .execute(&mut *tx)
                .await
                .context("insert ceremony")?;
                tx.commit().await.context("commit ceremony insert")
            }

            async fn take(
                &self,
                nonce_hash: &str,
                now: f64,
            ) -> anyhow::Result<Option<CeremonyRow>> {
                let row: Option<(String, String, String, f64, f64)> = sqlx::query_as(
                    "DELETE FROM auth.passkey_ceremonies WHERE nonce_hash = $1 AND expires_at > $2
                     RETURNING kind, user_id, state_json, created_at, expires_at",
                )
                .bind(nonce_hash)
                .bind(now)
                .fetch_optional(&self.pool)
                .await
                .context("take ceremony")?;
                Ok(row.map(|r| to_row(nonce_hash, r)))
            }
        }
    };
}

// Postgres serialises inserts on an advisory lock so the caps hold exactly
// and concurrent evictions cannot deadlock; SQLite's write lock already
// serialises them.
ceremony_store!(
    PostgresCeremonyStore,
    sqlx::PgPool,
    "backend-postgres",
    Some("SELECT pg_advisory_xact_lock(hashtext('assay.passkey_ceremonies'))")
);
ceremony_store!(
    SqliteCeremonyStore,
    sqlx::SqlitePool,
    "backend-sqlite",
    None::<&str>
);

#[cfg(any(feature = "backend-postgres", feature = "backend-sqlite"))]
fn to_row(
    nonce_hash: &str,
    (kind, user_id, state_json, created_at, expires_at): (String, String, String, f64, f64),
) -> CeremonyRow {
    CeremonyRow {
        nonce_hash: nonce_hash.to_string(),
        kind,
        user_id,
        state_json,
        created_at,
        expires_at,
    }
}

/// A pool with `engine` and `auth` attached and the auth schema migrated.
#[cfg(all(test, feature = "backend-sqlite"))]
pub(crate) async fn migrated_sqlite_pool() -> sqlx::SqlitePool {
    use sqlx::Executor;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::str::FromStr;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let engine_uri = format!("file:ceremony_eng_{suffix}?mode=memory&cache=shared");
    let auth_uri = format!("file:ceremony_auth_{suffix}?mode=memory&cache=shared");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let engine_uri = engine_uri.clone();
            let auth_uri = auth_uri.clone();
            Box::pin(async move {
                conn.execute(format!("ATTACH DATABASE '{engine_uri}' AS engine").as_str())
                    .await?;
                conn.execute(format!("ATTACH DATABASE '{auth_uri}' AS auth").as_str())
                    .await?;
                Ok(())
            })
        })
        .connect_with(SqliteConnectOptions::from_str("sqlite::memory:").unwrap())
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS engine.migrations (
            module TEXT NOT NULL, version INTEGER NOT NULL, PRIMARY KEY (module, version))",
    )
    .execute(&pool)
    .await
    .unwrap();
    crate::schema::migrate_sqlite(&pool).await.unwrap();
    pool
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(nonce: &str, user: &str, created_at: f64) -> CeremonyRow {
        CeremonyRow {
            nonce_hash: nonce_hash(nonce),
            kind: "auth".to_string(),
            user_id: user.to_string(),
            state_json: "{}".to_string(),
            created_at,
            expires_at: created_at + CEREMONY_TTL.as_secs_f64(),
        }
    }

    async fn live(store: &dyn PasskeyCeremonyStore, nonce: &str, now: f64) -> bool {
        store.take(&nonce_hash(nonce), now).await.unwrap().is_some()
    }

    /// The contract both SQL backends must meet.
    async fn exercise(store: &dyn PasskeyCeremonyStore) {
        let limits = CeremonyLimits {
            total: 3,
            per_user: 2,
        };
        store
            .insert(&row("a1", "alice", 100.0), limits)
            .await
            .unwrap();
        let taken = store.take(&nonce_hash("a1"), 101.0).await.unwrap().unwrap();
        assert_eq!(taken, row("a1", "alice", 100.0));
        assert!(!live(store, "a1", 102.0).await, "single use");

        store
            .insert(&row("a2", "alice", 200.0), limits)
            .await
            .unwrap();
        assert!(!live(store, "a2", 500.0).await, "expired at the TTL");

        for (i, nonce) in ["b1", "b2", "b3"].iter().enumerate() {
            store
                .insert(&row(nonce, "bob", 600.0 + i as f64), limits)
                .await
                .unwrap();
        }
        assert!(!live(store, "b1", 610.0).await, "per-user eviction");
        store
            .insert(&row("c1", "carol", 620.0), limits)
            .await
            .unwrap();
        store
            .insert(&row("d1", "dave", 621.0), limits)
            .await
            .unwrap();
        assert!(!live(store, "b2", 630.0).await, "total eviction");
        for nonce in ["b3", "c1", "d1"] {
            assert!(live(store, nonce, 630.0).await, "{nonce} kept");
        }

        store
            .insert(&row("e1", "erin", 700.0), limits)
            .await
            .unwrap();
        store
            .insert(&row("f1", "frank", 1100.0), limits)
            .await
            .unwrap();
        // Read with an earlier clock: only the purge, not the expiry check,
        // can make the row disappear.
        assert!(!live(store, "e1", 900.0).await, "purged on insert");
    }

    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn sqlite_store_meets_the_ceremony_contract() {
        let pool = migrated_sqlite_pool().await;
        exercise(&SqliteCeremonyStore::new(pool)).await;
    }

    #[cfg(feature = "backend-postgres")]
    #[tokio::test]
    async fn postgres_store_meets_the_ceremony_contract() {
        let Some(admin_url) = std::env::var("TEST_DATABASE_URL")
            .or_else(|_| std::env::var("ASSAY_TEST_DATABASE_URL"))
            .ok()
            .filter(|u| !u.trim().is_empty())
        else {
            eprintln!("skipping (TEST_DATABASE_URL not set)");
            return;
        };
        // A scratch database with the prefix CI's cleanup guard sweeps.
        let name = format!("assay_test_{}", uuid::Uuid::new_v4().simple());
        let admin = sqlx::PgPool::connect(&admin_url).await.unwrap();
        sqlx::query(&format!(r#"CREATE DATABASE "{name}""#))
            .execute(&admin)
            .await
            .unwrap();
        let options = <sqlx::postgres::PgConnectOptions as std::str::FromStr>::from_str(&admin_url)
            .unwrap()
            .database(&name);
        let pool = sqlx::PgPool::connect_with(options).await.unwrap();
        for stmt in [
            "CREATE SCHEMA IF NOT EXISTS engine",
            "CREATE TABLE IF NOT EXISTS engine.migrations (
                module TEXT NOT NULL, version INTEGER NOT NULL, PRIMARY KEY (module, version))",
        ] {
            sqlx::query(stmt).execute(&pool).await.unwrap();
        }
        crate::schema::migrate_postgres(&pool).await.unwrap();
        exercise(&PostgresCeremonyStore::new(pool.clone())).await;
        pool.close().await;
        sqlx::query(&format!(r#"DROP DATABASE IF EXISTS "{name}""#))
            .execute(&admin)
            .await
            .unwrap();
    }
}
