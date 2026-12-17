//! An in-memory [`ObjectStore`] for tests and local runs. Presigned URLs
//! are `memory://` links that [`MemoryStore::put_url`] accepts like a client
//! PUT, with the signed length enforced unless a test turns that off.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use bytes::Bytes;

use super::object_store::*;
use crate::ids::{new_ulid, now_secs};

type Parts = BTreeMap<u32, Vec<u8>>;

#[derive(Default)]
struct Inner {
    objects: HashMap<String, (Vec<u8>, f64)>,
    uploads: HashMap<String, (String, Parts, f64)>,
}

#[derive(Default)]
pub struct MemoryStore {
    inner: Mutex<Inner>,
    /// When set, a PUT whose length differs from the signed one succeeds:
    /// a nonconformant store.
    pub ignore_signed_length: AtomicBool,
    pub versioning_enabled: AtomicBool,
    pub versioning_denied: AtomicBool,
    /// Streams fail after their first chunk this many more times.
    pub fail_reads: AtomicU32,
    /// Every call fails transiently this many more times.
    pub fail_calls: AtomicU32,
    /// Serve every ranged read from byte 0, like a store ignoring `Range`.
    pub ignore_range: AtomicBool,
    /// Serve objects one byte short.
    pub short_reads: AtomicBool,
    /// `create_multipart` calls made.
    pub creates: AtomicU32,
    /// `complete` calls made, for idempotency tests.
    pub completes: AtomicU32,
    /// Pause points for interleaving tests, taken in order by the first
    /// matching call.
    #[doc(hidden)]
    pub gates: Mutex<Vec<Gate>>,
}

/// A call to `op` (`get_stream` after its lookup, `put_small:before` or
/// `put_small` after its write) signals
/// `reached`, then waits for `release`.
#[doc(hidden)]
pub struct Gate {
    pub op: &'static str,
    pub reached: std::sync::Arc<tokio::sync::Notify>,
    pub release: std::sync::Arc<tokio::sync::Notify>,
}

fn arg<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    url.split(['?', '&'])
        .find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='))
}

impl MemoryStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn gate(&self, op: &str) {
        let gate = {
            let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
            gates
                .iter()
                .position(|g| g.op == op)
                .map(|i| gates.remove(i))
        };
        if let Some(g) = gate {
            g.reached.notify_one();
            g.release.notified().await;
        }
    }

    fn maybe_fail(&self) -> StoreResult<()> {
        let left = self.fail_calls.load(Ordering::SeqCst);
        if left > 0 {
            self.fail_calls.store(left - 1, Ordering::SeqCst);
            return Err(StoreError::classify(503, "SlowDown"));
        }
        Ok(())
    }

    /// A client PUT to a presigned part URL. `Err(403)` on a length the
    /// signature does not cover, unless the store ignores it.
    pub fn put_url(&self, url: &str, body: &[u8]) -> Result<(), u16> {
        let key = url
            .strip_prefix("memory://")
            .and_then(|u| u.split('?').next())
            .ok_or(400u16)?;
        let n: u32 = arg(url, "part")
            .and_then(|v| v.parse().ok())
            .ok_or(400u16)?;
        let len: usize = arg(url, "len").and_then(|v| v.parse().ok()).ok_or(400u16)?;
        let upload = arg(url, "upload").ok_or(400u16)?;
        let exp: f64 = arg(url, "exp").and_then(|v| v.parse().ok()).ok_or(400u16)?;
        if exp < now_secs() {
            return Err(403);
        }
        if body.len() != len && !self.ignore_signed_length.load(Ordering::SeqCst) {
            return Err(403);
        }
        let mut inner = self.lock();
        let (k, parts, _) = inner.uploads.get_mut(upload).ok_or(404u16)?;
        if k != key {
            return Err(403);
        }
        parts.insert(n, body.to_vec());
        Ok(())
    }

    pub fn object(&self, key: &str) -> Option<Vec<u8>> {
        self.lock().objects.get(key).map(|(b, _)| b.clone())
    }

    /// Put an object with a given age, as a stray the sweeps should find.
    pub fn insert_object(&self, key: &str, body: &[u8], age_secs: f64) {
        self.lock()
            .objects
            .insert(key.to_string(), (body.to_vec(), now_secs() - age_secs));
    }

    pub fn object_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.lock().objects.keys().cloned().collect();
        keys.sort();
        keys
    }

    pub fn open_uploads(&self) -> usize {
        self.lock().uploads.len()
    }

    /// Start a multipart upload as if long ago, to exercise the sweeps.
    pub fn insert_upload(&self, key: &str, age_secs: f64) -> String {
        let id = new_ulid();
        self.lock().uploads.insert(
            id.clone(),
            (key.to_string(), BTreeMap::new(), now_secs() - age_secs),
        );
        id
    }
}

