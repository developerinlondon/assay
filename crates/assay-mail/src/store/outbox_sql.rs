//! Delivery endpoints, A2A push configs and the delivery job queue.

use anyhow::Context;
use serde::Serialize;

use crate::ids::new_ulid;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Endpoint {
    pub id: String,
    pub did: String,
    pub tenant_id: String,
    pub kind: String,
    pub url: String,
    #[serde(skip)]
    pub secret_enc: String,
    /// HTTP auth scheme sent with each delivery, e.g. `Bearer`.
    pub auth_scheme: Option<String>,
    #[serde(skip)]
    pub auth_enc: Option<String>,
    pub created_by: String,
    pub created_at: f64,
    pub updated_at: f64,
    pub last_ok_at: Option<f64>,
    pub last_error_at: Option<f64>,
    pub last_error: Option<String>,
    /// CloudEvents HTTP content mode for `webhook`: `structured` or `binary`.
    pub ce_mode: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PushConfig {
    pub id: String,
    pub task_id: String,
    pub owner_did: String,
    pub url: String,
    pub token_enc: Option<String>,
    pub auth_scheme: Option<String>,
    pub auth_enc: Option<String>,
    pub secret_enc: String,
    pub created_at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub id: String,
    pub seq: i32,
    pub target: String,
    pub event: String,
    pub message_id: String,
    pub attempts: i32,
}

#[derive(Clone, Debug)]
pub enum JobResult {
    Delivered {
        status: u16,
    },
    Retry {
        at: f64,
        status: Option<u16>,
        error: String,
    },
    Dead {
        status: Option<u16>,
        error: String,
    },
}

pub const MAX_PUSH_CONFIGS_PER_TASK: i64 = 4;

/// Jobs that may wait for one endpoint; past it a doorbell is not queued
/// (the message is still stored and pulled).
pub const MAX_PENDING_PER_TARGET: i64 = 1000;

/// One test delivery per endpoint per this many seconds.
pub const TEST_INTERVAL_SECS: f64 = 60.0;

#[derive(Clone, Debug, PartialEq)]
pub enum TestQueued {
    Queued(String),
    /// A test for this endpoint has not finished yet.
    Pending,
    /// The last test was queued less than [`TEST_INTERVAL_SECS`] ago.
    TooSoon,
}

#[async_trait::async_trait]
pub trait OutboxStore: Send + Sync + 'static {
    /// Create or replace the endpoint for `endpoint.did`. Replacing drops
    /// the old endpoint's pending jobs.
    async fn put_endpoint(&self, endpoint: &Endpoint) -> anyhow::Result<()>;
    async fn get_endpoint(&self, did: &str) -> anyhow::Result<Option<Endpoint>>;
    async fn get_endpoint_by_id(&self, id: &str) -> anyhow::Result<Option<Endpoint>>;
    async fn delete_endpoint(&self, did: &str) -> anyhow::Result<bool>;
    async fn rotate_endpoint_secret(
        &self,
        did: &str,
        secret_enc: &str,
        now: f64,
    ) -> anyhow::Result<bool>;
    async fn record_endpoint_outcome(
        &self,
        id: &str,
        error: Option<&str>,
        now: f64,
    ) -> anyhow::Result<()>;
    /// Queue an `endpoint.test` doorbell; returns the job id.
    async fn enqueue_test(&self, endpoint_id: &str, now: f64) -> anyhow::Result<TestQueued>;

    /// `false` when the task already has the maximum number of configs.
    async fn create_push_config(&self, config: &PushConfig) -> anyhow::Result<bool>;
    async fn get_push_config(&self, task_id: &str, id: &str) -> anyhow::Result<Option<PushConfig>>;
    async fn get_push_config_by_id(&self, id: &str) -> anyhow::Result<Option<PushConfig>>;
    async fn list_push_configs(&self, task_id: &str) -> anyhow::Result<Vec<PushConfig>>;
    async fn delete_push_config(&self, task_id: &str, id: &str) -> anyhow::Result<bool>;

    /// Claim up to `limit` due jobs, each locked until `now + lock_secs`.
    /// A job another worker holds is skipped.
    async fn claim_due(&self, now: f64, lock_secs: f64, limit: i64) -> anyhow::Result<Vec<Job>>;
    /// Record an attempt. Ignored when the job was re-armed since the claim
    /// (`seq` moved on), so a stale success never hides a newer state.
    async fn finish_job(&self, job: &Job, result: &JobResult, now: f64) -> anyhow::Result<()>;
    /// The newest delivery job for `target` (`endpoint:<id>`), as
    /// `{job_id, event, state, attempts, http_status, error, at}`.
    async fn last_job(&self, target: &str) -> anyhow::Result<Option<serde_json::Value>>;
}

