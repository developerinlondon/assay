//! Large files and storage governance: multipart uploads straight to an S3
//! store, verification, 302 downloads, per-tenant and per-agent accounting
//! with caps, sweeps, and the owner and agent storage surfaces.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub mod audit;
pub mod content;
pub mod download;
pub mod error;
pub mod limits;
pub mod metrics;
pub mod notify;
pub mod probe;
pub mod storage;
pub mod store;
pub mod sweep;
pub mod uploads;
pub mod verify;

pub use metrics::Metrics;
pub use object_store::ObjectStore;
pub use store::{memory, object_store, retry, s3};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Db,
    S3,
}

/// `[messages.files]`, as the engine maps it (§13.1).
#[derive(Clone, Debug)]
pub struct FilesConfig {
    pub backend: Backend,
    pub deployment_prefix: String,
    pub inline_threshold_bytes: i64,
    pub max_file_bytes_ceiling: i64,
    pub max_quota_bytes_ceiling: i64,
    pub default_max_file_bytes: i64,
    pub default_quota_bytes: i64,
    /// 0 = no default agent cap.
    pub default_agent_cap_bytes: i64,
    pub part_size_bytes: i64,
    pub part_url_ttl_secs: u64,
    pub download_url_ttl_secs: u64,
    pub upload_session_ttl_secs: u64,
    pub lifecycle_abort_days: u64,
    pub max_open_uploads_per_tenant: i64,
    pub max_open_uploads_per_agent: i64,
    pub verify_concurrency: usize,
    pub verify_max_attempts: i64,
    pub failed_verify_budget_per_agent_day: i64,
    pub failed_verify_budget_per_tenant_day: i64,
    /// 0 = 3 x the viewer tenant's quota / 30, at least 20 GiB.
    pub download_bytes_per_tenant_day: i64,
    /// 0 = 2 x the tenant quota.
    pub upload_bytes_per_tenant_day: i64,
    pub renewals_per_blob_viewer_hour: i64,
    pub verify_per_tenant_concurrency: i64,
    pub probe_interval_secs: u64,
    pub reaper_listparts_interval_secs: u64,
    pub reaper_listparts_per_pass: i64,
    pub sweep_max_deletes_per_pass: usize,
    pub sweep_max_delete_fraction: f64,
    pub threshold_notifications_per_scope_day: i64,
    /// Origins blob URLs may carry; the first one is written.
    pub public_origins: Vec<String>,
}

pub const MIB: i64 = 1024 * 1024;
pub const GIB: i64 = 1024 * MIB;

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            backend: Backend::Db,
            deployment_prefix: String::new(),
            inline_threshold_bytes: 8 * MIB,
            max_file_bytes_ceiling: 2 * GIB,
            max_quota_bytes_ceiling: 100 * GIB,
            default_max_file_bytes: 100 * MIB,
            default_quota_bytes: 10 * GIB,
            default_agent_cap_bytes: 0,
            part_size_bytes: 8 * MIB,
            part_url_ttl_secs: 900,
            download_url_ttl_secs: 300,
            upload_session_ttl_secs: 86_400,
            lifecycle_abort_days: 2,
            max_open_uploads_per_tenant: 16,
            max_open_uploads_per_agent: 4,
            verify_concurrency: 2,
            verify_max_attempts: 8,
            failed_verify_budget_per_agent_day: 5,
            failed_verify_budget_per_tenant_day: 20,
            download_bytes_per_tenant_day: 0,
            upload_bytes_per_tenant_day: 0,
            renewals_per_blob_viewer_hour: 12,
            verify_per_tenant_concurrency: 1,
            probe_interval_secs: 86_400,
            reaper_listparts_interval_secs: 600,
            reaper_listparts_per_pass: 200,
            sweep_max_deletes_per_pass: 1000,
            sweep_max_delete_fraction: 0.05,
            threshold_notifications_per_scope_day: 4,
            public_origins: Vec::new(),
        }
    }
}

impl FilesConfig {
    /// Boot checks (§6.1, §6.5): a usable prefix, and the bucket's
    /// abort-incomplete rule outliving every session.
    pub fn validate(&self, other_prefixes: &[String]) -> anyhow::Result<()> {
        if self.backend == Backend::S3 {
            let p = &self.deployment_prefix;
            anyhow::ensure!(
                !p.is_empty()
                    && p.len() <= 64
                    && p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "messages.files.deployment_prefix must be set to [A-Za-z0-9_-]{{1,64}} for the s3 backend"
            );
            anyhow::ensure!(
                !other_prefixes.iter().any(|o| o == p),
                "messages.files.deployment_prefix {p} is shared with another deployment"
            );
        }
        let ttl_days = self.upload_session_ttl_secs.div_ceil(86_400);
        anyhow::ensure!(
            self.lifecycle_abort_days > ttl_days,
            "messages.files.lifecycle_abort_days ({}) must exceed the session TTL in days ({ttl_days})",
            self.lifecycle_abort_days
        );
        anyhow::ensure!(
            (5 * MIB..=64 * MIB).contains(&self.part_size_bytes),
            "messages.files.part_size_bytes must be 5-64 MiB"
        );
        Ok(())
    }

    /// Blob URLs are written with the public base, so with `public_origins`
    /// set the base must be its first entry (§7.2); otherwise the engine's
    /// own URLs would stop being recognised as blobs.
    pub fn check_base(&self, base: &str) -> anyhow::Result<()> {
        let Some(first) = self.public_origins.first() else {
            return Ok(());
        };
        let origin = |u: &str| url::Url::parse(u).map(|u| u.origin().ascii_serialization());
        anyhow::ensure!(
            origin(base)? == origin(first)?,
            "messages.files.public_origins must start with the public URL's origin ({base})"
        );
        Ok(())
    }