#[async_trait::async_trait]
impl ObjectStore for MemoryStore {
    async fn create_multipart(&self, key: &str) -> StoreResult<String> {
        self.maybe_fail()?;
        self.creates.fetch_add(1, Ordering::SeqCst);
        Ok(self.insert_upload(key, 0.0))
    }

    fn presign_part(
        &self,
        key: &str,
        upload_id: &str,
        number: u32,
        size: u64,
        ttl_secs: u64,
    ) -> StoreResult<Signed> {
        let expires_at = now_secs() + ttl_secs as f64;
        Ok(Signed {
            url: format!(
                "memory://{key}?part={number}&upload={upload_id}&len={size}&exp={expires_at}"
            ),
            expires_at,
        })
    }

    async fn list_parts(&self, _key: &str, upload_id: &str) -> StoreResult<Vec<StoredPart>> {
        self.maybe_fail()?;
        let inner = self.lock();
        let (_, parts, _) = inner
            .uploads
            .get(upload_id)
            .ok_or_else(|| StoreError::classify(404, "NoSuchUpload"))?;
        Ok(parts
            .iter()
            .map(|(n, b)| StoredPart {
                number: *n,
                size: b.len() as u64,
                etag: format!("\"{n}\""),
            })
            .collect())
    }

    async fn complete(&self, key: &str, upload_id: &str, parts: &[StoredPart]) -> StoreResult<()> {
        self.maybe_fail()?;
        self.completes.fetch_add(1, Ordering::SeqCst);
        let mut inner = self.lock();
        let (_, stored, _) = inner
            .uploads
            .remove(upload_id)
            .ok_or_else(|| StoreError::classify(404, "NoSuchUpload"))?;
        let mut body = Vec::new();
        for p in parts {
            body.extend_from_slice(stored.get(&p.number).map(Vec::as_slice).unwrap_or(&[]));
        }
        inner.objects.insert(key.to_string(), (body, now_secs()));
        Ok(())
    }

    async fn abort(&self, _key: &str, upload_id: &str) -> StoreResult<()> {
        self.maybe_fail()?;
        self.lock().uploads.remove(upload_id);
        Ok(())
    }

    async fn head(&self, key: &str) -> StoreResult<ObjectHead> {
        self.maybe_fail()?;
        let inner = self.lock();
        let (b, _) = inner
            .objects
            .get(key)
            .ok_or_else(|| StoreError::classify(404, "NoSuchKey"))?;
        Ok(ObjectHead {
            size: b.len() as u64,
        })
    }

