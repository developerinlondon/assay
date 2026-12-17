//! The retry layer every server-side store call goes through (§6.6):
//! equal-jitter exponential backoff on transient errors, nothing else.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::Rng;

use super::object_store::*;
use crate::files::metrics::Metrics;

#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    pub base: Duration,
    pub cap: Duration,
    pub max_attempts: u32,
    pub total: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            base: Duration::from_millis(200),
            cap: Duration::from_secs(10),
            max_attempts: 6,
            total: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    /// Equal jitter: half the exponential step, plus a random half.
    pub fn delay(&self, attempt: u32) -> Duration {
        let exp = self
            .base
            .saturating_mul(1u32 << attempt.min(16))
            .min(self.cap);
        let half = exp / 2;
        let jitter = rand::rng().random_range(0..=half.as_millis() as u64);
        half + Duration::from_millis(jitter)
    }
}

pub struct RetryingStore {
    inner: Arc<dyn ObjectStore>,
    policy: RetryPolicy,
    metrics: Arc<Metrics>,
}

impl RetryingStore {
    pub fn new(inner: Arc<dyn ObjectStore>, policy: RetryPolicy, metrics: Arc<Metrics>) -> Self {
        Self {
            inner,
            policy,
            metrics,
        }
    }

    async fn run<T, F, Fut>(&self, op: &str, mut f: F) -> StoreResult<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = StoreResult<T>>,
    {
        let started = Instant::now();
        let mut attempt = 0;
        loop {
            match f().await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    self.metrics.s3_error(&e.code);
                    attempt += 1;
                    let delay = self.policy.delay(attempt - 1);
                    if !e.is_transient()
                        || attempt >= self.policy.max_attempts
                        || started.elapsed() + delay > self.policy.total
                    {
                        if e.is_transient() {
                            tracing::warn!(op, code = %e.code, attempt, "files: store call gave up");
                        }
                        return Err(e);
                    }
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl ObjectStore for RetryingStore {
    async fn create_multipart(&self, key: &str) -> StoreResult<String> {
        self.run("create_multipart", || self.inner.create_multipart(key))
            .await
    }

    fn presign_part(
        &self,
        key: &str,
        upload_id: &str,
        number: u32,
        size: u64,
        ttl_secs: u64,
    ) -> StoreResult<Signed> {
        self.inner
            .presign_part(key, upload_id, number, size, ttl_secs)
    }

    async fn list_parts(&self, key: &str, upload_id: &str) -> StoreResult<Vec<StoredPart>> {
        self.run("list_parts", || self.inner.list_parts(key, upload_id))
            .await
    }

    /// `NoSuchUpload` means a previous attempt may already have completed
    /// the object; `HeadObject` settles it.
    async fn complete(&self, key: &str, upload_id: &str, parts: &[StoredPart]) -> StoreResult<()> {
        match self
            .run("complete", || self.inner.complete(key, upload_id, parts))
            .await
        {
            Err(e) if e.kind == StoreErrorKind::NoSuchUpload => {
                self.head(key).await.map(|_| ()).map_err(|_| e)
            }
            other => other,
        }
    }

    async fn abort(&self, key: &str, upload_id: &str) -> StoreResult<()> {
        match self.run("abort", || self.inner.abort(key, upload_id)).await {
            Err(e) if e.kind == StoreErrorKind::NoSuchUpload => Ok(()),
            other => other,
        }
    }

    async fn head(&self, key: &str) -> StoreResult<ObjectHead> {
        self.run("head", || self.inner.head(key)).await
    }

    async fn get_stream(&self, key: &str, from: u64) -> StoreResult<ByteStream> {
        self.run("get", || self.inner.get_stream(key, from)).await
    }

    fn presign_get(
        &self,
        key: &str,
        ttl_secs: u64,
        overrides: Option<&GetOverrides>,
    ) -> StoreResult<Signed> {
        self.inner.presign_get(key, ttl_secs, overrides)
    }

    async fn put_small(&self, key: &str, body: Vec<u8>) -> StoreResult<()> {
        self.run("put", || self.inner.put_small(key, body.clone()))
            .await
    }

    async fn delete(&self, key: &str) -> StoreResult<()> {
        match self.run("delete", || self.inner.delete(key)).await {
            Err(e) if e.kind == StoreErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    async fn list_objects(&self, prefix: &str) -> StoreResult<Vec<ListedObject>> {
        self.run("list_objects", || self.inner.list_objects(prefix))
            .await
    }

    async fn list_multipart(&self, prefix: &str) -> StoreResult<Vec<ListedUpload>> {
        self.run("list_multipart", || self.inner.list_multipart(prefix))
            .await
    }

    async fn get_versioning(&self) -> StoreResult<Versioning> {
        self.run("versioning", || self.inner.get_versioning()).await
    }

    async fn probe_put(&self, url: &str, body: Vec<u8>) -> StoreResult<u16> {
        self.run("probe_put", || self.inner.probe_put(url, body.clone()))
            .await
    }

    async fn probe_get(&self, url: &str) -> StoreResult<(u16, Option<String>, Option<String>)> {
        self.run("probe_get", || self.inner.probe_get(url)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_follows_the_retry_table() {
        let t = |s, c| StoreError::classify(s, c).kind;
        assert_eq!(t(503, "SlowDown"), StoreErrorKind::Transient);
        assert_eq!(t(500, "InternalError"), StoreErrorKind::Transient);
        assert_eq!(t(403, "InvalidAccessKeyId"), StoreErrorKind::Transient);
        assert_eq!(t(403, "SignatureDoesNotMatch"), StoreErrorKind::Definitive);
        assert_eq!(t(403, "AccessDenied"), StoreErrorKind::Definitive);
        assert_eq!(t(400, "BadRequest"), StoreErrorKind::Definitive);
        assert_eq!(t(404, "NoSuchKey"), StoreErrorKind::NotFound);
        assert_eq!(t(404, "NoSuchUpload"), StoreErrorKind::NoSuchUpload);
    }

    #[test]
    fn delays_stay_within_equal_jitter_bounds() {
        let p = RetryPolicy::default();
        for attempt in 0..8 {
            let exp = p.base.saturating_mul(1 << attempt).min(p.cap);
            let d = p.delay(attempt);
            assert!(d >= exp / 2 && d <= exp, "{attempt}: {d:?}");
        }
    }
}
