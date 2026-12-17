//! Upload sessions and their compare-and-set state machine (§5.2), the
//! verify queue (§5.3), the object-delete outbox (§12.2), tenant fences,
//! the deployment marker, and rate windows (§7.4).

use anyhow::Context;
use serde::Serialize;

use super::usage_sql::{Charge, RELEASE, RESERVED_TO_S3, Reserve, TO_RESERVED, UsageStore};

pub const UPLOADING: &str = "uploading";
pub const COMPLETING: &str = "completing";
pub const VERIFYING: &str = "verifying";
pub const READY: &str = "ready";
pub const ABORTED: &str = "aborted";
pub const FAILED: &str = "failed";

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Upload {
    pub id: String,
    pub tenant_id: String,
    pub uploader_did: String,
    pub state: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub media_type: String,
    pub filename: Option<String>,
    pub part_size: i64,
    pub part_count: i32,
    pub object_key: String,
    #[serde(skip)]
    pub s3_upload_id: String,
    pub budget_window: f64,
    pub created_at: f64,
    pub updated_at: f64,
    pub expires_at: f64,
    pub last_listparts_at: f64,
    pub error: Option<String>,
}

/// Limits checked inside the create transaction.
#[derive(Clone, Copy, Debug)]
pub struct CreateLimits<'a> {
    pub charge: Charge<'a>,
    pub max_open_agent: i64,
    pub max_open_tenant: i64,
    pub failed_verify_agent: i64,
    pub failed_verify_tenant: i64,
    pub upload_bytes_tenant_day: i64,
    /// Run every check and the reservation, then roll back: the answer a
    /// real create would get, before any store call is spent on it.
    pub dry_run: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Create {
    Created,
    Fenced,
    TooManyOpen { tenant: bool },
    VerifyFailures { tenant: bool },
    UploadBudget,
    Quota(Reserve),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Settle {
    Moved,
    /// The tenant was fenced: the session is `aborted` and its object queued for delete.
    Fenced,
    /// Another actor moved the session first.
    Lost,
}

#[derive(Clone, Debug)]
pub struct Claimed {
    pub upload: Upload,
    pub attempts: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeleteJob {
    pub id: String,
    pub kind: String,
    pub target: String,
    pub attempts: i64,
}

pub fn day_window(now: f64) -> f64 {
    (now / 86_400.0).floor() * 86_400.0
}

pub fn hour_window(now: f64) -> f64 {
    (now / 3_600.0).floor() * 3_600.0
}

pub fn minute_window(now: f64) -> f64 {
    (now / 60.0).floor() * 60.0
}

#[async_trait::async_trait]
pub trait UploadStore: UsageStore {
    async fn create_upload(&self, u: &Upload, l: &CreateLimits<'_>) -> anyhow::Result<Create>;
    /// Loaded only for its uploader; anyone else sees nothing.
    async fn get_upload(&self, id: &str, uploader_did: &str) -> anyhow::Result<Option<Upload>>;
    async fn get_upload_any(&self, id: &str) -> anyhow::Result<Option<Upload>>;
    /// The uploader's sessions that still hold a reservation: uploading,
    /// then completing, then verifying, oldest first within each.
    async fn unfinished_uploads(
        &self,
        uploader_did: &str,
        limit: i64,
    ) -> anyhow::Result<Vec<Upload>>;
    async fn cas_upload(&self, id: &str, from: &str, to: &str, now: f64) -> anyhow::Result<bool>;
    /// `completing → verifying` with the fence predicate; enqueues verify.
    async fn to_verifying(&self, id: &str, now: f64) -> anyhow::Result<Settle>;
    /// `verifying → ready` with the fence predicate; inserts the blob row
    /// and moves the reservation to used.
    async fn to_ready(&self, id: &str, detected: Option<&str>, now: f64) -> anyhow::Result<Settle>;
    /// `from → aborted`; releases the reservation, refunds the upload
    /// budget, queues the object when `object_exists`.
    async fn abort_upload(
        &self,
        id: &str,
        from: &str,
        reason: &str,
        object_exists: bool,
        now: f64,
    ) -> anyhow::Result<bool>;
    /// `verifying → failed` on a definitive mismatch: release, delete,
    /// charge the failed-verify budgets.
    async fn fail_upload(&self, id: &str, reason: &str, now: f64) -> anyhow::Result<bool>;
    async fn open_uploads(
        &self,
        state: &str,
        before: f64,
        limit: i64,
    ) -> anyhow::Result<Vec<Upload>>;
    async fn uploads_due_listparts(&self, before: f64, limit: i64) -> anyhow::Result<Vec<Upload>>;
    async fn touch_listparts(&self, id: &str, now: f64) -> anyhow::Result<()>;
    async fn claim_verify(
        &self,
        worker: &str,
        now: f64,
        lease_secs: f64,
        per_tenant: i64,
    ) -> anyhow::Result<Option<Claimed>>;
    async fn renew_lease(&self, id: &str, worker: &str, until: f64) -> anyhow::Result<()>;
    async fn verify_retry(
        &self,
        id: &str,
        next_at: f64,
        error: &str,
        stalled: bool,
    ) -> anyhow::Result<()>;
    async fn stalled_verifies(&self) -> anyhow::Result<i64>;
    async fn is_stalled(&self, id: &str) -> anyhow::Result<bool>;
}

pub(super) const UPLOAD_COLS: &str = "id, tenant_id, uploader_did, state, size_bytes, sha256, \
    media_type, filename, part_size, part_count, object_key, s3_upload_id, budget_window, \
    created_at, updated_at, expires_at, last_listparts_at, error";

const NOT_FENCED: &str =
    "NOT EXISTS (SELECT 1 FROM mail.tenant_fences f WHERE f.tenant_id = mail.uploads.tenant_id)";

const INSERT_DELETE: &str = "INSERT INTO mail.object_deletes (id, kind, target, reason, next_at) \
    VALUES (?1, ?2, ?3, ?4, ?5)";

pub(super) const RATE_UPSERT: &str = "INSERT INTO mail.file_rate (key, window_start, amount) VALUES (?1, ?2, 0) \
    ON CONFLICT (key, window_start) DO NOTHING";

pub(super) const LIVE: &str = "('uploading', 'completing', 'verifying')";

macro_rules! upload_store {
    ($name:ty, $db:ty, $row:ty, $sql:expr, $pg:expr) => {
        impl $name {
            pub(super) fn map_upload(r: &$row) -> Upload {
                use sqlx::Row;
                Upload {
                    id: r.get("id"),
                    tenant_id: r.get("tenant_id"),
                    uploader_did: r.get("uploader_did"),
                    state: r.get("state"),
                    size_bytes: r.get("size_bytes"),
                    sha256: r.get("sha256"),
                    media_type: r.get("media_type"),
                    filename: r.get("filename"),
                    part_size: r.get("part_size"),
                    part_count: r.get("part_count"),
                    object_key: r.get("object_key"),
                    s3_upload_id: r.get("s3_upload_id"),
                    budget_window: r.get("budget_window"),
                    created_at: r.get("created_at"),
                    updated_at: r.get("updated_at"),
                    expires_at: r.get("expires_at"),
                    last_listparts_at: r.get("last_listparts_at"),
                    error: r.get("error"),
                }
            }

            pub(super) async fn delete_in(
                tx: &mut sqlx::Transaction<'_, $db>,
                kind: &str,
                target: &str,
                reason: &str,
                now: f64,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(INSERT_DELETE))
                    .bind(crate::ids::new_ulid())
                    .bind(kind)
                    .bind(target)
                    .bind(reason)
                    .bind(now)
                    .execute(&mut **tx)
                    .await
                    .context("queue object delete")?;
                Ok(())
            }

            pub(super) async fn rate_add_in(
                tx: &mut sqlx::Transaction<'_, $db>,
                key: &str,
                window: f64,
                amount: i64,
            ) -> anyhow::Result<i64> {
                let sql = $sql;
                sqlx::query(&sql(RATE_UPSERT))
                    .bind(key)
                    .bind(window)
                    .execute(&mut **tx)
                    .await
                    .context("rate row")?;
                let (n,): (i64,) = sqlx::query_as(&sql(
                    "UPDATE mail.file_rate SET amount = amount + ?3 \
                     WHERE key = ?1 AND window_start = ?2 RETURNING amount",
                ))
                .bind(key)
                .bind(window)
                .bind(amount)
                .fetch_one(&mut **tx)
                .await
                .context("rate add")?;
                Ok(n)
            }

            pub(super) async fn rate_get_in(
                tx: &mut sqlx::Transaction<'_, $db>,
                key: &str,
                window: f64,
            ) -> anyhow::Result<i64> {
                let sql = $sql;
                let row: Option<(i64,)> = sqlx::query_as(&sql(
                    "SELECT amount FROM mail.file_rate WHERE key = ?1 AND window_start = ?2",
                ))
                .bind(key)
                .bind(window)
                .fetch_optional(&mut **tx)
                .await
                .context("rate get")?;
                Ok(row.map(|r| r.0).unwrap_or(0))
            }

            async fn count_open(
                tx: &mut sqlx::Transaction<'_, $db>,
                column: &str,
                value: &str,
            ) -> anyhow::Result<i64> {
                let sql = $sql;
                let (n,): (i64,) = sqlx::query_as(&sql(&format!(
                    "SELECT COUNT(*) FROM mail.uploads WHERE {column} = ?1 \
                     AND state IN ('uploading', 'completing')"
                )))
                .bind(value)
                .fetch_one(&mut **tx)
                .await
                .context("count open uploads")?;
                Ok(n)
            }

            pub(super) async fn upload_in(
                tx: &mut sqlx::Transaction<'_, $db>,
                id: &str,
            ) -> anyhow::Result<Option<Upload>> {
                let sql = $sql;
                let lock = if $pg { " FOR UPDATE" } else { "" };
                let row = sqlx::query(&sql(&format!(
                    "SELECT {UPLOAD_COLS} FROM mail.uploads WHERE id = ?1{lock}"
                )))
                .bind(id)
                .fetch_optional(&mut **tx)
                .await
                .context("load upload")?;
                Ok(row.as_ref().map(Self::map_upload))
            }

            /// The tenant's shared usage lock, then the upload row lock: the
            /// order teardown takes them in, so the two cannot deadlock.
            pub(super) async fn locked_upload(
                tx: &mut sqlx::Transaction<'_, $db>,
                id: &str,
            ) -> anyhow::Result<Option<Upload>> {
                let sql = $sql;
                let tenant: Option<(String,)> =
                    sqlx::query_as(&sql("SELECT tenant_id FROM mail.uploads WHERE id = ?1"))
                        .bind(id)
                        .fetch_optional(&mut **tx)
                        .await
                        .context("upload tenant")?;
                let Some((tenant,)) = tenant else {
                    return Ok(None);
                };
                Self::usage_lock(tx, &tenant, false).await?;
                Self::upload_in(tx, id).await
            }

            /// The fence fallback: abort, release, and queue the object
            /// `CompleteMultipartUpload` already created.
            async fn fence_fallback(
                tx: &mut sqlx::Transaction<'_, $db>,
                u: &Upload,
                now: f64,
            ) -> anyhow::Result<Settle> {
                let sql = $sql;
                let fenced: Option<(String,)> = sqlx::query_as(&sql(
                    "SELECT tenant_id FROM mail.tenant_fences WHERE tenant_id = ?1",
                ))
                .bind(&u.tenant_id)
                .fetch_optional(&mut **tx)
                .await
                .context("fence check")?;
                if fenced.is_none() {
                    return Ok(Settle::Lost);
                }
                let moved = sqlx::query(&sql(
                    "UPDATE mail.uploads SET state = 'aborted', updated_at = ?3, error = 'tenant_closing' \
                     WHERE id = ?1 AND state = ?2",
                ))
                .bind(&u.id)
                .bind(&u.state)
                .bind(now)
                .execute(&mut **tx)
                .await
                .context("fence abort")?
                .rows_affected();
                if moved == 0 {
                    return Ok(Settle::Lost);
                }
                Self::move_in(tx, &u.tenant_id, &u.uploader_did, u.size_bytes, RELEASE).await?;
                Self::delete_in(tx, "key", &u.object_key, "tenant_closing", now).await?;
                sqlx::query(&sql("DELETE FROM mail.verify_jobs WHERE upload_id = ?1"))
                    .bind(&u.id)
                    .execute(&mut **tx)
                    .await
                    .context("drop verify job")?;
                Ok(Settle::Fenced)
            }
        }

        #[async_trait::async_trait]
        impl UploadStore for $name {
            async fn create_upload(
                &self,
                u: &Upload,
                l: &CreateLimits<'_>,
            ) -> anyhow::Result<Create> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin create upload")?;
                if $pg {
                    // The open-session counts and the upload-byte budget are
                    // read then acted on; one create per tenant at a time.
                    sqlx::query(&sql("SELECT pg_advisory_xact_lock(hashtext(?1))"))
                        .bind(format!("files-create:{}", u.tenant_id))
                        .execute(&mut *tx)
                        .await
                        .context("files create lock")?;
                }
                Self::usage_lock(&mut tx, &u.tenant_id, false).await?;
                if self.is_fenced_in(&mut tx, &u.tenant_id).await? {
                    return Ok(Create::Fenced);
                }
                let now = l.charge.now;
                let day = day_window(now);
                if Self::rate_get_in(&mut tx, &format!("fv:a:{}", u.uploader_did), day).await?
                    >= l.failed_verify_agent
                {
                    return Ok(Create::VerifyFailures { tenant: false });
                }
                if Self::rate_get_in(&mut tx, &format!("fv:t:{}", u.tenant_id), day).await?
                    >= l.failed_verify_tenant
                {
                    return Ok(Create::VerifyFailures { tenant: true });
                }
                if Self::count_open(&mut tx, "uploader_did", &u.uploader_did).await?
                    >= l.max_open_agent
                {
                    return Ok(Create::TooManyOpen { tenant: false });
                }
                if Self::count_open(&mut tx, "tenant_id", &u.tenant_id).await? >= l.max_open_tenant
                {
                    return Ok(Create::TooManyOpen { tenant: true });
                }
                let budget_key = format!("ub:t:{}", u.tenant_id);
                if Self::rate_get_in(&mut tx, &budget_key, u.budget_window).await? + u.size_bytes
                    > l.upload_bytes_tenant_day
                {
                    return Ok(Create::UploadBudget);
                }
                match Self::charge_in(&mut tx, &l.charge, TO_RESERVED).await? {
                    Reserve::Ok => {}
                    other => return Ok(Create::Quota(other)),
                }
                if l.dry_run {
                    return Ok(Create::Created);
                }
                Self::rate_add_in(&mut tx, &budget_key, u.budget_window, u.size_bytes).await?;
                sqlx::query(&sql(&format!(
                    "INSERT INTO mail.uploads ({UPLOAD_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, \
                     ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)"
                )))
                .bind(&u.id)
                .bind(&u.tenant_id)
                .bind(&u.uploader_did)
                .bind(&u.state)
                .bind(u.size_bytes)
                .bind(&u.sha256)
                .bind(&u.media_type)
                .bind(&u.filename)
                .bind(u.part_size)
                .bind(u.part_count)
                .bind(&u.object_key)
                .bind(&u.s3_upload_id)
                .bind(u.budget_window)
                .bind(u.created_at)
                .bind(u.updated_at)
                .bind(u.expires_at)
                .bind(u.last_listparts_at)
                .bind(&u.error)
                .execute(&mut *tx)
                .await
                .context("insert upload")?;
                tx.commit().await.context("commit create upload")?;
                Ok(Create::Created)
            }

            async fn get_upload(
                &self,
                id: &str,
                uploader_did: &str,
            ) -> anyhow::Result<Option<Upload>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!(
                    "SELECT {UPLOAD_COLS} FROM mail.uploads WHERE id = ?1 AND uploader_did = ?2"
                )))
                .bind(id)
                .bind(uploader_did)
                .fetch_optional(&self.pool)
                .await
                .context("get upload")?;
                Ok(row.as_ref().map(Self::map_upload))
            }

            async fn unfinished_uploads(
                &self,
                uploader_did: &str,
                limit: i64,
            ) -> anyhow::Result<Vec<Upload>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(&format!(
                    "SELECT {UPLOAD_COLS} FROM mail.uploads WHERE uploader_did = ?1 \
                     AND state IN ('uploading', 'completing', 'verifying') \
                     ORDER BY CASE state WHEN 'uploading' THEN 0 WHEN 'completing' THEN 1 ELSE 2 END, id \
                     LIMIT ?2"
                )))
                .bind(uploader_did)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
                .context("unfinished uploads")?;
                Ok(rows.iter().map(Self::map_upload).collect())
            }

            async fn get_upload_any(&self, id: &str) -> anyhow::Result<Option<Upload>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!(
                    "SELECT {UPLOAD_COLS} FROM mail.uploads WHERE id = ?1"
                )))
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .context("get upload")?;
                Ok(row.as_ref().map(Self::map_upload))
            }

            async fn cas_upload(
                &self,
                id: &str,
                from: &str,
                to: &str,
                now: f64,
            ) -> anyhow::Result<bool> {
                let sql = $sql;
                let n = sqlx::query(&sql(
                    "UPDATE mail.uploads SET state = ?3, updated_at = ?4 WHERE id = ?1 AND state = ?2",
                ))
                .bind(id)
                .bind(from)
                .bind(to)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("cas upload")?
                .rows_affected();
                Ok(n == 1)
            }

            async fn to_verifying(&self, id: &str, now: f64) -> anyhow::Result<Settle> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin verifying")?;
                let Some(u) = Self::locked_upload(&mut tx, id).await? else {
                    return Ok(Settle::Lost);
                };
                let moved = sqlx::query(&sql(&format!(
                    "UPDATE mail.uploads SET state = 'verifying', updated_at = ?2 \
                     WHERE id = ?1 AND state = 'completing' AND {NOT_FENCED}"
                )))
                .bind(id)
                .bind(now)
                .execute(&mut *tx)
                .await
                .context("cas verifying")?
                .rows_affected();
                let outcome = if moved == 1 {
                    sqlx::query(&sql(
                        "INSERT INTO mail.verify_jobs (upload_id, tenant_id, next_at) VALUES (?1, ?2, ?3) \
                         ON CONFLICT (upload_id) DO NOTHING",
                    ))
                    .bind(id)
                    .bind(&u.tenant_id)
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .context("enqueue verify")?;
                    Settle::Moved
                } else if u.state == COMPLETING {
                    Self::fence_fallback(&mut tx, &u, now).await?
                } else {
                    Settle::Lost
                };
                tx.commit().await.context("commit verifying")?;
                Ok(outcome)
            }

            async fn to_ready(
                &self,
                id: &str,
                detected: Option<&str>,
                now: f64,
            ) -> anyhow::Result<Settle> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin ready")?;
                let Some(u) = Self::locked_upload(&mut tx, id).await? else {
                    return Ok(Settle::Lost);
                };
                let moved = sqlx::query(&sql(&format!(
                    "UPDATE mail.uploads SET state = 'ready', updated_at = ?2 \
                     WHERE id = ?1 AND state = 'verifying' AND {NOT_FENCED}"
                )))
                .bind(id)
                .bind(now)
                .execute(&mut *tx)
                .await
                .context("cas ready")?
                .rows_affected();
                if moved == 0 {
                    let outcome = if u.state == VERIFYING {
                        Self::fence_fallback(&mut tx, &u, now).await?
                    } else {
                        Settle::Lost
                    };
                    tx.commit().await.context("commit ready fallback")?;
                    return Ok(outcome);
                }
                sqlx::query(&sql(
                    "INSERT INTO mail.blobs (id, tenant_id, uploader_did, sha256, size_bytes, media_type, \
                     filename, content, created_at, expires_at, storage, object_key, state, detected_type) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 's3', ?11, 'ready', ?12)",
                ))
                .bind(&u.id)
                .bind(&u.tenant_id)
                .bind(&u.uploader_did)
                .bind(&u.sha256)
                .bind(u.size_bytes)
                .bind(&u.media_type)
                .bind(&u.filename)
                .bind(Vec::<u8>::new())
                .bind(now)
                .bind(u.expires_at.max(now + 86_400.0))
                .bind(&u.object_key)
                .bind(detected)
                .execute(&mut *tx)
                .await
                .context("insert s3 blob")?;
                Self::move_in(&mut tx, &u.tenant_id, &u.uploader_did, u.size_bytes, RESERVED_TO_S3)
                    .await?;
                sqlx::query(&sql("DELETE FROM mail.verify_jobs WHERE upload_id = ?1"))
                    .bind(id)
                    .execute(&mut *tx)
                    .await
                    .context("drop verify job")?;
                tx.commit().await.context("commit ready")?;
                Ok(Settle::Moved)
            }

            async fn abort_upload(
                &self,
                id: &str,
                from: &str,
                reason: &str,
                object_exists: bool,
                now: f64,
            ) -> anyhow::Result<bool> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin abort")?;
                let Some(u) = Self::locked_upload(&mut tx, id).await? else {
                    return Ok(false);
                };
                let moved = sqlx::query(&sql(
                    "UPDATE mail.uploads SET state = 'aborted', updated_at = ?3, error = ?4 \
                     WHERE id = ?1 AND state = ?2",
                ))
                .bind(id)
                .bind(from)
                .bind(now)
                .bind(reason)
                .execute(&mut *tx)
                .await
                .context("cas aborted")?
                .rows_affected();
                if moved == 0 {
                    return Ok(false);
                }
                Self::move_in(&mut tx, &u.tenant_id, &u.uploader_did, u.size_bytes, RELEASE).await?;
                Self::rate_add_in(&mut tx, &format!("ub:t:{}", u.tenant_id), u.budget_window, -u.size_bytes)
                    .await?;
                sqlx::query(&sql("DELETE FROM mail.verify_jobs WHERE upload_id = ?1"))
                    .bind(id)
                    .execute(&mut *tx)
                    .await
                    .context("drop verify job")?;
                if object_exists {
                    Self::delete_in(&mut tx, "key", &u.object_key, reason, now).await?;
                }
                tx.commit().await.context("commit abort")?;
                Ok(true)
            }

            async fn fail_upload(&self, id: &str, reason: &str, now: f64) -> anyhow::Result<bool> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin fail")?;
                let Some(u) = Self::locked_upload(&mut tx, id).await? else {
                    return Ok(false);
                };
                let moved = sqlx::query(&sql(
                    "UPDATE mail.uploads SET state = 'failed', updated_at = ?2, error = ?3 \
                     WHERE id = ?1 AND state = 'verifying'",
                ))
                .bind(id)
                .bind(now)
                .bind(reason)
                .execute(&mut *tx)
                .await
                .context("cas failed")?
                .rows_affected();
                if moved == 0 {
                    return Ok(false);
                }
                Self::move_in(&mut tx, &u.tenant_id, &u.uploader_did, u.size_bytes, RELEASE).await?;
                Self::delete_in(&mut tx, "key", &u.object_key, reason, now).await?;
                let day = day_window(now);
                Self::rate_add_in(&mut tx, &format!("fv:a:{}", u.uploader_did), day, 1).await?;
                Self::rate_add_in(&mut tx, &format!("fv:t:{}", u.tenant_id), day, 1).await?;
                sqlx::query(&sql("DELETE FROM mail.verify_jobs WHERE upload_id = ?1"))
                    .bind(id)
                    .execute(&mut *tx)
                    .await
                    .context("drop verify job")?;
                tx.commit().await.context("commit fail")?;
                Ok(true)
            }

            async fn open_uploads(
                &self,
                state: &str,
                before: f64,
                limit: i64,
            ) -> anyhow::Result<Vec<Upload>> {
                let sql = $sql;
                let column = if state == UPLOADING { "expires_at" } else { "updated_at" };
                let rows = sqlx::query(&sql(&format!(
                    "SELECT {UPLOAD_COLS} FROM mail.uploads WHERE state = ?1 AND {column} < ?2 \
                     ORDER BY {column} LIMIT ?3"
                )))
                .bind(state)
                .bind(before)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
                .context("open uploads")?;
                Ok(rows.iter().map(Self::map_upload).collect())
            }

            async fn uploads_due_listparts(
                &self,
                before: f64,
                limit: i64,
            ) -> anyhow::Result<Vec<Upload>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(&format!(
                    "SELECT {UPLOAD_COLS} FROM mail.uploads WHERE state = 'uploading' \
                     AND last_listparts_at < ?1 ORDER BY last_listparts_at, id LIMIT ?2"
                )))
                .bind(before)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
                .context("uploads due listparts")?;
                Ok(rows.iter().map(Self::map_upload).collect())
            }

            async fn touch_listparts(&self, id: &str, now: f64) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql("UPDATE mail.uploads SET last_listparts_at = ?2 WHERE id = ?1"))
                    .bind(id)
                    .bind(now)
                    .execute(&self.pool)
                    .await
                    .context("touch listparts")?;
                Ok(())
            }

            async fn claim_verify(
                &self,
                worker: &str,
                now: f64,
                lease_secs: f64,
                per_tenant: i64,
            ) -> anyhow::Result<Option<Claimed>> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin claim")?;
                if $pg {
                    sqlx::query(&sql("SELECT pg_advisory_xact_lock(hashtext('files-verify-claim'))"))
                        .execute(&mut *tx)
                        .await
                        .context("claim lock")?;
                }
                let pick: Option<(String, String, i64)> = sqlx::query_as(&sql(
                    "SELECT j.upload_id, j.tenant_id, CAST(j.attempts AS BIGINT) FROM mail.verify_jobs j \
                     LEFT JOIN mail.verify_tenant_cursor c ON c.tenant_id = j.tenant_id \
                     WHERE j.next_at <= ?1 AND j.lease_until < ?1 AND j.stalled = 0 \
                     AND (SELECT COUNT(*) FROM mail.verify_jobs l WHERE l.tenant_id = j.tenant_id \
                          AND l.lease_until >= ?1) < ?2 \
                     ORDER BY COALESCE(c.last_claimed_at, 0), j.next_at, j.upload_id LIMIT 1",
                ))
                .bind(now)
                .bind(per_tenant)
                .fetch_optional(&mut *tx)
                .await
                .context("pick verify job")?;
                let Some((id, tenant, attempts)) = pick else {
                    return Ok(None);
                };
                let won = sqlx::query(&sql(
                    "UPDATE mail.verify_jobs SET lease_owner = ?2, lease_until = ?3, attempts = attempts + 1 \
                     WHERE upload_id = ?1 AND lease_until < ?4",
                ))
                .bind(&id)
                .bind(worker)
                .bind(now + lease_secs)
                .bind(now)
                .execute(&mut *tx)
                .await
                .context("lease verify job")?
                .rows_affected();
                if won == 0 {
                    return Ok(None);
                }
                sqlx::query(&sql(
                    "INSERT INTO mail.verify_tenant_cursor (tenant_id, last_claimed_at) VALUES (?1, ?2) \
                     ON CONFLICT (tenant_id) DO UPDATE SET last_claimed_at = ?2",
                ))
                .bind(&tenant)
                .bind(now)
                .execute(&mut *tx)
                .await
                .context("stamp tenant cursor")?;
                let upload = Self::upload_in(&mut tx, &id).await?.context("verify job without upload")?;
                tx.commit().await.context("commit claim")?;
                Ok(Some(Claimed {
                    upload,
                    attempts: attempts + 1,
                }))
            }

            async fn renew_lease(&self, id: &str, worker: &str, until: f64) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(
                    "UPDATE mail.verify_jobs SET lease_until = ?3 WHERE upload_id = ?1 AND lease_owner = ?2",
                ))
                .bind(id)
                .bind(worker)
                .bind(until)
                .execute(&self.pool)
                .await
                .context("renew lease")?;
                Ok(())
            }

            async fn verify_retry(
                &self,
                id: &str,
                next_at: f64,
                error: &str,
                stalled: bool,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(
                    "UPDATE mail.verify_jobs SET next_at = ?2, last_error = ?3, stalled = ?4, \
                     lease_until = 0, lease_owner = NULL WHERE upload_id = ?1",
                ))
                .bind(id)
                .bind(next_at)
                .bind(error)
                .bind(stalled as i32)
                .execute(&self.pool)
                .await
                .context("verify retry")?;
                Ok(())
            }

            async fn stalled_verifies(&self) -> anyhow::Result<i64> {
                let sql = $sql;
                let (n,): (i64,) =
                    sqlx::query_as(&sql("SELECT COUNT(*) FROM mail.verify_jobs WHERE stalled = 1"))
                        .fetch_one(&self.pool)
                        .await
                        .context("stalled verifies")?;
                Ok(n)
            }

            async fn is_stalled(&self, id: &str) -> anyhow::Result<bool> {
                let sql = $sql;
                let (n,): (i64,) = sqlx::query_as(&sql(
                    "SELECT COUNT(*) FROM mail.verify_jobs WHERE upload_id = ?1 AND stalled = 1",
                ))
                .bind(id)
                .fetch_one(&self.pool)
                .await
                .context("stalled?")?;
                Ok(n > 0)
            }

        }

        impl $name {
            pub(super) async fn is_fenced_in(
                &self,
                tx: &mut sqlx::Transaction<'_, $db>,
                tenant_id: &str,
            ) -> anyhow::Result<bool> {
                let sql = $sql;
                let row: Option<(String,)> = sqlx::query_as(&sql(
                    "SELECT tenant_id FROM mail.tenant_fences WHERE tenant_id = ?1",
                ))
                .bind(tenant_id)
                .fetch_optional(&mut **tx)
                .await
                .context("fence check")?;
                Ok(row.is_some())
            }
        }
    };
}

#[cfg(feature = "backend-sqlite")]
upload_store!(
    super::SqliteMailStore,
    sqlx::Sqlite,
    sqlx::sqlite::SqliteRow,
    |sql: &str| sql.to_string(),
    false
);

#[cfg(feature = "backend-postgres")]
upload_store!(
    super::PostgresMailStore,
    sqlx::Postgres,
    sqlx::postgres::PgRow,
    |sql: &str| sql.replace('?', "$"),
    true
);
