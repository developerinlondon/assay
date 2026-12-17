//! URI encoding and canonicalization for SigV4.
//!
//! The rules come from the SigV4 specification, not from RFC 3986's
//! general percent-encoding sets: every byte except `A–Z a–z 0–9 - _ . ~`
//! is encoded as `%XX` with uppercase hex. A space is `%20` and `+` is
//! `%2B`; nothing ever becomes `+`.

use crate::SigV4Error;

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// How the request path becomes the canonical URI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathRules {
    /// S3: the path is already the URI-encoded object path. It is decoded
    /// and re-encoded once, so the canonical URI is the strict encoding
    /// of the object key. Dot segments and repeated slashes are part of
    /// the key and are never normalized.
    S3,
    /// Every other service: the URI-encoded path is encoded a second time
    /// (`%` becomes `%25`). `normalize` removes dot segments and empty
    /// segments first, as RFC 3986 §5.2.4 describes.
    Double { normalize: bool },
}

impl PathRules {
    /// `S3` for service `s3`, normalized double encoding otherwise.
    pub fn for_service(service: &str) -> Self {
        if service == "s3" {
            PathRules::S3
        } else {
            PathRules::Double { normalize: true }
        }
    }
}

pub(crate) fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~')
}

/// Percent-encode every byte outside the SigV4 unreserved set. With
/// `keep_slash`, `/` passes through unencoded (object key paths).
pub fn uri_encode(input: &[u8], keep_slash: bool) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for &b in input {
        if is_unreserved(b) || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(b >> 4) as usize] as char);
            out.push(HEX_UPPER[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// Encode an S3 object key for use as a URL path: `/` is kept, every
/// other reserved byte is percent-encoded.
pub fn encode_s3_key(key: &str) -> String {
    uri_encode(key.as_bytes(), true)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strict percent-decoding: `%` must be followed by two hex digits, and
/// `+` stays a literal plus.
pub(crate) fn percent_decode(input: &str) -> Result<Vec<u8>, SigV4Error> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = bytes.get(i + 1).copied().and_then(hex_val);
            let lo = bytes.get(i + 2).copied().and_then(hex_val);
            match (hi, lo) {
                (Some(h), Some(l)) => out.push((h << 4) | l),
                _ => return Err(SigV4Error::InvalidPercentEncoding),
            }
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// RFC 3986 §5.2.4 dot-segment removal, plus collapsing empty segments,
/// as the SigV4 canonical URI rules require for non-S3 services.
fn normalize_path(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            s => segments.push(s),
        }
    }
    let mut out = String::with_capacity(path.len() + 1);
    out.push('/');
    out.push_str(&segments.join("/"));
    let trailing = ["/", "/.", "/..", "/./", "/../"]
        .iter()
        .any(|t| path.ends_with(t));
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// The canonical URI for `path` (the path exactly as it appears in the
/// request line) under `rules`.
pub(crate) fn canonical_path(path: &str, rules: PathRules) -> Result<String, SigV4Error> {
    let path = if path.is_empty() { "/" } else { path };
    if !path.starts_with('/') {
        return Err(SigV4Error::InvalidUrl("path must start with '/'"));
    }
    match rules {
        PathRules::S3 => Ok(uri_encode(&percent_decode(path)?, true)),
        PathRules::Double { normalize } => {
            let path = if normalize {
                normalize_path(path)
            } else {
                path.to_string()
            };
            Ok(uri_encode(path.as_bytes(), true))
        }
    }
}

/// Decode a raw query string (`a=1&b=%2B`) into strictly re-encoded
/// `(name, value)` pairs. A bare `name` becomes `name=`; empty pieces
/// (`a=1&&b=2`) are dropped.
pub(crate) fn encoded_query_pairs(query: &str) -> Result<Vec<(String, String)>, SigV4Error> {
    let mut pairs = Vec::new();
    for piece in query.split('&').filter(|p| !p.is_empty()) {
        let (name, value) = piece.split_once('=').unwrap_or((piece, ""));
        pairs.push((
            uri_encode(&percent_decode(name)?, false),
            uri_encode(&percent_decode(value)?, false),
        ));
    }
    Ok(pairs)
}

/// Sort already-encoded pairs by name then value and join them.
pub(crate) fn canonical_query(pairs: &mut [(String, String)]) -> String {
    pairs.sort();
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(k);
        out.push('=');
        out.push_str(v);
    }
    out
}

/// A request URL split into the parts SigV4 needs.
#[derive(Debug)]
pub(crate) struct Target<'a> {
    /// `scheme://authority`, exactly as given.
    pub origin: &'a str,
    /// The `host` header value: lowercased host, port only if it is not
    /// the scheme's default.
    pub host: String,
    pub path: &'a str,
    pub query: &'a str,
}

