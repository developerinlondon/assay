//! Who the caller is, network-wise: the socket peer, or the address a
//! trusted proxy put in a configured header.

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::HeaderMap;
use axum::http::request::Parts;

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

/// `header` is believed only from a peer inside `trusted_proxies`.
#[derive(Clone, Debug, Default)]
pub struct ClientIpConfig {
    pub header: Option<String>,
    pub trusted_proxies: Vec<String>,
}

impl ClientIpConfig {
    /// The caller's address; `None` when the server records no peer.
    pub fn resolve(&self, headers: &HeaderMap, peer: &PeerIp) -> Option<IpAddr> {
        let peer_ip = peer.0.map(|ip| ip.to_canonical());
        let trusted_peer =
            peer_ip.is_some_and(|p| self.trusted_proxies.iter().any(|c| cidr_contains(c, p)));
        let from_header = self
            .header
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
        from_header.or(peer_ip)
    }

    /// Rate-limit key for the caller. IPv6 is keyed by its /64, the unit one
    /// host can usually rotate within.
    pub fn key(&self, headers: &HeaderMap, peer: &PeerIp) -> String {
        rate_key(self.resolve(headers, peer))
    }
}

pub fn rate_key(ip: Option<IpAddr>) -> String {
    match ip {
        Some(IpAddr::V6(v6)) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        Some(ip) => ip.to_string(),
        None => "unknown".to_string(),
    }
}

/// An address that names one client on the internet. Loopback, private,
/// link-local and unique-local addresses are what a proxy in front of the
/// server looks like, so they never identify the client.
pub fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let shared = cidr_contains("100.64.0.0/10", IpAddr::V4(v4));
            !(shared
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast())
        }
        IpAddr::V6(v6) => {
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local())
        }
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

pub(crate) fn cidr_contains(cidr: &str, ip: IpAddr) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxies_and_private_ranges_are_not_public() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.9",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["198.51.100.7", "2001:db8::1", "::ffff:198.51.100.7"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }
}
