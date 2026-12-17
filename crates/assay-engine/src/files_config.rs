//! `[messages.files]` and `[messages.files.s3]`: the large-file tier and
//! storage limits. The engine maps them onto `assay_mail::files` and runs
//! the boot checks; access keys come only from the named env vars.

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
        let d = assay_mail_defaults();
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
const fn assay_mail_defaults() -> (i64, i64) {
    (8 << 20, 8 << 20)
}

#[cfg(feature = "mail")]
impl FilesSection {
    /// The mail crate's config, boot-checked.
    pub fn to_config(&self) -> anyhow::Result<assay_mail::files::FilesConfig> {
        use assay_mail::files::{Backend, FilesConfig};
        let backend = match self.backend.as_str() {
            "db" => Backend::Db,
            "s3" => Backend::S3,
            other => anyhow::bail!("messages.files.backend must be db or s3, not {other:?}"),
        };
        let cfg = FilesConfig {
            backend,
            deployment_prefix: self.deployment_prefix.clone(),
            inline_threshold_bytes: self.inline_threshold_bytes,
            max_file_bytes_ceiling: self.max_file_bytes_ceiling,
            max_quota_bytes_ceiling: self.max_quota_bytes_ceiling,
            default_max_file_bytes: self.default_max_file_bytes,
            default_quota_bytes: self.default_quota_bytes,
            default_agent_cap_bytes: self.default_agent_cap_bytes,
            part_size_bytes: self.part_size_bytes,
            part_url_ttl_secs: self.part_url_ttl_secs,
            download_url_ttl_secs: self.download_url_ttl_secs,
            upload_session_ttl_secs: self.upload_session_ttl_secs,
            lifecycle_abort_days: self.lifecycle_abort_days,
            max_open_uploads_per_tenant: self.max_open_uploads_per_tenant,
            max_open_uploads_per_agent: self.max_open_uploads_per_agent,
            verify_concurrency: self.verify_concurrency,
            verify_max_attempts: self.verify_max_attempts,
            failed_verify_budget_per_agent_day: self.failed_verify_budget_per_agent_day,
            failed_verify_budget_per_tenant_day: self.failed_verify_budget_per_tenant_day,
            download_bytes_per_tenant_day: self.download_bytes_per_tenant_day,
            upload_bytes_per_tenant_day: self.upload_bytes_per_tenant_day,
            renewals_per_blob_viewer_hour: self.renewals_per_blob_viewer_hour,
            verify_per_tenant_concurrency: self.verify_per_tenant_concurrency,
            probe_interval_secs: self.probe_interval_secs,
            reaper_listparts_interval_secs: self.reaper_listparts_interval_secs,
            reaper_listparts_per_pass: self.reaper_listparts_per_pass,
            sweep_max_deletes_per_pass: self.sweep_max_deletes_per_pass,
            sweep_max_delete_fraction: self.sweep_max_delete_fraction,
            threshold_notifications_per_scope_day: self.threshold_notifications_per_scope_day,
            public_origins: self.public_origins.clone(),
        };
        cfg.validate(&self.other_deployment_prefixes)?;
        Ok(cfg)
    }

    /// The files tier: the S3 adapter for `s3`, with keys read from the
    /// environment only. A missing key stops the boot.
    pub fn build(&self) -> anyhow::Result<assay_mail::files::FilesCtx> {
        use assay_mail::files::{Backend, FilesCtx, s3};
        let cfg = self.to_config()?;
        if cfg.backend == Backend::Db {
            return Ok(FilesCtx::new(cfg, None));
        }
        let s = &self.s3;
        anyhow::ensure!(s.path_style, "messages.files.s3.path_style must be true");
        anyhow::ensure!(
            !s.endpoint.is_empty() && !s.region.is_empty() && !s.bucket.is_empty(),
            "messages.files.s3 needs endpoint, region and bucket"
        );
        let read = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("messages.files.s3: env {name} is not set"))
        };
        let creds =
            assay_sigv4::Credentials::new(read(&s.access_key_env)?, read(&s.secret_key_env)?);
        let store = s3::S3Store::new(s3::S3Config {
            endpoint: s.endpoint.trim_end_matches('/').to_string(),
            public_endpoint: s.public_endpoint.trim_end_matches('/').to_string(),
            region: s.region.clone(),
            bucket: s.bucket.clone(),
            credentials: creds,
        })?;
        Ok(FilesCtx::new(cfg, Some(std::sync::Arc::new(store))))
    }
}

#[cfg(all(test, feature = "mail"))]
mod tests {
    use super::*;

    #[test]
    fn defaults_build_the_db_tier_and_s3_needs_a_prefix_and_keys() {
        let d = FilesSection::default();
        assert!(d.build().is_ok());
        let s3 = FilesSection {
            backend: "s3".into(),
            ..FilesSection::default()
        };
        assert!(s3.to_config().is_err(), "no deployment prefix");
        let s3 = FilesSection {
            backend: "s3".into(),
            deployment_prefix: "agid-test-1".into(),
            s3: S3Section {
                endpoint: "https://s3.example.com".into(),
                region: "eu-central-1".into(),
                bucket: "agentid-files".into(),
                access_key_env: "ASSAY_TEST_FILES_KEY_UNSET".into(),
                secret_key_env: "ASSAY_TEST_FILES_SECRET_UNSET".into(),
                ..S3Section::default()
            },
            ..FilesSection::default()
        };
        let err = s3
            .build()
            .err()
            .expect("missing env refuses the boot")
            .to_string();
        assert!(err.contains("ASSAY_TEST_FILES_KEY_UNSET"), "{err}");
        let toml_src = "backend = \"db\"\nmax_quota_bytes_ceiling = 5\n[s3]\nregion = \"x\"\n";
        let parsed: FilesSection = toml::from_str(toml_src).unwrap();
        assert_eq!(parsed.max_quota_bytes_ceiling, 5);
        assert!(toml::from_str::<FilesSection>("bogus = 1").is_err());
    }
}
