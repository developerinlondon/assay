//! File blobs in the database, behind [`BlobStore`] so an object-store
//! backend can replace it later.

use anyhow::Context;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Blob {
    pub id: String,
    pub tenant_id: String,
    pub uploader_did: String,
    pub sha256: String,
    pub size_bytes: i64,
    pub media_type: String,
    pub filename: Option<String>,
    pub created_at: f64,
    #[serde(skip)]
    pub content: Option<Vec<u8>>,
}

pub struct BlobInsert<'a> {
    pub blob: &'a Blob,
    pub content: &'a [u8],
    pub expires_at: f64,
    pub tenant_quota: i64,
}

pub enum BlobOutcome {
    Created,
    /// The uploader already stored these bytes; carries that blob.
    Existing(Blob),
    OverQuota,
}

#[async_trait::async_trait]
pub trait BlobStore: Send + Sync + 'static {
    async fn insert_blob(&self, insert: &BlobInsert<'_>) -> anyhow::Result<BlobOutcome>;
    /// Metadata, plus content when `with_content`.
    async fn get_blob(&self, id: &str, with_content: bool) -> anyhow::Result<Option<Blob>>;
    /// Whether `did` sent or received a live message that references the blob.
    async fn blob_referenced_for(&self, id: &str, did: &str, now: f64) -> anyhow::Result<bool>;
}

const META: &str =
    "id, tenant_id, uploader_did, sha256, size_bytes, media_type, filename, created_at";

const TENANT_BYTES: &str =
    "SELECT CAST(COALESCE(SUM(size_bytes), 0) AS BIGINT) FROM mail.blobs WHERE tenant_id = ?1";

const REFERENCED_FOR: &str = "SELECT COUNT(*) FROM mail.parts p \
    JOIN mail.messages m ON m.id = p.message_id \
    WHERE p.blob_id = ?1 AND (m.sender_did = ?2 OR m.recipient_did = ?2) \
    AND (m.expires_at IS NULL OR m.expires_at > ?3)";

macro_rules! blob_store {
    ($name:ty, $row:ty, $sql:expr, $lock:expr) => {
        impl $name {
            async fn existing_blob(
                tx: &mut sqlx::Transaction<'_, <$row as sqlx::Row>::Database>,
                b: &Blob,
            ) -> anyhow::Result<Option<Blob>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!(
                    "SELECT {META} FROM mail.blobs \
                     WHERE uploader_did = ?1 AND sha256 = ?2 AND storage = 'db'"
                )))
                .bind(&b.uploader_did)
                .bind(&b.sha256)
                .fetch_optional(&mut **tx)
                .await
                .context("select blob by hash")?;
                Ok(row.as_ref().map(|r| Self::map_blob(r, false)))
            }

            fn map_blob(row: &$row, with_content: bool) -> Blob {
                use sqlx::Row;
                Blob {
                    id: row.get("id"),
                    tenant_id: row.get("tenant_id"),
                    uploader_did: row.get("uploader_did"),
                    sha256: row.get("sha256"),
                    size_bytes: row.get("size_bytes"),
                    media_type: row.get("media_type"),
                    filename: row.get("filename"),
                    created_at: row.get("created_at"),
                    content: with_content.then(|| row.get("content")),
                }
            }
        }

        #[async_trait::async_trait]
        impl BlobStore for $name {
            async fn insert_blob(&self, ins: &BlobInsert<'_>) -> anyhow::Result<BlobOutcome> {
                let sql = $sql;
                let b = ins.blob;
                let mut tx = self.pool.begin().await.context("begin blob insert")?;
                let lock: Option<&str> = $lock;
                if let Some(lock) = lock {
                    sqlx::query(&sql(lock))
                        .bind(format!("blob-quota:{}", b.tenant_id))
                        .execute(&mut *tx)
                        .await
                        .context("lock tenant blob quota")?;
                }
                if let Some(prior) = Self::existing_blob(&mut tx, b).await? {
                    return Ok(BlobOutcome::Existing(prior));
                }
                let (used,): (i64,) = sqlx::query_as(&sql(TENANT_BYTES))
                    .bind(&b.tenant_id)
                    .fetch_one(&mut *tx)
                    .await
                    .context("tenant blob bytes")?;
                if used + b.size_bytes > ins.tenant_quota {
                    return Ok(BlobOutcome::OverQuota);
                }
                let inserted = sqlx::query(&sql(&format!(
                    "INSERT INTO mail.blobs ({META}, content, expires_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
                     ON CONFLICT (uploader_did, sha256) WHERE storage = 'db' DO NOTHING"
                )))
                .bind(&b.id)
                .bind(&b.tenant_id)
                .bind(&b.uploader_did)
                .bind(&b.sha256)
                .bind(b.size_bytes)
                .bind(&b.media_type)
                .bind(&b.filename)
                .bind(b.created_at)
                .bind(ins.content)
                .bind(ins.expires_at)
                .execute(&mut *tx)
                .await
                .context("insert mail.blobs")?
                .rows_affected();
                if inserted == 0 {
                    // A concurrent identical upload won; hand back its row,
                    // never the id that was not stored.
                    let prior = Self::existing_blob(&mut tx, b)
                        .await?
                        .context("blob insert conflicted without a stored twin")?;
                    return Ok(BlobOutcome::Existing(prior));
                }
                tx.commit().await.context("commit blob insert")?;
                Ok(BlobOutcome::Created)
            }

            async fn get_blob(&self, id: &str, with_content: bool) -> anyhow::Result<Option<Blob>> {
                let sql = $sql;
                let cols = if with_content {
                    format!("{META}, content")
                } else {
                    META.to_string()
                };
                let row = sqlx::query(&sql(&format!(
                    "SELECT {cols} FROM mail.blobs WHERE id = ?1"
                )))
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .context("select mail.blobs")?;
                Ok(row.as_ref().map(|r| Self::map_blob(r, with_content)))
            }

            async fn blob_referenced_for(
                &self,
                id: &str,
                did: &str,
                now: f64,
            ) -> anyhow::Result<bool> {
                let sql = $sql;
                let (n,): (i64,) = sqlx::query_as(&sql(REFERENCED_FOR))
                    .bind(id)
                    .bind(did)
                    .bind(now)
                    .fetch_one(&self.pool)
                    .await
                    .context("blob references")?;
                Ok(n > 0)
            }
        }
    };
}

#[cfg(feature = "backend-sqlite")]
blob_store!(
    super::SqliteMailStore,
    sqlx::sqlite::SqliteRow,
    |sql: &str| sql.to_string(),
    None
);

#[cfg(feature = "backend-postgres")]
blob_store!(
    super::PostgresMailStore,
    sqlx::postgres::PgRow,
    |sql: &str| sql.replace('?', "$"),
    Some("SELECT pg_advisory_xact_lock(hashtext(?1))")
);
