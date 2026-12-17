//! OAuth for MCP clients (MCP authorization spec, revision 2026-07-28).
//!
//! A public MCP client discovers this server, registers (metadata document
//! or RFC 7591), and obtains an RFC 8707 audience-bound token whose `sub` is
//! an agent instance DID the signed-in owner approved. Without
//! [`super::OidcProviderConfig::with_mcp`] every route here answers 404.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, FromRef, FromRequestParts};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::routing::{get, post};
use parking_lot::Mutex;

use super::OidcProviderConfig;
use super::types::OidcClient;
use crate::ctx::AuthCtx;

pub mod cimd;
pub mod connections;
pub mod consent;
pub mod device;
pub mod grant;
pub mod metadata;
pub mod pages;
pub mod redirect;
pub mod registration;
pub mod store;

pub use cimd::{CimdFetcher, HttpCimdFetcher};
#[cfg(feature = "backend-postgres")]
pub use store::PostgresMcpStore;
#[cfg(feature = "backend-sqlite")]
pub use store::SqliteMcpStore;
pub use store::{ClientRegistration, Connection, DeviceGrant, McpStore};

pub const DEVICE_CODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub const OFFLINE_ACCESS: &str = "offline_access";

#[derive(Clone, Debug)]
pub struct McpConfig {
    /// Canonical URI of the protected MCP resource, e.g. `https://agentid.rs/mcp`.
    pub resource: String,
    pub resource_name: Option<String>,
    pub scopes: Vec<String>,
    pub access_token_ttl_secs: i64,
    pub dcr_enabled: bool,
    pub cimd_enabled: bool,
    pub device_enabled: bool,
    /// A dynamic registration not used for this long is deleted.
    pub registration_idle_ttl_secs: f64,
    /// A registration that never obtains a token is deleted after this.
    pub registration_unused_ttl_secs: f64,
    pub max_registrations: i64,
    /// Header carrying the client address, set by a trusted proxy
    /// (`cf-connecting-ip` behind Cloudflare). `None` = socket peer only.
    pub client_ip_header: Option<String>,
    /// CIDRs of proxies whose `client_ip_header` is believed. From any
    /// other peer the header is ignored and the socket peer is used.
    pub trusted_proxies: Vec<String>,
}

impl McpConfig {
    pub fn new(resource: impl Into<String>) -> Self {
        Self {
            resource: resource.into(),
            resource_name: None,
            scopes: vec!["mail".to_string()],
            access_token_ttl_secs: 900,
            dcr_enabled: true,
            cimd_enabled: true,
            device_enabled: true,
            registration_idle_ttl_secs: 30.0 * 86_400.0,
            registration_unused_ttl_secs: 3600.0,
            max_registrations: 10_000,
            client_ip_header: None,
            trusted_proxies: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub struct McpProvider {
    pub config: McpConfig,
    pub store: Arc<dyn McpStore>,
    pub fetcher: Arc<dyn CimdFetcher>,
    pub limiter: Arc<RateLimiter>,
}

impl McpProvider {
    pub fn new(config: McpConfig, store: Arc<dyn McpStore>) -> Self {
        Self {
            config,
            store,
            fetcher: Arc::new(HttpCimdFetcher),
            limiter: Arc::new(RateLimiter::default()),
        }
    }

    pub fn with_fetcher(mut self, fetcher: Arc<dyn CimdFetcher>) -> Self {
        self.fetcher = fetcher;
        self
    }

    /// Canonical form of the configured resource.
    pub fn resource(&self) -> String {
        canonical_resource(&self.config.resource).unwrap_or_else(|| self.config.resource.clone())
    }

    pub fn is_resource(&self, candidate: &str) -> bool {
        canonical_resource(candidate).is_some_and(|c| c == self.resource())
    }
}

/// RFC 8707 / MCP canonical server URI: absolute, no fragment, scheme and
/// host lower-cased (the `url` crate normalises both), no trailing slash on
/// a bare origin.
pub fn canonical_resource(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    if url.fragment().is_some() || url.cannot_be_a_base() || url.host_str().is_none() {
        return None;
    }
    let s = url.to_string();
    Some(if url.path() == "/" && url.query().is_none() {
        s.trim_end_matches('/').to_string()
    } else {
        s
    })
}

/// Fixed-window counter per key. Process-local: a multi-node deployment
/// gets one window per node, which still bounds abuse per node.
#[derive(Default)]
pub struct RateLimiter {
    windows: Mutex<HashMap<String, Window>>,
}

struct Window {
    start: f64,
    count: u32,
    secs: f64,
}

impl RateLimiter {
    pub fn allow(&self, key: &str, limit: u32, window_secs: f64, now: f64) -> bool {
        let mut map = self.windows.lock();
        if map.len() > 50_000 {
            map.retain(|_, w| now - w.start < w.secs);
        }
        let w = map.entry(key.to_string()).or_insert(Window {
            start: now,
            count: 0,
            secs: window_secs,
        });
        if now - w.start >= w.secs {
            *w = Window {
                start: now,
                count: 0,
                secs: window_secs,
            };
        }
        if w.count >= limit {
            return false;
        }
        w.count += 1;
        true
    }
}

/// Socket peer address, when the server records it.
pub struct PeerIp(pub Option<IpAddr>);

impl<S: Send + Sync> FromRequestParts<S> for PeerIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(PeerIp(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0.ip()),
        ))
    }
}

