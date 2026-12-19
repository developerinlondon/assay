//! OAuth Client ID Metadata Documents: the `client_id` is an https URL whose
//! body describes the client. Fetched with a pinned, public-only address so
//! a client_id cannot point the server at its own network.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use url::{Host, Url};

use super::store::{ClientRegistration, KIND_CIMD};
use super::{DEVICE_CODE_GRANT, McpProvider, audit, redirect};
use crate::oidc_provider::OidcProviderConfig;
use crate::oidc_provider::types::{OidcClient, TokenAuthMethod};

pub const MAX_DOCUMENT_BYTES: usize = 16 * 1024;
const MAX_URL_LEN: usize = 2000;
const MIN_CACHE_SECS: u64 = 300;
const MAX_CACHE_SECS: u64 = 86_400;
const DEFAULT_CACHE_SECS: u64 = 3600;
const MAX_REDIRECT_URIS: usize = 10;
const MAX_NAME_CHARS: usize = 100;
const GLOBAL_FETCHES_PER_MINUTE: u32 = 120;
const NEW_FETCHES_PER_CALLER: u32 = 20;
const REFRESHES_PER_MINUTE: u32 = 240;
const REFRESHES_PER_CLIENT: u32 = 2;
/// How long past cache expiry a refused refresh may still serve the old
/// document; beyond it a de-listed redirect URI must not keep working.
const MAX_STALE_SECS: f64 = 3600.0;

pub struct FetchedDocument {
    pub body: Vec<u8>,
    pub max_age: Option<u64>,
}

#[async_trait]
pub trait CimdFetcher: Send + Sync + 'static {
    async fn fetch(&self, url: &Url) -> Result<FetchedDocument, String>;
}

/// `https://host/path` in normalised form (dot segments and odd encodings
/// would change under parsing, so they fail the equality check).
pub fn looks_like_metadata_url(client_id: &str) -> bool {
    if client_id.len() > MAX_URL_LEN || !client_id.starts_with("https://") {
        return false;
    }
    let Ok(url) = Url::parse(client_id) else {
        return false;
    };
    url.as_str() == client_id
        && matches!(url.host(), Some(Host::Domain(_)))
        && url.port().is_none()
        && url.path() != "/"
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let seg = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] & 0xffc0) == 0xfec0
                || seg[0] == 0x2002
                || (seg[0] == 0x2001 && (seg[1] == 0 || seg[1] == 0x0db8))
                || (seg[0] == 0x0064 && seg[1] == 0xff9b)
                || seg[..6] == [0, 0, 0, 0, 0, 0])
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        || (o[0] == 198 && (o[1] & 0xfe) == 18)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || o[0] >= 240)
}

fn parse_max_age(cache_control: Option<&str>) -> Option<u64> {
    let cc = cache_control?.to_ascii_lowercase();
    if cc.contains("no-store") || cc.contains("no-cache") {
        return Some(0);
    }
    cc.split(',')
        .filter_map(|d| d.trim().strip_prefix("max-age="))
        .find_map(|v| v.trim().parse().ok())
}

#[derive(Default)]
pub struct HttpCimdFetcher;

#[async_trait]
impl CimdFetcher for HttpCimdFetcher {
    async fn fetch(&self, url: &Url) -> Result<FetchedDocument, String> {
        let Some(Host::Domain(host)) = url.host() else {
            return Err("client_id host must be a domain name".to_string());
        };
        if url.port().is_some_and(|p| p != 443) {
            return Err("client_id must use port 443".to_string());
        }
        let port = 443;
        let addrs: Vec<SocketAddr> = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::lookup_host((host, port)),
        )
        .await
        .map_err(|_| "dns timeout".to_string())?
        .map_err(|e| format!("dns: {e}"))?
        .collect();
        if addrs.is_empty() || !addrs.iter().all(|a| is_public_ip(a.ip())) {
            return Err("client_id host resolves to a non-public address".to_string());
        }
        let client = reqwest::Client::builder()
            .resolve(host, addrs[0])
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        let mut resp = client
            .get(url.clone())
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|e| format!("fetch: {e}"))?;
        if resp.status() != reqwest::StatusCode::OK {
            return Err(format!("metadata document answered {}", resp.status()));
        }
        if resp.content_length().unwrap_or(0) as usize > MAX_DOCUMENT_BYTES {
            return Err("metadata document too large".to_string());
        }
        let max_age = parse_max_age(
            resp.headers()
                .get(reqwest::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
        );
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| format!("read: {e}"))? {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_DOCUMENT_BYTES {
                return Err("metadata document too large".to_string());
            }
        }
        Ok(FetchedDocument { body, max_age })
    }
}

#[derive(Deserialize)]
struct MetadataDocument {
    client_id: String,
    client_name: String,
    redirect_uris: Vec<String>,
    #[serde(default)]
    grant_types: Option<Vec<String>>,
    #[serde(default)]
    token_endpoint_auth_method: Option<String>,
}

