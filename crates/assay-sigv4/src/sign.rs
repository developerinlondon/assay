use std::fmt;

use crate::SigV4Error;
use crate::encode::{
    PathRules, Target, canonical_path, canonical_query, encoded_query_pairs, split_url,
};
use crate::signer::{
    ALGORITHM, Payload, SigningParams, canonical_header_value, canonical_headers, credential_scope,
    header_block, signature,
};

/// A request to sign with an `Authorization` header.
#[derive(Clone, Copy)]
pub struct HeaderRequest<'a> {
    pub method: &'a str,
    pub url: &'a str,
    /// Headers the client will send and that the signature covers.
    pub headers: &'a [(&'a str, &'a str)],
    pub payload: Payload<'a>,
    /// Also send and sign `x-amz-content-sha256`, as S3 requires.
    pub content_sha256_header: bool,
}

impl fmt::Debug for HeaderRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, _)| (*k, "[redacted]"))
            .collect();
        f.debug_struct("HeaderRequest")
            .field("method", &self.method)
            .field("url", &crate::redact_url(self.url))
            .field("headers", &headers)
            .field("payload", &self.payload)
            .field("content_sha256_header", &self.content_sha256_header)
            .finish()
    }
}

/// The URL to send and the headers to send with it.
#[derive(Clone)]
pub struct SignedHeaders {
    /// The request URL in canonical form; send this one.
    pub url: String,
    /// Every signed header plus `authorization`.
    pub headers: Vec<(String, String)>,
}

impl fmt::Debug for SignedHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| match k.as_str() {
                "authorization" | "x-amz-security-token" => (k.as_str(), "[redacted]"),
                _ => (k.as_str(), v.as_str()),
            })
            .collect();
        f.debug_struct("SignedHeaders")
            .field("url", &crate::redact_url(&self.url))
            .field("headers", &headers)
            .finish()
    }
}

pub(crate) fn method_ok(method: &str) -> Result<String, SigV4Error> {
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(SigV4Error::InvalidScope("method"));
    }
    Ok(method.to_ascii_uppercase())
}

/// The path to put on the wire: for S3 the canonical form, so what is
/// sent is exactly what was signed.
pub(crate) fn wire_path(target: &Target<'_>, rules: PathRules, canonical: &str) -> String {
    match rules {
        PathRules::S3 => canonical.to_string(),
        PathRules::Double { .. } if target.path.is_empty() => "/".to_string(),
        PathRules::Double { .. } => target.path.to_string(),
    }
}

/// Sign `req` with an `Authorization` header.
pub fn sign_headers(
    params: &SigningParams<'_>,
    req: &HeaderRequest<'_>,
) -> Result<SignedHeaders, SigV4Error> {
    let scope = credential_scope(params)?;
    let method = method_ok(req.method)?;
    let target = split_url(req.url)?;
    let path = canonical_path(target.path, params.path_rules)?;
    let mut query = encoded_query_pairs(target.query)?;
    let query = canonical_query(&mut query);
    let payload_hash = req.payload.hash()?;

    let reserved = ["x-amz-date", "x-amz-security-token", "x-amz-content-sha256"];
    let mut map = canonical_headers(&target.host, req.headers, &reserved)?;
    map.insert("x-amz-date".into(), params.amz_date.into());
    if req.content_sha256_header {
        map.insert("x-amz-content-sha256".into(), payload_hash.clone());
    }
    if let Some(token) = &params.credentials.session_token {
        map.insert(
            "x-amz-security-token".into(),
            canonical_header_value(token.expose())?,
        );
    }
    let (block, signed) = header_block(&map);
    let canonical_request = format!("{method}\n{path}\n{query}\n{block}\n{signed}\n{payload_hash}");
    let sig = signature(params, &scope, &canonical_request);

    let authorization = format!(
        "{ALGORITHM} Credential={}/{scope}, SignedHeaders={signed}, Signature={sig}",
        params.credentials.access_key_id
    );
    let mut headers: Vec<(String, String)> = map.into_iter().collect();
    headers.push(("authorization".into(), authorization));

    let mut url = format!(
        "{}{}",
        target.origin,
        wire_path(&target, params.path_rules, &path)
    );
    if !query.is_empty() {
        url.push('?');
        url.push_str(&query);
    }
    Ok(SignedHeaders { url, headers })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Credentials, SigV4Error};

    fn req<'a>(headers: &'a [(&'a str, &'a str)], body: &'a [u8]) -> HeaderRequest<'a> {
        HeaderRequest {
            method: "PUT",
            url: "https://h/b/k?X-Amz-Credential=cred-secret",
            headers,
            payload: Payload::Bytes(body),
            content_sha256_header: true,
        }
    }

    #[test]
    fn request_debug_shows_lengths_not_contents() {
        let headers = [("x-custom", "header-secret")];
        let dbg = format!("{:?}", req(&headers, b"body-secret"));
        for leak in ["header-secret", "body-secret", "cred-secret"] {
            assert!(!dbg.contains(leak), "{leak} in {dbg}");
        }
        assert!(dbg.contains("len: 11"), "{dbg}");
    }

    #[test]
    fn session_token_is_a_canonical_header_value() {
        let sign_with = |token: &str| {
            let creds = Credentials::new("AK", "secret").with_session_token(token);
            let params = SigningParams::new(&creds, "us-east-1", "s3", "20261217T120000Z");
            sign_headers(&params, &req(&[], b"")).map(|s| {
                s.headers
                    .into_iter()
                    .find(|(k, _)| k == "x-amz-security-token")
                    .map(|(_, v)| v)
            })
        };
        assert_eq!(sign_with("  tok  en ").unwrap().as_deref(), Some("tok en"));
        assert_eq!(sign_with("tok\0en"), Err(SigV4Error::InvalidHeaderValue));
        assert_eq!(
            sign_with("tok\r\nx-injected: 1"),
            Ok(Some("tok x-injected: 1".into()))
        );
    }
}