const ENDPOINT_COLS: &str = "id, did, tenant_id, kind, url, secret_enc, auth_scheme, auth_enc, \
    created_by, created_at, updated_at, last_ok_at, last_error_at, last_error, ce_mode";

const PUSH_COLS: &str =
    "id, task_id, owner_did, url, token_enc, auth_scheme, auth_enc, secret_enc, created_at";

const DROP_ENDPOINT_JOBS: &str = "DELETE FROM mail.delivery_jobs WHERE state = 'pending' \
    AND target = (SELECT 'endpoint:' || id FROM mail.endpoints WHERE did = ?1)";

const UPSERT_ENDPOINT: &str = "INSERT INTO mail.endpoints (id, did, tenant_id, kind, url, \
    secret_enc, auth_scheme, auth_enc, created_by, created_at, updated_at, ce_mode) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11) \
    ON CONFLICT (did) DO UPDATE SET id = excluded.id, kind = excluded.kind, url = excluded.url, \
    secret_enc = excluded.secret_enc, auth_scheme = excluded.auth_scheme, \
    auth_enc = excluded.auth_enc, created_by = excluded.created_by, \
    updated_at = excluded.updated_at, ce_mode = excluded.ce_mode, last_ok_at = NULL, last_error_at = NULL, last_error = NULL";

/// Targets with a due job, nothing in flight and no job waiting out a
/// retry delay (a failed attempt holds its target for at most 5 minutes;
/// the job itself keeps its own backoff), least recently attempted first (a target never attempted
/// goes first), so slow targets take turns instead of holding every batch.
const DUE_TARGETS: &str = "SELECT j.target, MIN(j.next_attempt_at) AS due, \
    COALESCE((SELECT MAX(a.updated_at) FROM mail.delivery_jobs a \
        WHERE a.target = j.target AND a.attempts > 0), 0) AS last_try \
    FROM mail.delivery_jobs j \
    WHERE j.state = 'pending' AND j.next_attempt_at <= ?1 \
    AND (j.locked_until IS NULL OR j.locked_until < ?1) \
    AND NOT EXISTS (SELECT 1 FROM mail.delivery_jobs k WHERE k.target = j.target \
        AND k.state = 'pending' AND k.locked_until >= ?1) \
    AND NOT EXISTS (SELECT 1 FROM mail.delivery_jobs b WHERE b.target = j.target \
        AND b.state = 'pending' AND b.attempts > 0 AND b.next_attempt_at > ?1 \
        AND b.updated_at > ?1 - 300) \
    GROUP BY j.target ORDER BY last_try, due LIMIT ?2";

/// The oldest due job of one target.
const DUE_OF_TARGET: &str = "SELECT id, seq FROM mail.delivery_jobs \
    WHERE target = ?1 AND state = 'pending' AND next_attempt_at <= ?2 \
    AND (locked_until IS NULL OR locked_until < ?2) ORDER BY next_attempt_at LIMIT 1";

/// Claim one job, only while no other job of its target is in flight, so a
/// slow receiver holds at most one worker slot at a time.
const CLAIM: &str = "UPDATE mail.delivery_jobs SET locked_until = ?1, attempts = attempts + 1, \
    updated_at = ?2 WHERE id = ?3 AND seq = ?4 AND state = 'pending' \
    AND (locked_until IS NULL OR locked_until < ?2) \
    AND NOT EXISTS (SELECT 1 FROM mail.delivery_jobs k WHERE k.target = ?5 \
        AND k.id <> ?3 AND k.state = 'pending' AND k.locked_until >= ?2)";

const LOAD_JOB: &str =
    "SELECT id, seq, target, event, message_id, attempts FROM mail.delivery_jobs WHERE id = ?1";

const FINISH: &str = "UPDATE mail.delivery_jobs SET state = ?1, next_attempt_at = ?2, \
    locked_until = NULL, last_status = ?3, last_error = ?4, updated_at = ?5 \
    WHERE id = ?6 AND seq = ?7";

