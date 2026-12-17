use std::collections::BTreeMap;
use std::fmt;

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::SigV4Error;
use crate::encode::PathRules;

type HmacSha256 = Hmac<Sha256>;

pub(crate) const ALGORITHM: &str = "AWS4-HMAC-SHA256";
pub(crate) const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

/// A secret string: an access key secret or a session token.
#[derive(Clone)]
pub struct SecretKey(Zeroizing<String>);

impl SecretKey {
    pub fn new(secret: impl Into<String>) -> Self {
        SecretKey(Zeroizing::new(secret.into()))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl From<String> for SecretKey {
    fn from(s: String) -> Self {
        SecretKey::new(s)
    }
}

impl From<&str> for SecretKey {
    fn from(s: &str) -> Self {
        SecretKey::new(s)
    }
}

#[derive(Clone, Debug)]
pub struct Credentials {
    pub access_key_id: String,
    pub secret_access_key: SecretKey,
    /// STS session token; signed as `x-amz-security-token`.
    pub session_token: Option<SecretKey>,
}

impl Credentials {
    pub fn new(access_key_id: impl Into<String>, secret_access_key: impl Into<SecretKey>) -> Self {
        Credentials {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token: None,
        }
    }

    pub fn with_session_token(mut self, token: impl Into<SecretKey>) -> Self {
        self.session_token = Some(token.into());
        self
    }
}

/// Who signs, for which scope, at what time.
#[derive(Clone, Copy, Debug)]
pub struct SigningParams<'a> {
    pub credentials: &'a Credentials,
    pub region: &'a str,
    pub service: &'a str,
    /// `YYYYMMDDTHHMMSSZ`; see [`now_amz_date`].
    pub amz_date: &'a str,
    pub path_rules: PathRules,
}

impl<'a> SigningParams<'a> {
    /// Path rules follow the service: single encoding for `s3`,
    /// normalized double encoding for everything else.
    pub fn new(
        credentials: &'a Credentials,
        region: &'a str,
        service: &'a str,
        amz_date: &'a str,
    ) -> Self {
        SigningParams {
            credentials,
            region,
            service,
            amz_date,
            path_rules: PathRules::for_service(service),
        }
    }
}

/// What the signature says about the body.
#[derive(Clone, Copy)]
pub enum Payload<'a> {
    /// `UNSIGNED-PAYLOAD`: the body is not covered by the signature.
    Unsigned,
    /// Lowercase hex SHA-256 of the body, computed by the caller.
    Sha256Hex(&'a str),
    /// A body already in memory; it is hashed, not copied.
    Bytes(&'a [u8]),
}

impl fmt::Debug for Payload<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Payload::Unsigned => f.write_str("Unsigned"),
            Payload::Sha256Hex(h) => f.debug_tuple("Sha256Hex").field(h).finish(),
            Payload::Bytes(b) => f.debug_struct("Bytes").field("len", &b.len()).finish(),
        }
    }
}

impl Payload<'_> {
    pub(crate) fn hash(&self) -> Result<String, SigV4Error> {
        match self {
            Payload::Unsigned => Ok(UNSIGNED_PAYLOAD.to_string()),
            Payload::Sha256Hex(h) => {
                let ok = h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                if ok {
                    Ok((*h).to_string())
                } else {
                    Err(SigV4Error::InvalidPayloadHash)
                }
            }
            Payload::Bytes(body) => Ok(sha256_hex(body)),
        }
    }
}

/// The current UTC time as `YYYYMMDDTHHMMSSZ`.
pub fn now_amz_date() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn scope_part_ok(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Validate the params and return the credential scope
/// (`date/region/service/aws4_request`).
pub(crate) fn credential_scope(params: &SigningParams<'_>) -> Result<String, SigV4Error> {
    let d = params.amz_date.as_bytes();
    let date_ok = d.len() == 16
        && d[..8].iter().all(u8::is_ascii_digit)
        && d[8] == b'T'
        && d[9..15].iter().all(u8::is_ascii_digit)
        && d[15] == b'Z';
    if !date_ok {
        return Err(SigV4Error::InvalidDate);
    }
    if !scope_part_ok(params.region) {
        return Err(SigV4Error::InvalidScope("region"));
    }
    if !scope_part_ok(params.service) {
        return Err(SigV4Error::InvalidScope("service"));
    }
    let key_id = &params.credentials.access_key_id;
    if key_id.is_empty() || !key_id.bytes().all(|b| b.is_ascii_graphic() && b != b'/') {
        return Err(SigV4Error::InvalidScope("access key id"));
    }
    Ok(format!(
        "{}/{}/{}/aws4_request",
        &params.amz_date[..8],
        params.region,
        params.service
    ))
}

fn hmac(key: &[u8], msg: &[u8]) -> Zeroizing<[u8; 32]> {
    // HMAC accepts keys of any length, so this cannot fail.
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).unwrap_or_else(|_| unreachable!());
    mac.update(msg);
    Zeroizing::new(mac.finalize().into_bytes().into())
}