/// Grant types a public dynamic client may hold, defaulting to code + refresh.
pub fn allowed_grant_types(requested: Option<&[String]>) -> Result<Vec<String>, String> {
    let supported = ["authorization_code", "refresh_token", DEVICE_CODE_GRANT];
    let Some(req) = requested else {
        return Ok(vec![
            "authorization_code".to_string(),
            "refresh_token".to_string(),
        ]);
    };
    if let Some(bad) = req.iter().find(|g| !supported.contains(&g.as_str())) {
        return Err(format!("grant_type {bad:?} is not supported"));
    }
    if !req
        .iter()
        .any(|g| g == "authorization_code" || g == DEVICE_CODE_GRANT)
    {
        return Err("grant_types must include authorization_code or device_code".to_string());
    }
    Ok(req.to_vec())
}

/// Shared shape check for a public client's self-asserted metadata.
pub fn build_public_client(
    client_id: &str,
    name: &str,
    redirect_uris: &[String],
    grant_types: Option<&[String]>,
    auth_method: Option<&str>,
    scopes: &[String],
    now: f64,
) -> Result<OidcClient, String> {
    if auth_method.is_some_and(|m| m != "none") {
        return Err("only token_endpoint_auth_method \"none\" is supported".to_string());
    }
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err("client_name is required (max 100 characters)".to_string());
    }
    let grant_types = allowed_grant_types(grant_types)?;
    let needs_redirect = grant_types.iter().any(|g| g == "authorization_code");
    if (needs_redirect && redirect_uris.is_empty()) || redirect_uris.len() > MAX_REDIRECT_URIS {
        return Err("redirect_uris must list 1 to 10 URIs".to_string());
    }
    for uri in redirect_uris {
        redirect::validate_registered(uri)?;
    }
    let mut client = OidcClient::new(client_id, name, now);
    client.client_secret_hash = None;
    client.redirect_uris = redirect_uris.to_vec();
    client.token_endpoint_auth_method = TokenAuthMethod::None;
    client.default_scopes = scopes.to_vec();
    client.require_consent = true;
    client.grant_types = grant_types;
    client.response_types = vec!["code".to_string()];
    client.pkce_required = true;
    client.logo_url = None;
    client.backchannel_logout_uri = None;
    Ok(client)
}

pub fn parse_document(
    client_id: &str,
    body: &[u8],
    scopes: &[String],
    now: f64,
) -> Result<OidcClient, String> {
    let doc: MetadataDocument =
        serde_json::from_slice(body).map_err(|e| format!("metadata document: {e}"))?;
    if doc.client_id != client_id {
        return Err("metadata document client_id does not match its URL".to_string());
    }
    build_public_client(
        client_id,
        &doc.client_name,
        &doc.redirect_uris,
        doc.grant_types.as_deref(),
        doc.token_endpoint_auth_method.as_deref(),
        scopes,
        now,
    )
}

/// Fetch (or refetch) the document and persist it as a client row.
/// Why a document is being fetched. First fetches and refreshes draw on
/// separate budgets, so a flood of never-seen client ids cannot stop known
/// clients from refreshing; a refused refresh serves the cached client.
pub enum Fetch<'a> {
    /// Never seen; `caller` is the requesting owner or address.
    New { caller: &'a str },
    /// Cache expired at `expired_at`; the client row as last fetched, if
    /// still present.
    /// `used`: the client has obtained a token through this server.
    Refresh {
        stale: Option<Box<OidcClient>>,
        expired_at: f64,
        used: bool,
    },
}

/// Narrowest bucket first, so a caller exhausts its own budget before it
/// can touch a shared one: first fetches charge the caller, its class's
/// global cap, then the host; refreshes charge the client id, its host,
/// then a global cap split by whether the client has ever issued a token,
/// so a dead never-used document cannot starve clients in real use.
fn fetch_allowed(
    mcp: &McpProvider,
    client_id: &str,
    host: &str,
    mode: &Fetch<'_>,
    now: f64,
) -> bool {
    let l = &mcp.limiter;
    match mode {
        Fetch::New { caller } => {
            let global = if caller.starts_with("user:") {
                "cimd:new:user:*"
            } else {
                "cimd:new:anon:*"
            };
            l.allow(
                &format!("cimd:new:{caller}"),
                NEW_FETCHES_PER_CALLER,
                60.0,
                now,
            ) && l.allow(global, GLOBAL_FETCHES_PER_MINUTE, 60.0, now)
                && l.allow(&format!("cimd:host:{host}"), 30, 60.0, now)
        }
        Fetch::Refresh { used, .. } => {
            let global = if *used {
                "cimd:refresh:used:*"
            } else {
                "cimd:refresh:unused:*"
            };
            l.allow(
                &format!("cimd:refresh-id:{client_id}"),
                REFRESHES_PER_CLIENT,
                60.0,
                now,
            ) && l.allow(&format!("cimd:refresh-host:{host}"), 30, 60.0, now)
                && l.allow(global, REFRESHES_PER_MINUTE, 60.0, now)
        }
    }
}

