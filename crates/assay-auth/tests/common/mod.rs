//! SQLite pool with the engine + auth schemas attached and migrated.

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Build a SqlitePool with engine + auth ATTACHments and run the
/// auth migration up to V4.
pub async fn setup_sqlite() -> SqlitePool {
    let suffix = format!(
        "{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let engine_uri = format!("file:assay_eng_{suffix}?mode=memory&cache=shared");
    let auth_uri = format!("file:assay_auth_{suffix}?mode=memory&cache=shared");

    let opts = SqliteConnectOptions::from_str("sqlite::memory:")
        .unwrap()
        .create_if_missing(true);

    let pool: SqlitePool = SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _meta| {
            let engine_uri = engine_uri.clone();
            let auth_uri = auth_uri.clone();
            Box::pin(async move {
                use sqlx::Executor;
                conn.execute(format!("ATTACH DATABASE '{engine_uri}' AS engine").as_str())
                    .await?;
                conn.execute(format!("ATTACH DATABASE '{auth_uri}' AS auth").as_str())
                    .await?;
                Ok(())
            })
        })
        .connect_with(opts)
        .await
        .expect("connect sqlite pool");

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS engine.migrations (
            module TEXT NOT NULL,
            version INTEGER NOT NULL,
            PRIMARY KEY (module, version)
        )",
    )
    .execute(&pool)
    .await
    .expect("create engine.migrations");

    assay_auth::store::configure_did_host("identity.example.test", Some("previous.example.test"))
        .unwrap();
    assay_auth::schema::migrate_sqlite(&pool)
        .await
        .expect("auth migrate v4");

    pool
}

/// A fresh, migrated Postgres database on the server `TEST_DATABASE_URL`
/// names; `None` when it is unset.
#[cfg(feature = "backend-postgres")]
#[allow(dead_code)]
pub struct PgDb {
    pub pool: sqlx::PgPool,
    admin_url: String,
    name: String,
}

#[cfg(feature = "backend-postgres")]
#[allow(dead_code)]
impl PgDb {
    pub async fn create(tag: &str) -> Option<Self> {
        let admin_url = std::env::var("TEST_DATABASE_URL").ok()?;
        let name = format!(
            "assay_test_{tag}_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let admin = sqlx::PgPool::connect(&admin_url)
            .await
            .expect("admin connect");
        for stmt in [
            format!("DROP DATABASE IF EXISTS {name}"),
            format!("CREATE DATABASE {name}"),
        ] {
            sqlx::query(&stmt).execute(&admin).await.unwrap();
        }
        admin.close().await;
        let mut url = url::Url::parse(&admin_url).unwrap();
        url.set_path(&format!("/{name}"));
        let pool = sqlx::PgPool::connect(url.as_str())
            .await
            .expect("connect test db");
        for stmt in [
            "CREATE SCHEMA IF NOT EXISTS engine",
            "CREATE TABLE IF NOT EXISTS engine.migrations (
                module TEXT NOT NULL, version INTEGER NOT NULL, PRIMARY KEY (module, version))",
        ] {
            sqlx::query(stmt).execute(&pool).await.unwrap();
        }
        assay_auth::store::configure_did_host(
            "identity.example.test",
            Some("previous.example.test"),
        )
        .unwrap();
        assay_auth::schema::migrate_postgres(&pool)
            .await
            .expect("migrate");
        Some(Self {
            pool,
            admin_url,
            name,
        })
    }

    pub async fn drop_database(&self) {
        self.pool.close().await;
        let admin = sqlx::PgPool::connect(&self.admin_url)
            .await
            .expect("admin connect");
        sqlx::query(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ))
        .execute(&admin)
        .await
        .unwrap();
        admin.close().await;
    }
}
