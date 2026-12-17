//! The one check every URL the engine calls must pass. A URL is refused
//! unless it is `https` to a host whose every resolved address is public, or
//! its exact origin is on the operator allowlist. The address that passed is
//! the one the request connects to, so a second DNS answer cannot move the
//! connection somewhere private.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use url::{Host, Url};

pub const MAX_URL_BYTES: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    Malformed(&'static str),
    Scheme,
    BlockedAddress(IpAddr),
    Unresolvable,
}

impl Refusal {
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::Malformed(_) => "url_malformed",
            Refusal::Scheme => "url_scheme_not_allowed",
            Refusal::BlockedAddress(_) => "url_address_not_allowed",
            Refusal::Unresolvable => "url_unresolvable",
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Refusal::Malformed(why) => format!("url is not acceptable: {why}"),
            Refusal::Scheme => "url must be https".to_string(),
            Refusal::BlockedAddress(_) => {
                "url resolves to a private, loopback, link-local or reserved address".to_string()
            }
            Refusal::Unresolvable => "url host does not resolve".to_string(),
        }
    }
}

/// Name resolution, replaceable in tests.
#[async_trait::async_trait]
pub trait Resolve: Send + Sync + 'static {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<IpAddr>>;
}

pub struct SystemResolver;

#[async_trait::async_trait]
impl Resolve for SystemResolver {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<IpAddr>> {
        Ok(tokio::net::lookup_host((host, port))
            .await?
            .map(|a| a.ip())
            .collect())
    }
}

/// Origins (`scheme://host:port`) the operator lets the engine call over
/// plain http or on a private address.
#[derive(Clone, Default)]
pub struct Guard {
    allow_origins: Vec<String>,
    resolver: Option<Arc<dyn Resolve>>,
}

/// A URL that passed, and the address to connect to.
#[derive(Clone, Debug)]
pub struct Checked {
    pub url: Url,
    pub host: String,
    pub addr: SocketAddr,
}

impl Guard {
    pub fn new(allow_origins: &[String]) -> Self {
        Self {
            allow_origins: allow_origins
                .iter()
                .filter_map(|o| Url::parse(o).ok())
                .map(|u| u.origin().ascii_serialization())
                .collect(),
            resolver: None,
        }
    }

    pub fn with_resolver(mut self, resolver: Arc<dyn Resolve>) -> Self {
        self.resolver = Some(resolver);
        self
    }

    fn allowlisted(&self, url: &Url) -> bool {
        let origin = url.origin().ascii_serialization();
        self.allow_origins.contains(&origin)
    }

    /// Shape checks that need no network: run at registration and before
    /// every attempt.
    pub fn check_static(&self, raw: &str) -> Result<Url, Refusal> {
        if raw.len() > MAX_URL_BYTES {
            return Err(Refusal::Malformed("longer than 2048 bytes"));
        }
        let url = Url::parse(raw).map_err(|_| Refusal::Malformed("not an absolute URL"))?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Refusal::Malformed("credentials in the URL"));
        }
        if url.fragment().is_some() {
            return Err(Refusal::Malformed("fragment in the URL"));
        }
        let allowlisted = self.allowlisted(&url);
        match url.scheme() {
            "https" => {}
            "http" if allowlisted => {}
            _ => return Err(Refusal::Scheme),
        }
        match url.host() {
            None => return Err(Refusal::Malformed("no host")),
            Some(Host::Ipv4(ip)) if !allowlisted && is_blocked(IpAddr::V4(ip)) => {
                return Err(Refusal::BlockedAddress(IpAddr::V4(ip)));
            }
            Some(Host::Ipv6(ip)) if !allowlisted && is_blocked(IpAddr::V6(ip)) => {
                return Err(Refusal::BlockedAddress(IpAddr::V6(ip)));
            }
            _ => {}
        }
        Ok(url)
    }

    /// Full check for one attempt: static shape, then every resolved address.
    pub async fn check(&self, raw: &str) -> Result<Checked, Refusal> {
        let url = self.check_static(raw)?;
        let port = url
            .port_or_known_default()
            .ok_or(Refusal::Malformed("no port"))?;
        let allowlisted = self.allowlisted(&url);
        let (host, addrs) = match url.host() {
            Some(Host::Ipv4(ip)) => (ip.to_string(), vec![IpAddr::V4(ip)]),
            Some(Host::Ipv6(ip)) => (ip.to_string(), vec![IpAddr::V6(ip)]),
            Some(Host::Domain(name)) => {
                let resolved = match &self.resolver {
                    Some(r) => r.resolve(name, port).await,
                    None => SystemResolver.resolve(name, port).await,
                }
                .map_err(|_| Refusal::Unresolvable)?;
                (name.to_string(), resolved)
            }
            None => return Err(Refusal::Malformed("no host")),
        };
        let first = *addrs.first().ok_or(Refusal::Unresolvable)?;
        if !allowlisted {
            for addr in &addrs {
                if is_blocked(*addr) {
                    return Err(Refusal::BlockedAddress(*addr));
                }
            }
        }
        Ok(Checked {
            url,
            host,
            addr: SocketAddr::new(first, port),
        })
    }
}

fn v4_in(ip: Ipv4Addr, net: [u8; 4], prefix: u32) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    (u32::from(ip) & mask) == (u32::from(Ipv4Addr::from(net)) & mask)
}

