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

    assay_auth::schema::migrate_sqlite(&pool)
        .await
        .expect("auth migrate v4");

    pool
}
