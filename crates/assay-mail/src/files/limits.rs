//! Effective limits (§9.3): the operator ceiling over the tenant setting
//! over the default.

use serde::Serialize;

use super::FilesConfig;
use crate::store::usage_sql::TenantSettings;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Limits {
    pub max_file_bytes: i64,
    pub quota_bytes: i64,
    /// Applies to agents with no cap of their own; `None` = no cap.
    pub default_agent_cap_bytes: Option<i64>,
}

pub fn effective(cfg: &FilesConfig, s: &TenantSettings) -> Limits {
    let quota = s
        .quota_bytes
        .unwrap_or(cfg.default_quota_bytes)
        .min(cfg.max_quota_bytes_ceiling);
    let default_cap = s
        .default_agent_cap_bytes
        .or((cfg.default_agent_cap_bytes > 0).then_some(cfg.default_agent_cap_bytes))
        .map(|c| c.min(quota));
    Limits {
        max_file_bytes: s
            .max_file_bytes
            .unwrap_or(cfg.default_max_file_bytes)
            .min(cfg.max_file_bytes_ceiling),
        quota_bytes: quota,
        default_agent_cap_bytes: default_cap,
    }
}

/// An agent's cap and where it came from: `agent`, `default` or `none`.
pub fn agent_cap(row_cap: Option<i64>, limits: &Limits) -> (Option<i64>, &'static str) {
    match (row_cap, limits.default_agent_cap_bytes) {
        (Some(c), _) => (Some(c.min(limits.quota_bytes)), "agent"),
        (None, Some(d)) => (Some(d), "default"),
        (None, None) => (None, "none"),
    }
}

pub async fn for_tenant(ctx: &crate::types::MailCtx, tenant_id: &str) -> anyhow::Result<Limits> {
    let settings = ctx.store.tenant_settings(tenant_id).await?;
    Ok(effective(&ctx.files.cfg, &settings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ceilings_win_then_tenant_then_default() {
        let cfg = FilesConfig {
            max_file_bytes_ceiling: 100,
            max_quota_bytes_ceiling: 1000,
            default_max_file_bytes: 50,
            default_quota_bytes: 500,
            default_agent_cap_bytes: 0,
            ..FilesConfig::default()
        };
        let none = TenantSettings::default();
        assert_eq!(
            effective(&cfg, &none),
            Limits {
                max_file_bytes: 50,
                quota_bytes: 500,
                default_agent_cap_bytes: None
            }
        );
        let high = TenantSettings {
            max_file_bytes: Some(900),
            quota_bytes: Some(9000),
            default_agent_cap_bytes: Some(5000),
        };
        let l = effective(&cfg, &high);
        assert_eq!((l.max_file_bytes, l.quota_bytes), (100, 1000));
        assert_eq!(l.default_agent_cap_bytes, Some(1000));
        assert_eq!(agent_cap(Some(2000), &l), (Some(1000), "agent"));
        assert_eq!(agent_cap(None, &l), (Some(1000), "default"));
        assert_eq!(agent_cap(None, &effective(&cfg, &none)), (None, "none"));
    }
}