const BLOCKED_V4: &[([u8; 4], u32)] = &[
    ([0, 0, 0, 0], 8),
    ([10, 0, 0, 0], 8),
    ([100, 64, 0, 0], 10),
    ([127, 0, 0, 0], 8),
    ([169, 254, 0, 0], 16),
    ([172, 16, 0, 0], 12),
    ([192, 0, 0, 0], 24),
    ([192, 0, 2, 0], 24),
    ([192, 168, 0, 0], 16),
    ([198, 18, 0, 0], 15),
    ([198, 51, 100, 0], 24),
    ([203, 0, 113, 0], 24),
    ([224, 0, 0, 0], 4),
    ([240, 0, 0, 0], 4),
    ([168, 63, 129, 16], 32),
];

fn v4_blocked(ip: Ipv4Addr) -> bool {
    BLOCKED_V4.iter().any(|(net, p)| v4_in(ip, *net, *p))
}

fn v6_in(ip: Ipv6Addr, net: Ipv6Addr, prefix: u32) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    };
    (u128::from(ip) & mask) == (u128::from(net) & mask)
}

/// Global unicast: the only IPv6 space an outbound call may reach.
const GLOBAL_UNICAST: (Ipv6Addr, u32) = (Ipv6Addr::new(0x2000, 0, 0, 0, 0, 0, 0, 0), 3);

/// Special-purpose ranges inside global unicast that are refused.
const BLOCKED_V6: &[(Ipv6Addr, u32)] = &[
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
    (Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
];

/// 6to4 (`2002::/16`) carries an IPv4 address in bits 16..48.
fn six_to_four(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    v6_in(ip, Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16)
        .then(|| Ipv4Addr::from((u128::from(ip) >> 80) as u32))
}

/// Allow-list: an IPv4-mapped address is judged as IPv4; anything else
/// must be global unicast outside the special ranges, and a 6to4 address
/// must also carry a public IPv4 address.
fn v6_blocked(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return v4_blocked(v4);
    }
    if !v6_in(ip, GLOBAL_UNICAST.0, GLOBAL_UNICAST.1) {
        return true;
    }
    if let Some(v4) = six_to_four(ip) {
        return v4_blocked(v4);
    }
    BLOCKED_V6.iter().any(|(net, p)| v6_in(ip, *net, *p))
}

pub fn is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4_blocked(v4),
        IpAddr::V6(v6) => v6_blocked(v6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocked(s: &str) -> bool {
        is_blocked(s.parse().unwrap())
    }

    #[test]
    fn every_listed_v4_range_is_blocked_at_both_ends() {
        for &(net, prefix) in BLOCKED_V4 {
            let lo = u32::from(Ipv4Addr::from(net));
            let hi = lo | (u32::MAX.checked_shr(prefix).unwrap_or(0));
            assert!(
                is_blocked(IpAddr::V4(lo.into())),
                "{net:?}/{prefix} low end"
            );
            assert!(
                is_blocked(IpAddr::V4(hi.into())),
                "{net:?}/{prefix} high end"
            );
        }
    }

    #[test]
    fn named_private_and_metadata_addresses_are_blocked() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.100.100.200",
            "0.0.0.0",
            "168.63.129.16",
            "::1",
            "::",
            "fd00:ec2::254",
            "fe80::1",
            "ff02::1",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::",
            "2001::1",
            "3fff::1",
            "fec0::1",
            "::2",
            "4000::1",
            "2001:db8::1",
            "172.16.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "fc00::1",
            "ff00::1",
            "100::1",
        ] {
            assert!(blocked(ip), "{ip} must be blocked");
        }
    }

    #[test]
    fn public_addresses_pass() {
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.0",
            "172.32.0.1",
            "11.0.0.1",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
            "2002:808:808::1",
            "2a00:1450::1",
        ] {
            assert!(!blocked(ip), "{ip} must pass");
        }
    }

    #[test]
    fn static_check_refuses_shapes_and_literals() {
        let g = Guard::new(&[]);
        assert_eq!(g.check_static("http://example.com/"), Err(Refusal::Scheme));
        assert_eq!(g.check_static("ftp://example.com/"), Err(Refusal::Scheme));
        assert!(matches!(
            g.check_static("https://u:p@example.com/"),
            Err(Refusal::Malformed(_))
        ));
        assert!(matches!(
            g.check_static("https://example.com/#x"),
            Err(Refusal::Malformed(_))
        ));
        assert!(matches!(
            g.check_static("https://127.0.0.1/"),
            Err(Refusal::BlockedAddress(_))
        ));
        assert!(matches!(
            g.check_static("https://[::1]/"),
            Err(Refusal::BlockedAddress(_))
        ));
        assert!(g.check_static("https://example.com/hook").is_ok());
    }

    #[test]
    fn allowlist_is_exact_origin() {
        let g = Guard::new(&["http://127.0.0.1:9400".to_string()]);
        assert!(g.check_static("http://127.0.0.1:9400/a2a").is_ok());
        assert_eq!(
            g.check_static("http://127.0.0.1:9401/"),
            Err(Refusal::Scheme)
        );
        assert!(matches!(
            g.check_static("https://127.0.0.1:9401/"),
            Err(Refusal::BlockedAddress(_))
        ));
    }
}
