//! Rate windows (§7.4), the object-delete outbox (§12.2), the sweeps'
//! liveness lookups, the deployment marker (§12.1) and tenant fences.

use anyhow::Context;

use super::files_sql::{DeleteJob, LIVE, RATE_UPSERT, UPLOAD_COLS, Upload, UploadStore};

#[async_trait::async_trait]
pub trait SweepStore: UploadStore {
    /// Add to a window counter and return the new total.
    async fn rate_add(&self, key: &str, window: f64, amount: i64) -> anyhow::Result<i64>;
    async fn rate_get(&self, key: &str, window: f64) -> anyhow::Result<i64>;
    /// Add only if the total stays at or below `max`; `None` when it would not.
    async fn rate_take(
        &self,
        key: &str,
        window: f64,
        amount: i64,
        max: i64,
    ) -> anyhow::Result<Option<i64>>;
    async fn prune_rates(&self, before: f64) -> anyhow::Result<u64>;
    async fn enqueue_delete(
        &self,
        kind: &str,
        target: &str,
        reason: &str,
        now: f64,
    ) -> anyhow::Result<()>;
    async fn due_deletes(&self, now: f64, limit: i64) -> anyhow::Result<Vec<DeleteJob>>;
    async fn delete_done(&self, id: &str) -> anyhow::Result<()>;
    async fn delete_retry(&self, id: &str, next_at: f64) -> anyhow::Result<()>;
    async fn outbox_depth(&self) -> anyhow::Result<i64>;
    /// Which of `keys` a blob or a live session still names.
    async fn live_keys(&self, keys: &[String]) -> anyhow::Result<Vec<String>>;
    /// Which of `upload_ids` belong to a live session.
    async fn live_upload_ids(&self, upload_ids: &[String]) -> anyhow::Result<Vec<String>>;
    /// Delete finished sessions (ready, aborted, failed) last touched
    /// before `before`; the count.
    async fn prune_uploads(&self, before: f64) -> anyhow::Result<u64>;
    async fn marker(&self, prefix: &str) -> anyhow::Result<Option<String>>;
    async fn put_marker(&self, prefix: &str, marker_id: &str, now: f64) -> anyhow::Result<()>;
    /// Insert `marker_id` only if the prefix has no marker yet; the stored
    /// marker either way, so replicas racing at first boot agree on one.
    async fn claim_marker(&self, prefix: &str, marker_id: &str, now: f64)
    -> anyhow::Result<String>;
    /// Confirm `pending:<marker_id>` as `marker_id`. False when the row now
    /// holds a different marker, which is left as it is.
    async fn confirm_marker(&self, prefix: &str, marker_id: &str, now: f64)
    -> anyhow::Result<bool>;
    async fn fence_tenant(&self, tenant_id: &str, now: f64) -> anyhow::Result<()>;
    async fn is_fenced(&self, tenant_id: &str) -> anyhow::Result<bool>;
    /// After the fence: abort every live session and queue every object
    /// of the tenant, then delete its blob, session and usage rows.
    async fn tenant_teardown(&self, tenant_id: &str, now: f64) -> anyhow::Result<Vec<Upload>>;
}

