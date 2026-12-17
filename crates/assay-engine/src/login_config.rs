//! `[auth.login]`: how password login finds the caller's address.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AuthLoginConfig {
    /// Request header holding the client address, set by a proxy you trust
    /// (`cf-connecting-ip` behind a Cloudflare tunnel). Unset = the socket
    /// peer, and per-address limits then apply only to public peers.
    #[serde(default)]
    pub client_ip_header: Option<String>,
    /// CIDRs of the proxies allowed to set `client_ip_header`.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
}

impl AuthLoginConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        validate_client_ip(
            "auth.login",
            self.client_ip_header.as_deref(),
            &self.trusted_proxies,
        )
    }

    #[cfg(feature = "auth-session")]
    pub fn to_guard(
        &self,
        mcp_header: Option<&str>,
    ) -> assay_auth::session::login_guard::LoginGuard {
        if self.client_ip_header.is_none() {
            tracing::warn!(
                mcp_client_ip_header = mcp_header,
                "auth.login.client_ip_header is unset: login limits key on the socket peer, \
                 so behind a proxy with a public address every caller shares one count"
            );
        }
        assay_auth::session::login_guard::LoginGuard::new(
            assay_auth::session::login_guard::FAILURE_WINDOW,
            assay_auth::session::client_ip::ClientIpConfig {
                header: self.client_ip_header.clone(),
                trusted_proxies: self.trusted_proxies.clone(),
            },
        )
    }
}

/// Refuse settings that would silently weaken address-keyed limits.
pub fn validate_client_ip(
    section: &str,
    header: Option<&str>,
    trusted_proxies: &[String],
) -> anyhow::Result<()> {
    #[cfg(feature = "auth-session")]
    if let Some(bad) = trusted_proxies
        .iter()
        .find(|c| assay_auth::session::client_ip::parse_cidr(c).is_none())
    {
        anyhow::bail!("{section}.trusted_proxies: {bad:?} is not a CIDR");
    }
    if header.is_some() && trusted_proxies.is_empty() {
        anyhow::bail!(
            "{section}.client_ip_header needs trusted_proxies: without them the header is \
             never believed"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_login_header_needs_parseable_trusted_proxies() {
        let cfg = |v: serde_json::Value| -> AuthLoginConfig { serde_json::from_value(v).unwrap() };
        assert!(cfg(serde_json::json!({})).validate().is_ok());
        let mut v = serde_json::json!({ "client_ip_header": "cf-connecting-ip" });
        assert!(cfg(v.clone()).validate().is_err());
        v["trusted_proxies"] = serde_json::json!(["10.0.0.0/8"]);
        assert!(cfg(v.clone()).validate().is_ok());
        v["trusted_proxies"] = serde_json::json!(["not-a-cidr"]);
        assert!(cfg(v).validate().is_err());
    }

    #[test]
    fn the_shipped_fly_config_keys_login_limits_on_the_fly_client_address() {
        let raw = include_str!("../../../service/engine.toml");
        let cfg: crate::config::EngineConfig = toml::from_str(raw).unwrap();
        cfg.auth.login.validate().unwrap();
        assert_eq!(
            cfg.auth.login.client_ip_header.as_deref(),
            Some("fly-client-ip")
        );
        assert_eq!(cfg.auth.login.trusted_proxies, ["172.16.0.0/12"]);
    }
}