pub async fn resolve(
    provider: &OidcProviderConfig,
    mcp: &McpProvider,
    client_id: &str,
    now: f64,
    mode: Fetch<'_>,
) -> anyhow::Result<Option<OidcClient>> {
    let Ok(url) = Url::parse(client_id) else {
        return Ok(None);
    };
    let host = url.host_str().unwrap_or_default().to_string();
    if !fetch_allowed(mcp, client_id, &host, &mode, now) {
        if let Fetch::Refresh {
            stale: Some(c),
            expired_at,
            ..
        } = mode
            && now - expired_at <= MAX_STALE_SECS
        {
            audit("oauth.cimd.served_stale", &[("client_id", client_id)]);
            return Ok(Some(*c));
        }
        audit("oauth.cimd.rate_limited", &[("client_id", client_id)]);
        return Ok(None);
    }
    let fetched = match mcp.fetcher.fetch(&url).await {
        Ok(f) => f,
        Err(e) => {
            audit(
                "oauth.cimd.fetch_failed",
                &[("client_id", client_id), ("error", &e)],
            );
            return Ok(None);
        }
    };
    let client = match parse_document(client_id, &fetched.body, &mcp.config.scopes, now) {
        Ok(c) => c,
        Err(e) => {
            audit(
                "oauth.cimd.rejected",
                &[("client_id", client_id), ("error", &e)],
            );
            return Ok(None);
        }
    };
    let ttl = fetched
        .max_age
        .unwrap_or(DEFAULT_CACHE_SECS)
        .clamp(MIN_CACHE_SECS, MAX_CACHE_SECS) as f64;
    match provider.clients.get(client_id).await? {
        Some(existing) => {
            let mut updated = client.clone();
            updated.created_at = existing.created_at;
            provider.clients.update(&updated).await?;
        }
        None => provider.clients.create(&client).await?,
    }
    mcp.store
        .put_registration(&ClientRegistration {
            client_id: client_id.to_string(),
            kind: KIND_CIMD.to_string(),
            created_at: now,
            last_used_at: now,
            expires_at: now + ttl,
        })
        .await?;
    audit("oauth.cimd.fetched", &[("client_id", client_id)]);
    Ok(Some(client))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scopes() -> Vec<String> {
        vec!["messages".to_string()]
    }

    #[test]
    fn metadata_url_shape() {
        assert!(looks_like_metadata_url(
            "https://claude.ai/oauth/mcp-client.json"
        ));
        assert!(!looks_like_metadata_url("http://claude.ai/client.json"));
        assert!(!looks_like_metadata_url("https://claude.ai/"));
        assert!(!looks_like_metadata_url("https://claude.ai"));
        assert!(!looks_like_metadata_url("https://10.0.0.1/client.json"));
        assert!(!looks_like_metadata_url(
            "https://a.example/x/../client.json"
        ));
        assert!(!looks_like_metadata_url("https://u@a.example/client.json"));
        assert!(!looks_like_metadata_url("https://a.example/client.json#f"));
        assert!(!looks_like_metadata_url(
            "https://a.example:8443/client.json"
        ));
    }

    #[test]
    fn non_public_addresses_are_refused() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "64:ff9b:1::a00:1",
            "2002:a00:1::1",
            "2001::1",
            "fec0::1",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip} must be refused");
        }
        assert!(is_public_ip("1.1.1.1".parse().unwrap()));
        assert!(is_public_ip("2606:4700::1111".parse().unwrap()));
    }

    #[test]
    fn document_client_id_must_equal_its_url() {
        let id = "https://app.example/client.json";
        let body = br#"{"client_id":"https://evil.example/client.json","client_name":"X","redirect_uris":["https://app.example/cb"]}"#;
        assert!(parse_document(id, body, &scopes(), 0.0).is_err());
        let ok = br#"{"client_id":"https://app.example/client.json","client_name":"App","redirect_uris":["https://app.example/cb"]}"#;
        let client = parse_document(id, ok, &scopes(), 0.0).unwrap();
        assert_eq!(client.token_endpoint_auth_method, TokenAuthMethod::None);
        assert!(client.pkce_required);
    }

    #[test]
    fn document_requires_name_and_safe_redirects() {
        let id = "https://app.example/client.json";
        let no_name = br#"{"client_id":"https://app.example/client.json","redirect_uris":["https://app.example/cb"]}"#;
        assert!(parse_document(id, no_name, &scopes(), 0.0).is_err());
        let bad_redirect = br#"{"client_id":"https://app.example/client.json","client_name":"A","redirect_uris":["http://evil.example/cb"]}"#;
        assert!(parse_document(id, bad_redirect, &scopes(), 0.0).is_err());
        let secret = br#"{"client_id":"https://app.example/client.json","client_name":"A","redirect_uris":["https://app.example/cb"],"token_endpoint_auth_method":"client_secret_basic"}"#;
        assert!(parse_document(id, secret, &scopes(), 0.0).is_err());
    }

    #[test]
    fn cache_control_parsing() {
        assert_eq!(parse_max_age(Some("public, max-age=600")), Some(600));
        assert_eq!(parse_max_age(Some("no-store")), Some(0));
        assert_eq!(parse_max_age(None), None);
    }
}