    async fn get_stream(&self, key: &str, from: u64) -> StoreResult<ByteStream> {
        self.maybe_fail()?;
        let found = self.object(key);
        self.gate("get_stream").await;
        let body = found.ok_or_else(|| StoreError::classify(404, "NoSuchKey"))?;
        let from = if self.ignore_range.load(Ordering::SeqCst) {
            0
        } else {
            from
        };
        let mut rest = body.get(from as usize..).unwrap_or(&[]).to_vec();
        if self.short_reads.load(Ordering::SeqCst) {
            rest.pop();
        }
        let fail = {
            let left = self.fail_reads.load(Ordering::SeqCst);
            if left > 0 {
                self.fail_reads.store(left - 1, Ordering::SeqCst);
            }
            left > 0
        };
        let mut chunks: Vec<StoreResult<Bytes>> = rest
            .chunks(4096)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        if fail && !chunks.is_empty() {
            chunks.truncate(1);
            chunks.push(Err(StoreError::transient("read")));
        }
        Ok(Box::pin(futures_util::stream::iter(chunks)))
    }

    fn presign_get(
        &self,
        key: &str,
        ttl_secs: u64,
        overrides: Option<&GetOverrides>,
    ) -> StoreResult<Signed> {
        let expires_at = now_secs() + ttl_secs as f64;
        let mut url = format!("memory://{key}?get=1&exp={expires_at}");
        if let Some(o) = overrides {
            url.push_str(&format!(
                "&response-content-type={}&response-content-disposition={}",
                assay_sigv4::uri_encode(o.content_type.as_bytes(), false),
                assay_sigv4::uri_encode(o.content_disposition.as_bytes(), false)
            ));
        }
        Ok(Signed { url, expires_at })
    }

    async fn put_small(&self, key: &str, body: Vec<u8>) -> StoreResult<()> {
        self.maybe_fail()?;
        self.gate("put_small:before").await;
        self.lock()
            .objects
            .insert(key.to_string(), (body, now_secs()));
        self.gate("put_small").await;
        Ok(())
    }

    async fn delete(&self, key: &str) -> StoreResult<()> {
        self.maybe_fail()?;
        self.lock().objects.remove(key);
        Ok(())
    }

    async fn list_objects(&self, prefix: &str) -> StoreResult<Vec<ListedObject>> {
        self.maybe_fail()?;
        let mut out: Vec<ListedObject> = self
            .lock()
            .objects
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, (b, t))| ListedObject {
                key: k.clone(),
                size: b.len() as u64,
                last_modified: *t,
            })
            .collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    async fn list_multipart(&self, prefix: &str) -> StoreResult<Vec<ListedUpload>> {
        self.maybe_fail()?;
        Ok(self
            .lock()
            .uploads
            .iter()
            .filter(|(_, (k, _, _))| k.starts_with(prefix))
            .map(|(id, (k, _, t))| ListedUpload {
                key: k.clone(),
                upload_id: id.clone(),
                initiated: *t,
            })
            .collect())
    }

    async fn get_versioning(&self) -> StoreResult<Versioning> {
        self.maybe_fail()?;
        if self.versioning_denied.load(Ordering::SeqCst) {
            return Ok(Versioning::Unknown);
        }
        Ok(if self.versioning_enabled.load(Ordering::SeqCst) {
            Versioning::Enabled
        } else {
            Versioning::Off
        })
    }

    async fn probe_put(&self, url: &str, body: Vec<u8>) -> StoreResult<u16> {
        Ok(match self.put_url(url, &body) {
            Ok(()) => 200,
            Err(code) => code,
        })
    }

    async fn probe_get(&self, url: &str) -> StoreResult<(u16, Option<String>, Option<String>)> {
        let key = url
            .strip_prefix("memory://")
            .and_then(|u| u.split('?').next())
            .unwrap_or_default();
        if self.object(key).is_none() {
            return Ok((404, None, None));
        }
        let decode = |name: &str| {
            arg(url, name).map(|v| {
                let bytes = percent_decode(v);
                String::from_utf8_lossy(&bytes).into_owned()
            })
        };
        Ok((
            200,
            decode("response-content-type").or(Some("application/octet-stream".into())),
            decode("response-content-disposition").or(Some("attachment".into())),
        ))
    }
}

fn percent_decode(v: &str) -> Vec<u8> {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(n) = u8::from_str_radix(&v[i + 1..i + 3], 16)
        {
            out.push(n);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}
