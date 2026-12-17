//! The object store the large-file tier talks to. One S3 implementation
//! ([`super::s3::S3Store`]) wrapped in the retry layer, and an in-memory
//! one for tests ([`super::memory::MemoryStore`]).

use std::pin::Pin;

use bytes::Bytes;
use futures_util::Stream;

/// How a store call failed, as far as retrying is concerned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreErrorKind {
    /// 5xx, `SlowDown`, `InternalError`, timeouts, connection errors and
    /// 403 `InvalidAccessKeyId`: worth retrying.
    Transient,
    /// 404 / `NoSuchKey`.
    NotFound,
    /// `NoSuchUpload` on a multipart call.
    NoSuchUpload,
    /// Anything else the store answered definitively (403 `AccessDenied`,
    /// `SignatureDoesNotMatch`, 400).
    Definitive,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreError {
    pub kind: StoreErrorKind,
    /// The S3 error code, or `http_<status>` / `io`.
    pub code: String,
    pub status: u16,
}

impl StoreError {
    pub fn new(kind: StoreErrorKind, code: impl Into<String>, status: u16) -> Self {
        Self {
            kind,
            code: code.into(),
            status,
        }
    }

    pub fn transient(code: impl Into<String>) -> Self {
        Self::new(StoreErrorKind::Transient, code, 0)
    }

    pub fn is_transient(&self) -> bool {
        self.kind == StoreErrorKind::Transient
    }

    /// Classify an S3 answer (§6.6).
    pub fn classify(status: u16, code: &str) -> Self {
        let kind = match (status, code) {
            (_, "SlowDown" | "InternalError" | "ServiceUnavailable" | "RequestTimeout") => {
                StoreErrorKind::Transient
            }
            (403, "InvalidAccessKeyId") => StoreErrorKind::Transient,
            (_, "NoSuchUpload") => StoreErrorKind::NoSuchUpload,
            (_, "NoSuchKey") | (404, _) => StoreErrorKind::NotFound,
            (500..=599, _) => StoreErrorKind::Transient,
            _ => StoreErrorKind::Definitive,
        };
        Self::new(kind, code, status)
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "object store: {} ({})", self.code, self.status)
    }
}

impl std::error::Error for StoreError {}

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredPart {
    pub number: u32,
    pub size: u64,
    pub etag: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ObjectHead {
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ListedObject {
    pub key: String,
    pub size: u64,
    /// Unix seconds.
    pub last_modified: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ListedUpload {
    pub key: String,
    pub upload_id: String,
    /// Unix seconds.
    pub initiated: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Versioning {
    Off,
    Enabled,
    Suspended,
    /// The key may not read the setting; the infra read-back covers it.
    Unknown,
}

/// A presigned URL for a client, with its expiry.
#[derive(Clone)]
pub struct Signed {
    pub url: String,
    pub expires_at: f64,
}

impl std::fmt::Debug for Signed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signed")
            .field("url", &assay_sigv4::redact_url(&self.url))
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

pub type ByteStream = Pin<Box<dyn Stream<Item = StoreResult<Bytes>> + Send>>;

/// Response overrides on a presigned GET: both or neither (§7.3).
#[derive(Clone, Debug)]
pub struct GetOverrides {
    pub content_type: String,
    pub content_disposition: String,
}

#[async_trait::async_trait]
pub trait ObjectStore: Send + Sync + 'static {
    /// Starts a multipart upload; the object is created as
    /// `application/octet-stream` with `Content-Disposition: attachment`.
    async fn create_multipart(&self, key: &str) -> StoreResult<String>;
    /// A part URL whose signature covers `content-length: size`.
    fn presign_part(
        &self,
        key: &str,
        upload_id: &str,
        number: u32,
        size: u64,
        ttl_secs: u64,
    ) -> StoreResult<Signed>;
    async fn list_parts(&self, key: &str, upload_id: &str) -> StoreResult<Vec<StoredPart>>;
    async fn complete(&self, key: &str, upload_id: &str, parts: &[StoredPart]) -> StoreResult<()>;
    async fn abort(&self, key: &str, upload_id: &str) -> StoreResult<()>;
    async fn head(&self, key: &str) -> StoreResult<ObjectHead>;
    /// The object from byte `from` to the end.
    async fn get_stream(&self, key: &str, from: u64) -> StoreResult<ByteStream>;
    fn presign_get(
        &self,
        key: &str,
        ttl_secs: u64,
        overrides: Option<&GetOverrides>,
    ) -> StoreResult<Signed>;
    async fn put_small(&self, key: &str, body: Vec<u8>) -> StoreResult<()>;
    async fn delete(&self, key: &str) -> StoreResult<()>;
    async fn list_objects(&self, prefix: &str) -> StoreResult<Vec<ListedObject>>;
    async fn list_multipart(&self, prefix: &str) -> StoreResult<Vec<ListedUpload>>;
    async fn get_versioning(&self) -> StoreResult<Versioning>;
    /// A client PUT to a presigned URL, as the probe makes it: the status.
    async fn probe_put(&self, url: &str, body: Vec<u8>) -> StoreResult<u16>;
    /// A client GET of a presigned URL: status, content type, disposition.
    async fn probe_get(&self, url: &str) -> StoreResult<(u16, Option<String>, Option<String>)>;
}