/// Hex signature of `canonical_request`. The intermediate keys are
/// zeroized when they drop.
pub(crate) fn signature(
    params: &SigningParams<'_>,
    scope: &str,
    canonical_request: &str,
) -> String {
    let string_to_sign = format!(
        "{ALGORITHM}\n{}\n{scope}\n{}",
        params.amz_date,
        sha256_hex(canonical_request.as_bytes())
    );
    let mut secret = Zeroizing::new(String::from("AWS4"));
    secret.push_str(params.credentials.secret_access_key.expose());
    let k_date = hmac(secret.as_bytes(), &params.amz_date.as_bytes()[..8]);
    let k_region = hmac(&*k_date, params.region.as_bytes());
    let k_service = hmac(&*k_region, params.service.as_bytes());
    let k_signing = hmac(&*k_service, b"aws4_request");
    hex(&*hmac(&*k_signing, string_to_sign.as_bytes()))
}

fn header_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Trim and collapse runs of whitespace (including folded lines) to one
/// space. Other control characters are refused.
pub(crate) fn canonical_header_value(value: &str) -> Result<String, SigV4Error> {
    if value
        .bytes()
        .any(|b| b.is_ascii_control() && !matches!(b, b'\t' | b'\r' | b'\n'))
    {
        return Err(SigV4Error::InvalidHeaderValue);
    }
    Ok(value.split_ascii_whitespace().collect::<Vec<_>>().join(" "))
}

/// Canonical headers: lowercase names, sorted; repeated names joined with
/// `,` in the order given. `host` comes from the URL unless the caller
/// sets it. Names in `reserved` may only be set by the signer.
pub(crate) fn canonical_headers(
    url_host: &str,
    caller: &[(&str, &str)],
    reserved: &[&str],
) -> Result<BTreeMap<String, String>, SigV4Error> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in caller {
        if !header_name_ok(name) {
            return Err(SigV4Error::InvalidHeaderName);
        }
        let name = name.to_ascii_lowercase();
        if name == "authorization" || reserved.contains(&name.as_str()) {
            return Err(SigV4Error::ReservedHeader(name));
        }
        let value = canonical_header_value(value)?;
        map.entry(name)
            .and_modify(|v| {
                v.push(',');
                v.push_str(&value);
            })
            .or_insert(value);
    }
    map.entry("host".into())
        .or_insert_with(|| url_host.to_string());
    Ok(map)
}

/// `(canonical header block, signed header list)`.
pub(crate) fn header_block(map: &BTreeMap<String, String>) -> (String, String) {
    let mut block = String::new();
    for (k, v) in map {
        block.push_str(k);
        block.push(':');
        block.push_str(v);
        block.push('\n');
    }
    let signed = map.keys().map(String::as_str).collect::<Vec<_>>().join(";");
    (block, signed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_key_matches_aws_published_example() {
        let secret = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
        let k_date = hmac(format!("AWS4{secret}").as_bytes(), b"20120215");
        let k_region = hmac(&*k_date, b"us-east-1");
        let k_service = hmac(&*k_region, b"iam");
        let k_signing = hmac(&*k_service, b"aws4_request");
        assert_eq!(
            hex(&*k_signing),
            "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d"
        );
    }

    #[test]
    fn secret_debug_is_redacted() {
        let creds =
            Credentials::new("AKID", "super-secret-value").with_session_token("token-value");
        let dbg = format!("{creds:?} {:?}", creds.secret_access_key);
        assert!(!dbg.contains("super-secret-value"), "{dbg}");
        assert!(!dbg.contains("token-value"), "{dbg}");
        assert!(dbg.contains("[redacted]"));
    }

    #[test]
    fn bad_dates_are_refused() {
        let creds = Credentials::new("AK", "s");
        for d in [
            "",
            "2015",
            "20150830T123600",
            "20150830X123600Z",
            "2015083aT123600Z",
            "20150830T123600Zx",
        ] {
            let p = SigningParams::new(&creds, "us-east-1", "s3", d);
            assert_eq!(credential_scope(&p), Err(SigV4Error::InvalidDate), "{d:?}");
        }
    }

    #[test]
    fn payload_hash_validation() {
        assert!(Payload::Sha256Hex("ABC").hash().is_err());
        assert!(Payload::Sha256Hex(&"A".repeat(64)).hash().is_err());
        assert_eq!(
            Payload::Sha256Hex(&"a".repeat(64)).hash().unwrap(),
            "a".repeat(64)
        );
        assert_eq!(Payload::Unsigned.hash().unwrap(), "UNSIGNED-PAYLOAD");
    }
}