macro_rules! sweep_store {
    ($name:ty, $db:ty, $row:ty, $sql:expr, $pg:expr) => {
        #[async_trait::async_trait]
        impl SweepStore for $name {
            async fn rate_add(&self, key: &str, window: f64, amount: i64) -> anyhow::Result<i64> {
                let mut tx = self.pool.begin().await.context("begin rate")?;
                let n = Self::rate_add_in(&mut tx, key, window, amount).await?;
                tx.commit().await.context("commit rate")?;
                Ok(n)
            }

            async fn rate_get(&self, key: &str, window: f64) -> anyhow::Result<i64> {
                let mut tx = self.pool.begin().await.context("begin rate read")?;
                let n = Self::rate_get_in(&mut tx, key, window).await?;
                tx.commit().await.context("end rate read")?;
                Ok(n)
            }

            async fn rate_take(
                &self,
                key: &str,
                window: f64,
                amount: i64,
                max: i64,
            ) -> anyhow::Result<Option<i64>> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin rate take")?;
                sqlx::query(&sql(RATE_UPSERT))
                    .bind(key)
                    .bind(window)
                    .execute(&mut *tx)
                    .await
                    .context("rate row")?;
                let row: Option<(i64,)> = sqlx::query_as(&sql(
                    "UPDATE mail.file_rate SET amount = amount + ?3 \
                     WHERE key = ?1 AND window_start = ?2 AND amount + ?3 <= ?4 RETURNING amount",
                ))
                .bind(key)
                .bind(window)
                .bind(amount)
                .bind(max)
                .fetch_optional(&mut *tx)
                .await
                .context("rate take")?;
                tx.commit().await.context("commit rate take")?;
                Ok(row.map(|r| r.0))
            }

            async fn prune_rates(&self, before: f64) -> anyhow::Result<u64> {
                let sql = $sql;
                Ok(sqlx::query(&sql("DELETE FROM mail.file_rate WHERE window_start < ?1"))
                    .bind(before)
                    .execute(&self.pool)
                    .await
                    .context("prune rates")?
                    .rows_affected())
            }

            async fn enqueue_delete(
                &self,
                kind: &str,
                target: &str,
                reason: &str,
                now: f64,
            ) -> anyhow::Result<()> {
                let mut tx = self.pool.begin().await.context("begin enqueue delete")?;
                Self::delete_in(&mut tx, kind, target, reason, now).await?;
                tx.commit().await.context("commit enqueue delete")?;
                Ok(())
            }

            async fn due_deletes(&self, now: f64, limit: i64) -> anyhow::Result<Vec<DeleteJob>> {
                let sql = $sql;
                let rows: Vec<(String, String, String, i64)> = sqlx::query_as(&sql(
                    "SELECT id, kind, target, CAST(attempts AS BIGINT) FROM mail.object_deletes \
                     WHERE next_at <= ?1 ORDER BY next_at LIMIT ?2",
                ))
                .bind(now)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
                .context("due deletes")?;
                Ok(rows
                    .into_iter()
                    .map(|(id, kind, target, attempts)| DeleteJob { id, kind, target, attempts })
                    .collect())
            }

            async fn delete_done(&self, id: &str) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql("DELETE FROM mail.object_deletes WHERE id = ?1"))
                    .bind(id)
                    .execute(&self.pool)
                    .await
                    .context("delete done")?;
                Ok(())
            }

            async fn delete_retry(&self, id: &str, next_at: f64) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(
                    "UPDATE mail.object_deletes SET attempts = attempts + 1, next_at = ?2 WHERE id = ?1",
                ))
                .bind(id)
                .bind(next_at)
                .execute(&self.pool)
                .await
                .context("delete retry")?;
                Ok(())
            }

            async fn outbox_depth(&self) -> anyhow::Result<i64> {
                let sql = $sql;
                let (n,): (i64,) = sqlx::query_as(&sql("SELECT COUNT(*) FROM mail.object_deletes"))
                    .fetch_one(&self.pool)
                    .await
                    .context("outbox depth")?;
                Ok(n)
            }

            async fn live_keys(&self, keys: &[String]) -> anyhow::Result<Vec<String>> {
                let sql = $sql;
                let mut live = Vec::new();
                for key in keys {
                    let (n,): (i64,) = sqlx::query_as(&sql(&format!(
                        "SELECT (SELECT COUNT(*) FROM mail.blobs WHERE object_key = ?1) + \
                         (SELECT COUNT(*) FROM mail.uploads WHERE object_key = ?1 AND state IN {LIVE})"
                    )))
                    .bind(key)
                    .fetch_one(&self.pool)
                    .await
                    .context("live key")?;
                    if n > 0 {
                        live.push(key.clone());
                    }
                }
                Ok(live)
            }

            async fn live_upload_ids(&self, upload_ids: &[String]) -> anyhow::Result<Vec<String>> {
                let sql = $sql;
                let mut live = Vec::new();
                for id in upload_ids {
                    let (n,): (i64,) = sqlx::query_as(&sql(
                        "SELECT COUNT(*) FROM mail.uploads WHERE s3_upload_id = ?1 \
                         AND state IN ('uploading', 'completing')",
                    ))
                    .bind(id)
                    .fetch_one(&self.pool)
                    .await
                    .context("live upload id")?;
                    if n > 0 {
                        live.push(id.clone());
                    }
                }
                Ok(live)
            }

            async fn prune_uploads(&self, before: f64) -> anyhow::Result<u64> {
                let sql = $sql;
                Ok(sqlx::query(&sql(
                    "DELETE FROM mail.uploads WHERE state IN ('ready', 'aborted', 'failed') \
                     AND updated_at < ?1",
                ))
                .bind(before)
                .execute(&self.pool)
                .await
                .context("prune uploads")?
                .rows_affected())
            }

            async fn marker(&self, prefix: &str) -> anyhow::Result<Option<String>> {
                let sql = $sql;
                let row: Option<(String,)> = sqlx::query_as(&sql(
                    "SELECT marker_id FROM mail.files_deployment WHERE prefix = ?1",
                ))
                .bind(prefix)
                .fetch_optional(&self.pool)
                .await
                .context("deployment marker")?;
                Ok(row.map(|r| r.0))
            }

            async fn put_marker(&self, prefix: &str, marker_id: &str, now: f64) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(
                    "INSERT INTO mail.files_deployment (prefix, marker_id, created_at) VALUES (?1, ?2, ?3) \
                     ON CONFLICT (prefix) DO UPDATE SET marker_id = ?2, created_at = ?3",
                ))
                .bind(prefix)
                .bind(marker_id)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("put marker")?;
                Ok(())
            }

            async fn claim_marker(
                &self,
                prefix: &str,
                marker_id: &str,
                now: f64,
            ) -> anyhow::Result<String> {
                let sql = $sql;
                sqlx::query(&sql(
                    "INSERT INTO mail.files_deployment (prefix, marker_id, created_at) VALUES (?1, ?2, ?3) \
                     ON CONFLICT (prefix) DO NOTHING",
                ))
                .bind(prefix)
                .bind(marker_id)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("claim marker")?;
                self.marker(prefix)
                    .await?
                    .context("the claimed marker row is missing")
            }

            async fn confirm_marker(
                &self,
                prefix: &str,
                marker_id: &str,
                now: f64,
            ) -> anyhow::Result<bool> {
                let sql = $sql;
                let done = sqlx::query(&sql(
                    "UPDATE mail.files_deployment SET marker_id = ?2, created_at = ?3 \
                     WHERE prefix = ?1 AND (marker_id = 'pending:' || ?2 OR marker_id = ?2)",
                ))
                .bind(prefix)
                .bind(marker_id)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("confirm marker")?;
                Ok(done.rows_affected() == 1)
            }

            async fn fence_tenant(&self, tenant_id: &str, now: f64) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(
                    "INSERT INTO mail.tenant_fences (tenant_id, fenced_at) VALUES (?1, ?2) \
                     ON CONFLICT (tenant_id) DO NOTHING",
                ))
                .bind(tenant_id)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("fence tenant")?;
                Ok(())
            }

            async fn is_fenced(&self, tenant_id: &str) -> anyhow::Result<bool> {
                let mut tx = self.pool.begin().await.context("begin fence read")?;
                let f = self.is_fenced_in(&mut tx, tenant_id).await?;
                tx.commit().await.context("end fence read")?;
                Ok(f)
            }

            async fn tenant_teardown(&self, tenant_id: &str, now: f64) -> anyhow::Result<Vec<Upload>> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin teardown")?;
                Self::usage_lock(&mut tx, tenant_id, true).await?;
                let rows = sqlx::query(&sql(&format!(
                    "SELECT {UPLOAD_COLS} FROM mail.uploads WHERE tenant_id = ?1"
                )))
                .bind(tenant_id)
                .fetch_all(&mut *tx)
                .await
                .context("tenant uploads")?;
                let uploads: Vec<Upload> = rows.iter().map(Self::map_upload).collect();
                let keys: Vec<(Option<String>,)> = sqlx::query_as(&sql(
                    "SELECT object_key FROM mail.blobs WHERE tenant_id = ?1 AND storage = 's3'",
                ))
                .bind(tenant_id)
                .fetch_all(&mut *tx)
                .await
                .context("tenant blob keys")?;
                let mut targets: Vec<String> = keys.into_iter().filter_map(|k| k.0).collect();
                targets.extend(uploads.iter().map(|u| u.object_key.clone()));
                targets.sort();
                targets.dedup();
                for key in &targets {
                    Self::delete_in(&mut tx, "key", key, "tenant_deleted", now).await?;
                }
                for stmt in [
                    "UPDATE mail.parts SET blob_id = NULL WHERE blob_id IN (SELECT id FROM mail.blobs WHERE tenant_id = ?1)",
                    "DELETE FROM mail.blobs WHERE tenant_id = ?1",
                    "DELETE FROM mail.uploads WHERE tenant_id = ?1",
                    "DELETE FROM mail.tenant_file_usage WHERE tenant_id = ?1",
                    "DELETE FROM mail.agent_file_usage WHERE tenant_id = ?1",
                    "DELETE FROM mail.storage_requests WHERE tenant_id = ?1",
                ] {
                    sqlx::query(&sql(stmt))
                        .bind(tenant_id)
                        .execute(&mut *tx)
                        .await
                        .with_context(|| format!("teardown: {stmt}"))?;
                }
                tx.commit().await.context("commit teardown")?;
                Ok(uploads)
            }
        }
    };
}

#[cfg(feature = "backend-sqlite")]
sweep_store!(
    super::SqliteMailStore,
    sqlx::Sqlite,
    sqlx::sqlite::SqliteRow,
    |sql: &str| sql.to_string(),
    false
);

#[cfg(feature = "backend-postgres")]
sweep_store!(
    super::PostgresMailStore,
    sqlx::Postgres,
    sqlx::postgres::PgRow,
    |sql: &str| sql.replace('?', "$"),
    true
);