/// `a.b.c.d/n` or `x::y/n`; a bare address is a host route.
pub fn parse_cidr(raw: &str) -> Option<(IpAddr, u8)> {
    let (addr, len) = match raw.trim().split_once('/') {
        Some((a, l)) => (a, Some(l.parse::<u8>().ok()?)),
        None => (raw.trim(), None),
    };
    let ip = addr.parse::<IpAddr>().ok()?.to_canonical();
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let len = len.unwrap_or(max);
    (len <= max).then_some((ip, len))
}

fn cidr_contains(cidr: &str, ip: IpAddr) -> bool {
    let Some((net, len)) = parse_cidr(cidr) else {
        return false;
    };
    let bits = |a: IpAddr| -> (u128, u32) {
        match a {
            IpAddr::V4(v4) => (u128::from(u32::from(v4)) << 96, 32),
            IpAddr::V6(v6) => (u128::from(v6), 128),
        }
    };
    let ((n, nw), (i, iw)) = (bits(net), bits(ip.to_canonical()));
    if nw != iw {
        return false;
    }
    let mask = if len == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(len))
    };
    n & mask == i & mask
}

/// Rate-limit key for the caller. The configured header is believed only
/// from a trusted proxy peer; otherwise the socket peer is the caller.
/// IPv6 is keyed by its /64, the unit one host can usually rotate within;
/// IPv4-mapped IPv6 is treated as the IPv4 address it carries.
pub fn client_ip(headers: &HeaderMap, peer: &PeerIp, mcp: &McpProvider) -> String {
    let peer_ip = peer.0.map(|ip| ip.to_canonical());
    let trusted_peer = peer_ip.is_some_and(|p| {
        mcp.config
            .trusted_proxies
            .iter()
            .any(|c| cidr_contains(c, p))
    });
    let from_header = mcp
        .config
        .client_ip_header
        .as_deref()
        .filter(|_| trusted_peer)
        .and_then(|name| {
            // The trusted proxy appends its own line last; earlier lines and
            // earlier list entries are the client's to forge.
            headers
                .get_all(name)
                .iter()
                .next_back()
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit(',').next())
                .and_then(|v| v.trim().parse::<IpAddr>().ok())
                .map(|ip| ip.to_canonical())
        });
    match from_header.or(peer_ip) {
        Some(IpAddr::V6(v6)) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        Some(ip) => ip.to_string(),
        None => "unknown".to_string(),
    }
}

/// Who pays for a first metadata-document fetch: the signed-in owner, else
/// the caller's address. Owners draw on a per-owner budget and an
/// owner-only global cap, so anonymous callers cannot exhaust them.
pub async fn caller_key(ctx: &AuthCtx, headers: &HeaderMap, peer: &PeerIp) -> String {
    if let Some(sid) =
        crate::oidc_provider::handlers::parse_cookie(headers, crate::session::SESSION_COOKIE)
        && let Ok(Some(s)) = ctx.sessions.get(&sid).await
        && s.expires_at > now_secs()
    {
        return format!("user:{}", s.user_id);
    }
    match ctx.oidc_provider.as_ref().and_then(|p| p.mcp.as_ref()) {
        Some(m) => format!("ip:{}", client_ip(headers, peer, m)),
        None => "ip:unknown".to_string(),
    }
}

