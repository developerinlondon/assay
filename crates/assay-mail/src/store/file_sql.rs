//! An agent's (or the owner's) view of stored files: listing, the live
//! messages that reference a file, and deletion under a row lock (§10.2).

use anyhow::Context;
use serde::Serialize;

use super::files_sql::{UPLOAD_COLS, UploadStore};
use super::usage_sql::{RELEASE, REMOVE_DB, REMOVE_S3};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FileItem {
    pub blob_id: String,
    pub uploader_did: String,
    pub filename: Option<String>,
    pub media_type: String,
    pub size: i64,
    pub state: String,
    pub backend: String,
    pub created_at: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FileRef {
    pub message_id: String,
    pub task_id: String,
    pub sender_did: String,
    pub recipient_did: String,
    pub expires_at: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FileDelete {
    NotFound,
    InUse(Vec<String>),
    Deleted {
        tenant_id: String,
        uploader_did: String,
        removed_from: Vec<String>,
    },
}

/// Who may see or delete: one uploader, or (owner) the whole tenant.
#[derive(Clone, Copy, Debug)]
pub struct Scope<'a> {
    pub tenant_id: &'a str,
    pub uploader_did: Option<&'a str>,
}

pub const REMOVED_TEXT: &str = "attachment removed";

#[async_trait::async_trait]
pub trait FileStore: UploadStore {
    /// Ready blobs and verifying uploads, newest first, below `before`.
    async fn list_files(
        &self,
        scope: Scope<'_>,
        state: Option<&str>,
        before: Option<&str>,
        limit: i64,
    ) -> anyhow::Result<Vec<FileItem>>;
    async fn file_refs(&self, blob_id: &str, now: f64) -> anyhow::Result<Vec<FileRef>>;
    async fn delete_file(
        &self,
        blob_id: &str,
        scope: Scope<'_>,
        force: bool,
        now: f64,
    ) -> anyhow::Result<FileDelete>;
}

const LIVE_REFS: &str = "SELECT DISTINCT m.id, r.task_id, m.sender_did, m.recipient_did, m.expires_at \
    FROM mail.parts p JOIN mail.messages m ON m.id = p.message_id \
    JOIN mail.message_refs r ON r.message_id = m.id \
    WHERE p.blob_id = ?1 AND (m.expires_at IS NULL OR m.expires_at > ?2) ORDER BY m.id";

const LIST_FILES: &str = "SELECT * FROM (\
    SELECT id, uploader_did, filename, media_type, size_bytes, storage AS backend, created_at, \
      'ready' AS state FROM mail.blobs WHERE tenant_id = ?1 AND (?2 IS NULL OR uploader_did = ?2) \
      AND (?3 IS NULL OR id < ?3) AND state = 'ready' AND (?5 IS NULL OR ?5 = 'ready') \
    UNION ALL \
    SELECT id, uploader_did, filename, media_type, size_bytes, 's3' AS backend, created_at, \
      'verifying' AS state FROM mail.uploads WHERE tenant_id = ?1 AND (?2 IS NULL OR uploader_did = ?2) \
      AND (?3 IS NULL OR id < ?3) AND state = 'verifying' AND (?5 IS NULL OR ?5 = 'verifying') \
    ) f ORDER BY id DESC LIMIT ?4";

const REMOVE_PARTS: &str = "UPDATE mail.parts SET kind = 'text', text = ?2, url = NULL, \
    blob_id = NULL, raw = NULL, media_type = 'text/plain', filename = NULL, size_bytes = 0, \
    sha256 = NULL, metadata_json = '{}' WHERE blob_id = ?1";

macro_rules! file_store {
    ($name:ty, $db:ty, $row:ty, $sql:expr, $pg:expr) => {
        impl $name {
            async fn refs_in(
                tx: &mut sqlx::Transaction<'_, $db>,
                blob_id: &str,
                now: f64,
            ) -> anyhow::Result<Vec<FileRef>> {
                let sql = $sql;
                let rows: Vec<(String, String, String, String, Option<f64>)> =
                    sqlx::query_as(&sql(LIVE_REFS))
                        .bind(blob_id)
                        .bind(now)
                        .fetch_all(&mut **tx)
                        .await
                        .context("file references")?;
                Ok(rows
                    .into_iter()
                    .map(|(m, t, s, r, e)| FileRef {
                        message_id: m,
                        task_id: t,
                        sender_did: s,
                        recipient_did: r,
                        expires_at: e,
                    })
                    .collect())
            }

            /// A verifying upload is cancelled the same way a file is deleted.
            async fn cancel_verifying(
                tx: &mut sqlx::Transaction<'_, $db>,
                blob_id: &str,
                scope: Scope<'_>,
                now: f64,
            ) -> anyhow::Result<FileDelete> {
                let sql = $sql;
                let lock = if $pg { " FOR UPDATE" } else { "" };
                let row = sqlx::query(&sql(&format!(
                    "SELECT {UPLOAD_COLS} FROM mail.uploads WHERE id = ?1 AND tenant_id = ?2 \
                     AND (?3 IS NULL OR uploader_did = ?3) AND state = 'verifying'{lock}"
                )))
                .bind(blob_id)
                .bind(scope.tenant_id)
                .bind(scope.uploader_did)
                .fetch_optional(&mut **tx)
                .await
                .context("load verifying upload")?;
                let Some(u) = row.as_ref().map(Self::map_upload) else {
                    return Ok(FileDelete::NotFound);
                };
                sqlx::query(&sql(
                    "UPDATE mail.uploads SET state = 'aborted', updated_at = ?2, error = 'deleted' \
                     WHERE id = ?1 AND state = 'verifying'",
                ))
                .bind(blob_id)
                .bind(now)
                .execute(&mut **tx)
                .await
                .context("cancel verifying")?;
                sqlx::query(&sql("DELETE FROM mail.verify_jobs WHERE upload_id = ?1"))
                    .bind(blob_id)
                    .execute(&mut **tx)
                    .await
                    .context("drop verify job")?;
                Self::move_in(tx, &u.tenant_id, &u.uploader_did, u.size_bytes, RELEASE).await?;
                Self::delete_in(tx, "key", &u.object_key, "deleted", now).await?;
                Ok(FileDelete::Deleted {
                    tenant_id: u.tenant_id,
                    uploader_did: u.uploader_did,
                    removed_from: Vec::new(),
                })
            }
        }

        #[async_trait::async_trait]
        impl FileStore for $name {
            async fn list_files(
                &self,
                scope: Scope<'_>,
                state: Option<&str>,
                before: Option<&str>,
                limit: i64,
            ) -> anyhow::Result<Vec<FileItem>> {
                let sql = $sql;
                let rows: Vec<(String, String, Option<String>, String, i64, String, f64, String)> =
                    sqlx::query_as(&sql(LIST_FILES))
                        .bind(scope.tenant_id)
                        .bind(scope.uploader_did)
                        .bind(before)
                        .bind(limit)
                        .bind(state)
                        .fetch_all(&self.pool)
                        .await
                        .context("list files")?;
                let mut items: Vec<FileItem> = rows
                    .into_iter()
                    .map(|(id, up, f, m, s, b, c, st)| FileItem {
                        blob_id: id,
                        uploader_did: up,
                        filename: f,
                        media_type: m,
                        size: s,
                        state: st,
                        backend: b,
                        created_at: c,
                    })
                    .collect();
                items.sort_by(|a, b| b.blob_id.cmp(&a.blob_id));
                items.truncate(limit.max(0) as usize);
                Ok(items)
            }

            async fn file_refs(&self, blob_id: &str, now: f64) -> anyhow::Result<Vec<FileRef>> {
                let mut tx = self.pool.begin().await.context("begin refs")?;
                let refs = Self::refs_in(&mut tx, blob_id, now).await?;
                tx.commit().await.context("end refs")?;
                Ok(refs)
            }

            async fn delete_file(
                &self,
                blob_id: &str,
                scope: Scope<'_>,
                force: bool,
                now: f64,
            ) -> anyhow::Result<FileDelete> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin file delete")?;
                Self::usage_lock(&mut tx, scope.tenant_id, false).await?;
                let lock = if $pg { " FOR UPDATE" } else { "" };
                let row: Option<(String, String, String, i64, Option<String>)> =
                    sqlx::query_as(&sql(&format!(
                        "SELECT tenant_id, uploader_did, storage, size_bytes, object_key FROM mail.blobs \
                         WHERE id = ?1 AND tenant_id = ?2 AND (?3 IS NULL OR uploader_did = ?3) \
                         AND state = 'ready'{lock}"
                    )))
                    .bind(blob_id)
                    .bind(scope.tenant_id)
                    .bind(scope.uploader_did)
                    .fetch_optional(&mut *tx)
                    .await
                    .context("lock blob")?;
                let Some((tenant, uploader, storage, size, key)) = row else {
                    let out = Self::cancel_verifying(&mut tx, blob_id, scope, now).await?;
                    tx.commit().await.context("commit cancel")?;
                    return Ok(out);
                };
                let refs: Vec<String> = Self::refs_in(&mut tx, blob_id, now)
                    .await?
                    .into_iter()
                    .map(|r| r.message_id)
                    .collect();
                if !refs.is_empty() && !force {
                    return Ok(FileDelete::InUse(refs));
                }
                sqlx::query(&sql(REMOVE_PARTS))
                    .bind(blob_id)
                    .bind(REMOVED_TEXT)
                    .execute(&mut *tx)
                    .await
                    .context("mark parts removed")?;
                sqlx::query(&sql("DELETE FROM mail.blobs WHERE id = ?1"))
                    .bind(blob_id)
                    .execute(&mut *tx)
                    .await
                    .context("delete blob")?;
                let set = if storage == "s3" { REMOVE_S3 } else { REMOVE_DB };
                Self::move_in(&mut tx, &tenant, &uploader, size, set).await?;
                if let (Some(key), true) = (key, storage == "s3") {
                    Self::delete_in(&mut tx, "key", &key, "deleted", now).await?;
                }
                tx.commit().await.context("commit file delete")?;
                Ok(FileDelete::Deleted {
                    tenant_id: tenant,
                    uploader_did: uploader,
                    removed_from: refs,
                })
            }
        }
    };
}

#[cfg(feature = "backend-sqlite")]
file_store!(
    super::SqliteMailStore,
    sqlx::Sqlite,
    sqlx::sqlite::SqliteRow,
    |sql: &str| sql.to_string(),
    false
);

#[cfg(feature = "backend-postgres")]
file_store!(
    super::PostgresMailStore,
    sqlx::Postgres,
    sqlx::postgres::PgRow,
    |sql: &str| sql.replace('?', "$"),
    true
);