fn host_header(authority: &str, default_port: &str) -> Result<String, SigV4Error> {
    let (host, port) = if authority.starts_with('[') {
        let close = authority
            .find(']')
            .ok_or(SigV4Error::InvalidUrl("unterminated IPv6 host"))?;
        match &authority[close + 1..] {
            "" => (&authority[..=close], None),
            rest => match rest.strip_prefix(':') {
                Some(port) => (&authority[..=close], Some(port)),
                None => return Err(SigV4Error::InvalidUrl("junk after IPv6 host")),
            },
        }
    } else {
        match authority.split_once(':') {
            Some((h, port)) => (h, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err(SigV4Error::InvalidUrl("missing host"));
    }
    let host = host.to_ascii_lowercase();
    match port {
        None => Ok(host),
        Some(p) if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) => {
            Err(SigV4Error::InvalidUrl("invalid port"))
        }
        Some(p) if p == default_port => Ok(host),
        Some(p) => Ok(format!("{host}:{p}")),
    }
}

/// Split `scheme://authority/path?query` without normalizing anything.
/// Only `http` and `https` are accepted; userinfo and fragments are
/// refused.
pub(crate) fn split_url(url: &str) -> Result<Target<'_>, SigV4Error> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or(SigV4Error::InvalidUrl("missing scheme"))?;
    let default_port = match scheme.to_ascii_lowercase().as_str() {
        "https" => "443",
        "http" => "80",
        _ => return Err(SigV4Error::InvalidUrl("scheme must be http or https")),
    };
    if url.contains('#') {
        return Err(SigV4Error::InvalidUrl("fragments are not allowed"));
    }
    let auth_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let after = &rest[auth_end..];
    if authority.is_empty() {
        return Err(SigV4Error::InvalidUrl("missing host"));
    }
    if authority.contains('@') {
        return Err(SigV4Error::InvalidUrl("userinfo is not allowed"));
    }
    if authority
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || !b.is_ascii())
    {
        return Err(SigV4Error::InvalidUrl("host has invalid characters"));
    }
    let host = host_header(authority, default_port)?;
    let (path, query) = after.split_once('?').unwrap_or((after, ""));
    if path.bytes().any(|b| b.is_ascii_control()) || query.bytes().any(|b| b.is_ascii_control()) {
        return Err(SigV4Error::InvalidUrl(
            "control characters in path or query",
        ));
    }
    Ok(Target {
        origin: &url[..scheme.len() + 3 + authority.len()],
        host,
        path,
        query,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plus_and_space_are_percent_encoded() {
        assert_eq!(uri_encode(b"a+b c", false), "a%2Bb%20c");
        assert_eq!(uri_encode(b"a/b", false), "a%2Fb");
        assert_eq!(uri_encode(b"a/b", true), "a/b");
        assert_eq!(uri_encode("ሴ".as_bytes(), false), "%E1%88%B4");
        assert_eq!(uri_encode(b"-_.~AZaz09", false), "-_.~AZaz09");
    }

    #[test]
    fn query_decode_keeps_plus_literal() {
        let mut pairs = encoded_query_pairs("b=a+b&a=%2B&c").unwrap();
        assert_eq!(canonical_query(&mut pairs), "a=%2B&b=a%2Bb&c=");
    }

    #[test]
    fn bad_percent_escapes_are_errors() {
        assert!(percent_decode("%").is_err());
        assert!(percent_decode("%4").is_err());
        assert!(percent_decode("%zz").is_err());
        assert_eq!(percent_decode("%2b%2B").unwrap(), b"++");
    }

    #[test]
    fn s3_path_is_single_encoded_and_not_normalized() {
        assert_eq!(
            canonical_path("/b/a%20b/../c//d", PathRules::S3).unwrap(),
            "/b/a%20b/../c//d"
        );
        assert_eq!(
            canonical_path("/b/a b'(", PathRules::S3).unwrap(),
            "/b/a%20b%27%28"
        );
    }

    #[test]
    fn other_services_double_encode() {
        let rules = PathRules::Double { normalize: true };
        assert_eq!(canonical_path("/a%3Db", rules).unwrap(), "/a%253Db");
        assert_eq!(canonical_path("//a/./b/../c/", rules).unwrap(), "/a/c/");
        assert_eq!(canonical_path("", rules).unwrap(), "/");
    }

    #[test]
    fn split_url_rejects_bad_input() {
        for bad in [
            "",
            "s3.example.com/key",
            "ftp://h/",
            "https:///x",
            "https://u:p@h/",
            "https://h/#f",
            "https://h:x/",
            "https://h:/",
            "https://h/\n",
        ] {
            assert!(split_url(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn split_url_host_header() {
        let t = split_url("https://S3.Example.com:443/b/k?x=1").unwrap();
        assert_eq!(t.host, "s3.example.com");
        assert_eq!(t.origin, "https://S3.Example.com:443");
        assert_eq!((t.path, t.query), ("/b/k", "x=1"));
        assert_eq!(split_url("http://h:9000").unwrap().host, "h:9000");
        assert_eq!(split_url("http://[::1]:9000/").unwrap().host, "[::1]:9000");
    }
}