/// Delete expired registrations in batches until a short batch: the client
/// row first, then the registration, so a failure never orphans a client.
/// Also drops expired device codes. Returns the registrations removed.
pub async fn sweep_expired(provider: &OidcProviderConfig, batch: i64) -> anyhow::Result<usize> {
    let Some(mcp) = mcp(provider) else {
        return Ok(0);
    };
    let now = now_secs();
    let mut removed = 0;
    loop {
        let ids = mcp
            .store
            .expired_registrations(now, now - CIMD_IDLE_SECS, batch)
            .await?;
        let n = ids.len();
        for id in ids {
            provider.clients.delete(&id).await?;
            mcp.store.delete_registration(&id).await?;
            removed += 1;
        }
        if (n as i64) < batch {
            break;
        }
    }
    mcp.store.delete_expired_devices(now).await?;
    Ok(removed)
}

pub fn mcp(provider: &OidcProviderConfig) -> Option<&McpProvider> {
    provider.mcp.as_ref()
}

pub(crate) fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(crate) fn audit(event: &str, fields: &[(&str, &str)]) {
    let detail = fields
        .iter()
        .map(|(k, v)| format!("{k}={v:?}"))
        .collect::<Vec<_>>()
        .join(" ");
    tracing::info!(target: "assay_auth::audit", event, "{detail}");
}

/// Resolve `client_id` to a client: registered rows first (refreshing a
/// stale metadata document, expiring idle dynamic registrations), then a
/// first-seen client ID metadata document URL.
pub async fn lookup_client(
    provider: &OidcProviderConfig,
    client_id: &str,
) -> anyhow::Result<Option<OidcClient>> {
    lookup_client_inner(provider, client_id, None).await
}

/// Like [`lookup_client`], and may fetch a never-seen metadata document,
/// charged to `caller` (an owner or a client address). Only the entry
/// points of a flow (`/authorize`, `/device_authorization`) do first
/// fetches; later steps see the cached client.
pub async fn lookup_client_for(
    provider: &OidcProviderConfig,
    client_id: &str,
    caller: &str,
) -> anyhow::Result<Option<OidcClient>> {
    lookup_client_inner(provider, client_id, Some(caller)).await
}

async fn lookup_client_inner(
    provider: &OidcProviderConfig,
    client_id: &str,
    first_fetch_caller: Option<&str>,
) -> anyhow::Result<Option<OidcClient>> {
    let Some(mcp) = mcp(provider) else {
        return provider.clients.get(client_id).await;
    };
    let now = now_secs();
    let registration = mcp.store.get_registration(client_id).await?;
    match registration {
        Some(reg) if reg.kind == store::KIND_CIMD => {
            let cached = provider.clients.get(client_id).await?;
            if reg.expires_at > now && cached.is_some() {
                return Ok(cached);
            }
            cimd::resolve(
                provider,
                mcp,
                client_id,
                now,
                cimd::Fetch::Refresh {
                    stale: cached.map(Box::new),
                    expired_at: reg.expires_at,
                    used: reg.last_used_at != reg.created_at,
                },
            )
            .await
        }
        Some(reg) => {
            if reg.expires_at <= now {
                provider.clients.delete(client_id).await?;
                mcp.store.delete_registration(client_id).await?;
                audit("oauth.dcr.expired", &[("client_id", client_id)]);
                return Ok(None);
            }
            provider.clients.get(client_id).await
        }
        None => match provider.clients.get(client_id).await? {
            Some(c) => Ok(Some(c)),
            None if mcp.config.cimd_enabled && cimd::looks_like_metadata_url(client_id) => {
                match first_fetch_caller {
                    Some(caller) => {
                        cimd::resolve(provider, mcp, client_id, now, cimd::Fetch::New { caller })
                            .await
                    }
                    None => Ok(None),
                }
            }
            None => Ok(None),
        },
    }
}

pub const DCR_PREFIX: &str = "dcr_";
/// A metadata-document client is forgotten only after this long without a
/// token: longer than a refresh token lives (plus the hourly throttle on
/// recording use), so no live refresh token outlives its client row.
pub const CIMD_IDLE_SECS: f64 = crate::oidc_provider::token::REFRESH_TOKEN_LIFETIME_SECS + 7200.0;

/// Whether `client_id` was registered dynamically (DCR or metadata document).
/// The id shape alone decides when it can, so a lost registration row never
/// turns a dynamic client into a first-party one.
pub async fn is_dynamic_client(
    provider: &OidcProviderConfig,
    client_id: &str,
) -> anyhow::Result<bool> {
    let Some(m) = mcp(provider) else {
        return Ok(false);
    };
    if client_id.starts_with(DCR_PREFIX) || cimd::looks_like_metadata_url(client_id) {
        return Ok(true);
    }
    Ok(m.store.get_registration(client_id).await?.is_some())
}