    pub fn object_prefix(&self) -> String {
        format!("{}/o/", self.deployment_prefix)
    }

    pub fn probe_prefix(&self) -> String {
        format!("{}/_probe/", self.deployment_prefix)
    }

    pub fn marker_key(&self) -> String {
        format!("{}/_meta/deployment", self.deployment_prefix)
    }

    /// `{prefix}/o/{rand256-base32}`: nothing about tenant, agent or name.
    pub fn new_object_key(&self) -> String {
        let bytes: [u8; 32] = rand::random();
        format!(
            "{}{}",
            self.object_prefix(),
            data_encoding::BASE32_NOPAD
                .encode(&bytes)
                .to_ascii_lowercase()
        )
    }
}

/// The files tier as the router and workers see it.
pub struct FilesCtx {
    pub cfg: FilesConfig,
    /// Present for the `s3` backend, already wrapped in the retry layer.
    pub store: Option<Arc<dyn ObjectStore>>,
    pub metrics: Arc<Metrics>,
    /// Cleared by a failed conformance probe: uploads then answer 503.
    conformant: AtomicBool,
    /// Set when the deployment marker disagrees: sweeps stop.
    breaker_open: AtomicBool,
    /// The boot marker check has completed.
    marker_checked: AtomicBool,
    /// The last marker check failed to run (the breaker is open, but a
    /// later successful check may close it).
    marker_error: AtomicBool,
    /// Lease owner for verify jobs.
    pub worker_id: String,
}

impl FilesCtx {
    pub fn new(cfg: FilesConfig, store: Option<Arc<dyn ObjectStore>>) -> Self {
        let metrics = Arc::new(Metrics::default());
        let store = store.map(|inner| {
            Arc::new(retry::RetryingStore::new(
                inner,
                retry::RetryPolicy::default(),
                metrics.clone(),
            )) as Arc<dyn ObjectStore>
        });
        Self::from_parts(cfg, store, metrics)
    }

    /// No retry wrapper: tests drive failures directly.
    pub fn new_unwrapped(cfg: FilesConfig, store: Option<Arc<dyn ObjectStore>>) -> Self {
        Self::from_parts(cfg, store, Arc::new(Metrics::default()))
    }

    fn from_parts(
        cfg: FilesConfig,
        store: Option<Arc<dyn ObjectStore>>,
        metrics: Arc<Metrics>,
    ) -> Self {
        let s3 = cfg.backend == Backend::S3 && store.is_some();
        Self {
            cfg,
            store: store.filter(|_| s3),
            metrics,
            conformant: AtomicBool::new(false),
            breaker_open: AtomicBool::new(false),
            marker_checked: AtomicBool::new(false),
            marker_error: AtomicBool::new(false),
            worker_id: crate::ids::new_ulid(),
        }
    }

    pub fn s3(&self) -> Option<&Arc<dyn ObjectStore>> {
        self.store.as_ref()
    }

    pub fn conformant(&self) -> bool {
        self.conformant.load(Ordering::SeqCst)
    }

    pub fn set_conformant(&self, ok: bool) {
        self.conformant.store(ok, Ordering::SeqCst);
        self.metrics
            .store_conformant
            .store(ok as i64, Ordering::Relaxed);
    }

    pub fn breaker_open(&self) -> bool {
        self.breaker_open.load(Ordering::SeqCst)
    }

    pub fn marker_checked(&self) -> bool {
        self.marker_checked.load(Ordering::SeqCst)
    }

    pub fn set_marker_checked(&self) {
        self.marker_checked.store(true, Ordering::SeqCst);
    }

    pub fn marker_error(&self) -> bool {
        self.marker_error.load(Ordering::SeqCst)
    }

    pub fn set_marker_error(&self, failed: bool) {
        self.marker_error.store(failed, Ordering::SeqCst);
    }

    pub fn set_breaker(&self, open: bool) {
        self.breaker_open.store(open, Ordering::SeqCst);
        self.metrics
            .sweep_breaker_open
            .store(open as i64, Ordering::Relaxed);
    }
}

impl Default for FilesCtx {
    fn default() -> Self {
        Self::new(FilesConfig::default(), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_checks_refuse_bad_prefixes_and_short_lifecycles() {
        let mut c = FilesConfig {
            backend: Backend::S3,
            ..FilesConfig::default()
        };
        assert!(c.validate(&[]).is_err());
        c.deployment_prefix = "agid-prod-4q7x".into();
        assert!(c.validate(&[]).is_ok());
        assert!(c.validate(&["agid-prod-4q7x".into()]).is_err());
        c.lifecycle_abort_days = 1;
        assert!(c.validate(&[]).is_err());
    }

    #[test]
    fn public_origins_must_start_with_the_written_base() {
        let mut c = FilesConfig::default();
        assert!(c.check_base("https://neutronid.ai").is_ok());
        c.public_origins = vec![
            "https://neutronid.ai".into(),
            "https://auth.neutronid.ai".into(),
        ];
        assert!(c.check_base("https://neutronid.ai").is_ok());
        assert!(c.check_base("https://auth.neutronid.ai").is_err());
        c.public_origins = vec!["https://other.example".into()];
        assert!(c.check_base("https://neutronid.ai").is_err());
    }

    #[test]
    fn object_keys_are_opaque_and_prefixed() {
        let c = FilesConfig {
            deployment_prefix: "p1".into(),
            ..FilesConfig::default()
        };
        let k = c.new_object_key();
        assert!(k.starts_with("p1/o/"));
        assert_eq!(k.len(), "p1/o/".len() + 52);
        assert_ne!(k, c.new_object_key());
    }
}
