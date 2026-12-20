//! `[messages.files]` and `[messages.files.s3]`: the large-file tier and
//! storage limits. Retained for config compatibility — Messages itself
//! now lives in the product crate (neutronid-product), which owns its
//! own files config; the engine parses and ignores this section.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilesSection {
    /// `db` (the default) or `s3`.
    pub backend: String,
    /// Required for `s3`; random and unique per deployment.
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
    /// Must exceed the session TTL in days; checked at boot.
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
    /// Origins blob URLs may carry; defaults to the origin of the public URL.
    pub public_origins: Vec<String>,
    /// Prefixes of other deployments sharing the bucket; ours must differ.
    pub other_deployment_prefixes: Vec<String>,
    pub s3: S3Section,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct S3Section {
    pub endpoint: String,
    /// Host signed into client URLs; empty = `endpoint`.
    pub public_endpoint: String,
    pub region: String,
    pub bucket: String,
    /// Only path-style addressing is supported.
    pub path_style: bool,
    pub access_key_env: String,
    pub secret_key_env: String,
}

impl Default for S3Section {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            public_endpoint: String::new(),
            region: String::new(),
            bucket: String::new(),
            path_style: true,
            access_key_env: "AGENTID_FILES_S3_ACCESS_KEY_ID".into(),
            secret_key_env: "AGENTID_FILES_S3_SECRET_ACCESS_KEY".into(),
        }
    }
}

impl Default for FilesSection {
    fn default() -> Self {
        let d = files_defaults();
        Self {
            backend: "db".into(),
            deployment_prefix: String::new(),
            inline_threshold_bytes: d.0,
            max_file_bytes_ceiling: 2 << 30,
            max_quota_bytes_ceiling: 100 << 30,
            default_max_file_bytes: 100 << 20,
            default_quota_bytes: 10 << 30,
            default_agent_cap_bytes: 0,
            part_size_bytes: d.1,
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
            other_deployment_prefixes: Vec::new(),
            s3: S3Section::default(),
        }
    }
}

/// Inline threshold and part size: 8 MiB each.
const fn files_defaults() -> (i64, i64) {
    (8 << 20, 8 << 20)
}