/// A dynamic client obtained a token: it is in use, so push its idle
/// expiry out (at most hourly writes).
pub async fn mark_used(provider: &OidcProviderConfig, client_id: &str) -> anyhow::Result<()> {
    let Some(mcp) = mcp(provider) else {
        return Ok(());
    };
    let now = now_secs();
    mcp.store
        .mark_registration_used(client_id, now, now + mcp.config.registration_idle_ttl_secs)
        .await
}

/// Routes mounted under the issuer path (beside `/authorize`, `/token`).
pub fn issuer_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    AuthCtx: FromRef<S>,
{
    Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            get(metadata::authorization_server_handler),
        )
        .route("/register", post(registration::register_post))
        .route("/authorize/agent", post(consent::agent_consent_post))
        .route(
            "/device_authorization",
            post(device::device_authorization_post),
        )
        .route("/device", get(device::device_get).post(device::device_post))
}

/// Routes mounted at the host root: RFC 8414 path-inserted metadata for an
/// issuer with a path, and RFC 9728 protected resource metadata.
pub fn root_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    AuthCtx: FromRef<S>,
{
    Router::new()
        .route(
            "/.well-known/oauth-authorization-server/{*issuer_path}",
            get(metadata::authorization_server_inserted),
        )
        .route(
            "/.well-known/openid-configuration/{*issuer_path}",
            get(metadata::authorization_server_inserted),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(metadata::protected_resource_root),
        )
        .route(
            "/.well-known/oauth-protected-resource/{*resource_path}",
            get(metadata::protected_resource_inserted),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_resource_normalises_case_and_bare_origin_slash() {
        assert_eq!(
            canonical_resource("HTTPS://AgentID.rs/mcp").as_deref(),
            Some("https://agentid.rs/mcp")
        );
        assert_eq!(
            canonical_resource("https://agentid.rs/").as_deref(),
            Some("https://agentid.rs")
        );
        assert_eq!(canonical_resource("https://agentid.rs/mcp#x"), None);
        assert_eq!(canonical_resource("agentid.rs/mcp"), None);
    }

    #[test]
    fn resource_match_rejects_other_paths_and_hosts() {
        let p = McpProvider::new(McpConfig::new("https://agentid.rs/mcp"), Arc::new(NoStore));
        assert!(p.is_resource("https://AGENTID.rs/mcp"));
        assert!(!p.is_resource("https://agentid.rs/mcp/"));
        assert!(!p.is_resource("https://agentid.rs/other"));
        assert!(!p.is_resource("https://evil.example/mcp"));
    }

    #[test]
    fn client_key_trusts_only_the_configured_header_and_groups_ipv6_by_64() {
        let mut p = McpProvider::new(McpConfig::new("https://agentid.rs/mcp"), Arc::new(NoStore));
        let mut h = HeaderMap::new();
        h.insert("cf-connecting-ip", "2001:db8:1:2:aaaa::1".parse().unwrap());
        h.insert("x-forwarded-for", "9.9.9.9".parse().unwrap());
        let peer = PeerIp(Some("203.0.113.5".parse().unwrap()));
        assert_eq!(client_ip(&h, &peer, &p), "203.0.113.5");
        p.config.client_ip_header = Some("cf-connecting-ip".to_string());
        assert_eq!(
            client_ip(&h, &peer, &p),
            "203.0.113.5",
            "header ignored from an untrusted peer"
        );
        p.config.trusted_proxies = vec!["203.0.113.0/24".to_string()];
        assert_eq!(client_ip(&h, &peer, &p), "2001:db8:1:2::/64");
        h.insert("cf-connecting-ip", "2001:db8:1:2:bbbb::9".parse().unwrap());
        assert_eq!(client_ip(&h, &peer, &p), "2001:db8:1:2::/64");
    }

    #[test]
    fn forwarded_list_uses_the_entry_the_trusted_proxy_appended() {
        let mut p = McpProvider::new(McpConfig::new("https://agentid.rs/mcp"), Arc::new(NoStore));
        p.config.client_ip_header = Some("x-forwarded-for".to_string());
        p.config.trusted_proxies = vec!["10.0.0.1/32".to_string()];
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "6.6.6.6, 198.51.100.9".parse().unwrap());
        let peer = PeerIp(Some("10.0.0.1".parse().unwrap()));
        assert_eq!(client_ip(&h, &peer, &p), "198.51.100.9");
    }

    #[test]
    fn a_forged_earlier_header_line_is_ignored() {
        let mut p = McpProvider::new(McpConfig::new("https://agentid.rs/mcp"), Arc::new(NoStore));
        p.config.client_ip_header = Some("x-forwarded-for".to_string());
        p.config.trusted_proxies = vec!["10.0.0.1/32".to_string()];
        let peer = PeerIp(Some("10.0.0.1".parse().unwrap()));
        for spoof in ["6.6.6.6", "7.7.7.7"] {
            let mut h = HeaderMap::new();
            h.append("x-forwarded-for", spoof.parse().unwrap());
            h.append("x-forwarded-for", "198.51.100.9".parse().unwrap());
            assert_eq!(client_ip(&h, &peer, &p), "198.51.100.9");
        }
    }

    #[test]
    fn ipv4_mapped_peers_key_by_their_ipv4_address() {
        let p = McpProvider::new(McpConfig::new("https://agentid.rs/mcp"), Arc::new(NoStore));
        let h = HeaderMap::new();
        let a = PeerIp(Some("::ffff:198.51.100.1".parse().unwrap()));
        let b = PeerIp(Some("::ffff:198.51.100.2".parse().unwrap()));
        assert_eq!(client_ip(&h, &a, &p), "198.51.100.1");
        assert_ne!(client_ip(&h, &a, &p), client_ip(&h, &b, &p));
    }

    #[test]
    fn cidr_matching() {
        assert!(cidr_contains("10.99.0.0/24", "10.99.0.7".parse().unwrap()));
        assert!(!cidr_contains("10.99.0.0/24", "10.99.1.7".parse().unwrap()));
        assert!(cidr_contains(
            "88.198.19.148",
            "::ffff:88.198.19.148".parse().unwrap()
        ));
        assert!(!cidr_contains(
            "88.198.19.148/32",
            "88.198.19.149".parse().unwrap()
        ));
        assert!(cidr_contains(
            "2001:db8::/32",
            "2001:db8:5::1".parse().unwrap()
        ));
        assert!(!cidr_contains("10.0.0.0/8", "::a00:1".parse().unwrap()));
        assert!(parse_cidr("10.0.0.0/33").is_none());
        assert!(parse_cidr("nonsense").is_none());
    }

    #[test]
    fn rate_limiter_caps_per_window_and_resets() {
        let l = RateLimiter::default();
        assert!(l.allow("k", 2, 60.0, 0.0));
        assert!(l.allow("k", 2, 60.0, 1.0));
        assert!(!l.allow("k", 2, 60.0, 2.0));
        assert!(l.allow("other", 2, 60.0, 2.0));
        assert!(l.allow("k", 2, 60.0, 61.0));
    }

    pub(crate) struct NoStore;

    #[async_trait::async_trait]
    impl McpStore for NoStore {
        async fn put_registration(&self, _: &ClientRegistration) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get_registration(&self, _: &str) -> anyhow::Result<Option<ClientRegistration>> {
            Ok(None)
        }
        async fn delete_registration(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn expired_registrations(
            &self,
            _: f64,
            _: f64,
            _: i64,
        ) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
        async fn count_dcr_registrations(&self) -> anyhow::Result<i64> {
            Ok(0)
        }
        async fn oldest_unused_dcr(&self) -> anyhow::Result<Option<String>> {
            Ok(None)
        }
        async fn mark_registration_used(&self, _: &str, _: f64, _: f64) -> anyhow::Result<()> {
            Ok(())
        }
        async fn create_device(&self, _: &DeviceGrant) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get_device(&self, _: &str) -> anyhow::Result<Option<DeviceGrant>> {
            Ok(None)
        }
        async fn get_device_by_user_code(&self, _: &str) -> anyhow::Result<Option<DeviceGrant>> {
            Ok(None)
        }
        async fn decide_device(
            &self,
            _: &str,
            _: &str,
            _: Option<&str>,
            _: f64,
        ) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn record_poll(&self, _: &str, _: f64, _: i64) -> anyhow::Result<()> {
            Ok(())
        }
        async fn consume_device(&self, _: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn delete_expired_devices(&self, _: f64) -> anyhow::Result<u64> {
            Ok(0)
        }
    }
}