macro_rules! outbox_store {
    ($name:ty, $row:ty, $sql:expr, $lock:expr) => {
        impl $name {
            fn map_endpoint(row: &$row) -> Endpoint {
                use sqlx::Row;
                Endpoint {
                    id: row.get("id"),
                    did: row.get("did"),
                    tenant_id: row.get("tenant_id"),
                    kind: row.get("kind"),
                    url: row.get("url"),
                    secret_enc: row.get("secret_enc"),
                    auth_scheme: row.get("auth_scheme"),
                    auth_enc: row.get("auth_enc"),
                    created_by: row.get("created_by"),
                    created_at: row.get("created_at"),
                    updated_at: row.get("updated_at"),
                    last_ok_at: row.get("last_ok_at"),
                    last_error_at: row.get("last_error_at"),
                    last_error: row.get("last_error"),
                    ce_mode: row.get("ce_mode"),
                }
            }

            fn map_push(row: &$row) -> PushConfig {
                use sqlx::Row;
                PushConfig {
                    id: row.get("id"),
                    task_id: row.get("task_id"),
                    owner_did: row.get("owner_did"),
                    url: row.get("url"),
                    token_enc: row.get("token_enc"),
                    auth_scheme: row.get("auth_scheme"),
                    auth_enc: row.get("auth_enc"),
                    secret_enc: row.get("secret_enc"),
                    created_at: row.get("created_at"),
                }
            }

            async fn one_endpoint(
                &self,
                column: &str,
                value: &str,
            ) -> anyhow::Result<Option<Endpoint>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!(
                    "SELECT {ENDPOINT_COLS} FROM mail.endpoints WHERE {column} = ?1"
                )))
                .bind(value)
                .fetch_optional(&self.pool)
                .await
                .context("select mail.endpoints")?;
                Ok(row.as_ref().map(Self::map_endpoint))
            }

            async fn push_where(
                &self,
                filter: &str,
                a: &str,
                b: Option<&str>,
            ) -> anyhow::Result<Vec<PushConfig>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(&format!(
                    "SELECT {PUSH_COLS} FROM mail.push_configs WHERE {filter} ORDER BY id"
                )))
                .bind(a)
                .bind(b)
                .fetch_all(&self.pool)
                .await
                .context("select mail.push_configs")?;
                Ok(rows.iter().map(Self::map_push).collect())
            }
        }

        #[async_trait::async_trait]
        impl OutboxStore for $name {
            async fn put_endpoint(&self, e: &Endpoint) -> anyhow::Result<()> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin put endpoint")?;
                sqlx::query(&sql(DROP_ENDPOINT_JOBS))
                    .bind(&e.did)
                    .execute(&mut *tx)
                    .await
                    .context("drop old endpoint jobs")?;
                sqlx::query(&sql(UPSERT_ENDPOINT))
                    .bind(&e.id)
                    .bind(&e.did)
                    .bind(&e.tenant_id)
                    .bind(&e.kind)
                    .bind(&e.url)
                    .bind(&e.secret_enc)
                    .bind(&e.auth_scheme)
                    .bind(&e.auth_enc)
                    .bind(&e.created_by)
                    .bind(e.created_at)
                    .bind(&e.ce_mode)
                    .execute(&mut *tx)
                    .await
                    .context("upsert mail.endpoints")?;
                tx.commit().await.context("commit put endpoint")?;
                Ok(())
            }

            async fn last_job(&self, target: &str) -> anyhow::Result<Option<serde_json::Value>> {
                use sqlx::Row;
                let sql = $sql;
                let row = sqlx::query(&sql(
                    "SELECT id, event, state, attempts, last_status, last_error, updated_at \
                     FROM mail.delivery_jobs WHERE target = ?1 \
                     ORDER BY updated_at DESC, seq DESC LIMIT 1",
                ))
                .bind(target)
                .fetch_optional(&self.pool)
                .await
                .context("select last delivery job")?;
                Ok(row.map(|r| {
                    serde_json::json!({
                        "job_id": r.get::<String, _>("id"),
                        "event": r.get::<String, _>("event"),
                        "state": r.get::<String, _>("state"),
                        "attempts": r.get::<i32, _>("attempts"),
                        "http_status": r.get::<Option<i32>, _>("last_status"),
                        "error": r.get::<Option<String>, _>("last_error"),
                        "at": r.get::<f64, _>("updated_at"),
                    })
                }))
            }

            async fn get_endpoint(&self, did: &str) -> anyhow::Result<Option<Endpoint>> {
                self.one_endpoint("did", did).await
            }

            async fn get_endpoint_by_id(&self, id: &str) -> anyhow::Result<Option<Endpoint>> {
                self.one_endpoint("id", id).await
            }

            async fn delete_endpoint(&self, did: &str) -> anyhow::Result<bool> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin delete endpoint")?;
                sqlx::query(&sql(DROP_ENDPOINT_JOBS))
                    .bind(did)
                    .execute(&mut *tx)
                    .await
                    .context("drop endpoint jobs")?;
                let gone = sqlx::query(&sql("DELETE FROM mail.endpoints WHERE did = ?1"))
                    .bind(did)
                    .execute(&mut *tx)
                    .await
                    .context("delete mail.endpoints")?
                    .rows_affected();
                tx.commit().await.context("commit delete endpoint")?;
                Ok(gone > 0)
            }

            async fn rotate_endpoint_secret(
                &self,
                did: &str,
                secret_enc: &str,
                now: f64,
            ) -> anyhow::Result<bool> {
                let sql = $sql;
                let done = sqlx::query(&sql(
                    "UPDATE mail.endpoints SET secret_enc = ?1, updated_at = ?2 WHERE did = ?3",
                ))
                .bind(secret_enc)
                .bind(now)
                .bind(did)
                .execute(&self.pool)
                .await
                .context("rotate endpoint secret")?;
                Ok(done.rows_affected() > 0)
            }

            async fn record_endpoint_outcome(
                &self,
                id: &str,
                error: Option<&str>,
                now: f64,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                let stmt = if error.is_some() {
                    "UPDATE mail.endpoints SET last_error_at = ?1, last_error = ?2 WHERE id = ?3"
                } else {
                    "UPDATE mail.endpoints SET last_ok_at = ?1, last_error = ?2 WHERE id = ?3"
                };
                sqlx::query(&sql(stmt))
                    .bind(now)
                    .bind(error)
                    .bind(id)
                    .execute(&self.pool)
                    .await
                    .context("record endpoint outcome")?;
                Ok(())
            }

            async fn enqueue_test(
                &self,
                endpoint_id: &str,
                now: f64,
            ) -> anyhow::Result<TestQueued> {
                use sqlx::Row;
                let sql = $sql;
                let target = format!("endpoint:{endpoint_id}");
                let mut tx = self.pool.begin().await.context("begin endpoint test")?;
                let lock: Option<&str> = $lock;
                if let Some(lock) = lock {
                    sqlx::query(&sql(lock))
                        .bind(format!("test:{target}"))
                        .execute(&mut *tx)
                        .await
                        .context("lock endpoint test")?;
                }
                let last = sqlx::query(&sql("SELECT state, created_at FROM mail.delivery_jobs \
                     WHERE target = ?1 AND event = 'endpoint.test' \
                     ORDER BY created_at DESC LIMIT 1"))
                .bind(&target)
                .fetch_optional(&mut *tx)
                .await
                .context("last endpoint test")?;
                if let Some(row) = last {
                    if row.get::<String, _>("state") == "pending" {
                        return Ok(TestQueued::Pending);
                    }
                    if row.get::<f64, _>("created_at") > now - TEST_INTERVAL_SECS {
                        return Ok(TestQueued::TooSoon);
                    }
                }
                let id = new_ulid();
                sqlx::query(&sql(
                    "INSERT INTO mail.delivery_jobs (id, seq, target, event, message_id, state, \
                     attempts, next_attempt_at, created_at, updated_at) \
                     VALUES (?1, 1, ?2, 'endpoint.test', ?1, 'pending', 0, ?3, ?3, ?3)",
                ))
                .bind(&id)
                .bind(&target)
                .bind(now)
                .execute(&mut *tx)
                .await
                .context("queue endpoint test")?;
                tx.commit().await.context("commit endpoint test")?;
                Ok(TestQueued::Queued(id))
            }

            async fn create_push_config(&self, c: &PushConfig) -> anyhow::Result<bool> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin push config")?;
                let lock: Option<&str> = $lock;
                if let Some(lock) = lock {
                    sqlx::query(&sql(lock))
                        .bind(format!("push-configs:{}", c.task_id))
                        .execute(&mut *tx)
                        .await
                        .context("lock push configs")?;
                }
                let (count,): (i64,) = sqlx::query_as(&sql(
                    "SELECT COUNT(*) FROM mail.push_configs WHERE task_id = ?1",
                ))
                .bind(&c.task_id)
                .fetch_one(&mut *tx)
                .await
                .context("count push configs")?;
                if count >= MAX_PUSH_CONFIGS_PER_TASK {
                    return Ok(false);
                }
                sqlx::query(&sql(&format!(
                    "INSERT INTO mail.push_configs ({PUSH_COLS}) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
                )))
                .bind(&c.id)
                .bind(&c.task_id)
                .bind(&c.owner_did)
                .bind(&c.url)
                .bind(&c.token_enc)
                .bind(&c.auth_scheme)
                .bind(&c.auth_enc)
                .bind(&c.secret_enc)
                .bind(c.created_at)
                .execute(&mut *tx)
                .await
                .context("insert push config")?;
                tx.commit().await.context("commit push config")?;
                Ok(true)
            }

            async fn get_push_config(
                &self,
                task_id: &str,
                id: &str,
            ) -> anyhow::Result<Option<PushConfig>> {
                Ok(self
                    .push_where("task_id = ?1 AND id = ?2", task_id, Some(id))
                    .await?
                    .pop())
            }

            async fn get_push_config_by_id(&self, id: &str) -> anyhow::Result<Option<PushConfig>> {
                Ok(self
                    .push_where("id = ?1 AND ?2 IS NULL", id, None)
                    .await?
                    .pop())
            }

            async fn list_push_configs(&self, task_id: &str) -> anyhow::Result<Vec<PushConfig>> {
                self.push_where("task_id = ?1 AND ?2 IS NULL", task_id, None)
                    .await
            }

            async fn delete_push_config(&self, task_id: &str, id: &str) -> anyhow::Result<bool> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin delete push")?;
                sqlx::query(&sql(
                    "DELETE FROM mail.delivery_jobs WHERE target = ?1 AND state = 'pending'",
                ))
                .bind(format!("push:{id}"))
                .execute(&mut *tx)
                .await
                .context("drop push jobs")?;
                let gone = sqlx::query(&sql(
                    "DELETE FROM mail.push_configs WHERE task_id = ?1 AND id = ?2",
                ))
                .bind(task_id)
                .bind(id)
                .execute(&mut *tx)
                .await
                .context("delete push config")?
                .rows_affected();
                tx.commit().await.context("commit delete push")?;
                Ok(gone > 0)
            }

            async fn claim_due(
                &self,
                now: f64,
                lock_secs: f64,
                limit: i64,
            ) -> anyhow::Result<Vec<Job>> {
                use sqlx::Row;
                let sql = $sql;
                let targets = sqlx::query(&sql(DUE_TARGETS))
                    .bind(now)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await
                    .context("select due targets")?;
                let mut claimed = Vec::new();
                for t in &targets {
                    let target: String = t.get("target");
                    let Some(row) = sqlx::query(&sql(DUE_OF_TARGET))
                        .bind(&target)
                        .bind(now)
                        .fetch_optional(&self.pool)
                        .await
                        .context("select due job")?
                    else {
                        continue;
                    };
                    let id: String = row.get("id");
                    let seq: i32 = row.get("seq");
                    let won = sqlx::query(&sql(CLAIM))
                        .bind(now + lock_secs)
                        .bind(now)
                        .bind(&id)
                        .bind(seq)
                        .bind(&target)
                        .execute(&self.pool)
                        .await
                        .context("claim job")?
                        .rows_affected();
                    if won == 0 {
                        continue;
                    }
                    if let Some(job) = sqlx::query(&sql(LOAD_JOB))
                        .bind(&id)
                        .fetch_optional(&self.pool)
                        .await
                        .context("load job")?
                    {
                        claimed.push(Job {
                            id: job.get("id"),
                            seq: job.get("seq"),
                            target: job.get("target"),
                            event: job.get("event"),
                            message_id: job.get("message_id"),
                            attempts: job.get("attempts"),
                        });
                    }
                }
                Ok(claimed)
            }

            async fn finish_job(
                &self,
                job: &Job,
                result: &JobResult,
                now: f64,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                let (state, next, status, error) = match result {
                    JobResult::Delivered { status } => ("delivered", now, Some(*status), None),
                    JobResult::Retry { at, status, error } => {
                        ("pending", *at, *status, Some(error.as_str()))
                    }
                    JobResult::Dead { status, error } => {
                        ("dead", now, *status, Some(error.as_str()))
                    }
                };
                sqlx::query(&sql(FINISH))
                    .bind(state)
                    .bind(next)
                    .bind(status.map(i32::from))
                    .bind(error)
                    .bind(now)
                    .bind(&job.id)
                    .bind(job.seq)
                    .execute(&self.pool)
                    .await
                    .context("finish job")?;
                Ok(())
            }
        }
    };
}

#[cfg(feature = "backend-sqlite")]
outbox_store!(
    super::SqliteMailStore,
    sqlx::sqlite::SqliteRow,
    |sql: &str| sql.to_string(),
    None
);

#[cfg(feature = "backend-postgres")]
outbox_store!(
    super::PostgresMailStore,
    sqlx::postgres::PgRow,
    |sql: &str| sql.replace('?', "$"),
    Some("SELECT pg_advisory_xact_lock(hashtext(?1))")
);
