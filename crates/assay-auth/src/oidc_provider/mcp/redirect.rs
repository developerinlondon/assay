//! Redirect URI rules for dynamically registered public clients.

use url::{Host, Url};

const MAX_URI_LEN: usize = 2000;

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// A redirect URI a public client may register: `https` with a host, or
/// plain `http` on a loopback host (RFC 8252 §7.3). No fragment, no
/// userinfo.
pub fn validate_registered(raw: &str) -> Result<(), String> {
    if raw.len() > MAX_URI_LEN {
        return Err("redirect_uri too long".to_string());
    }
    let url = Url::parse(raw).map_err(|_| format!("redirect_uri {raw:?} is not a URL"))?;
    if url.fragment().is_some() {
        return Err("redirect_uri must not contain a fragment".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("redirect_uri must not contain userinfo".to_string());
    }
    match url.scheme() {
        "https" if url.host().is_some() => Ok(()),
        "http" if is_loopback_host(&url) => Ok(()),
        _ => Err(format!(
            "redirect_uri {raw:?} must be https or http on a loopback host"
        )),
    }
}

/// Exact string match, except that a loopback `http` URI matches on any
/// port: native clients bind an ephemeral port per run (RFC 8252 §7.3).
pub fn matches(registered: &str, presented: &str) -> bool {
    if registered == presented {
        return true;
    }
    let (Ok(r), Ok(p)) = (Url::parse(registered), Url::parse(presented)) else {
        return false;
    };
    r.scheme() == "http"
        && p.scheme() == "http"
        && is_loopback_host(&r)
        && r.host() == p.host()
        && r.path() == p.path()
        && r.query() == p.query()
        && r.fragment().is_none()
        && p.fragment().is_none()
        && p.username().is_empty()
        && p.password().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_accepts_https_and_loopback_http_only() {
        assert!(validate_registered("https://claude.ai/api/mcp/auth_callback").is_ok());
        assert!(validate_registered("http://127.0.0.1:33418/callback").is_ok());
        assert!(validate_registered("http://localhost/cb").is_ok());
        assert!(validate_registered("http://[::1]:9/cb").is_ok());
        assert!(validate_registered("http://example.com/cb").is_err());
        assert!(validate_registered("http://127.0.0.1.evil.example/cb").is_err());
        assert!(validate_registered("https://app.example/cb#frag").is_err());
        assert!(validate_registered("https://user:pw@app.example/cb").is_err());
        assert!(validate_registered("javascript:alert(1)").is_err());
        assert!(validate_registered("cursor://anysphere/cb").is_err());
    }

    #[test]
    fn loopback_matches_any_port_but_nothing_else_is_loose() {
        assert!(matches(
            "http://127.0.0.1/callback",
            "http://127.0.0.1:51234/callback"
        ));
        assert!(matches(
            "http://localhost:3000/callback",
            "http://localhost:4000/callback"
        ));
        assert!(!matches(
            "http://127.0.0.1/callback",
            "http://localhost:51234/callback"
        ));
        assert!(!matches(
            "http://127.0.0.1/callback",
            "http://127.0.0.1:1/other"
        ));
        assert!(!matches(
            "https://app.example/cb",
            "https://app.example:8443/cb"
        ));
        assert!(!matches(
            "https://app.example/cb",
            "https://app.example/cb/"
        ));
        assert!(!matches(
            "http://intranet.example/cb",
            "http://intranet.example:8080/cb"
        ));
    }
}
