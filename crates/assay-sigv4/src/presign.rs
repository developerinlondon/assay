use std::fmt;

use crate::SigV4Error;
use crate::encode::{
    canonical_path, canonical_query, encode_s3_key, encoded_query_pairs, split_url, uri_encode,
};
use crate::sign::{method_ok, wire_path};
use crate::signer::{
    ALGORITHM, Payload, SigningParams, canonical_headers, credential_scope, header_block, signature,
};

/// The longest validity SigV4 allows: seven days.
pub const MAX_EXPIRES_SECS: u64 = 604_800;

const AUTH_PARAMS: [&str; 7] = [
    "x-amz-algorithm",
    "x-amz-credential",
    "x-amz-date",
    "x-amz-expires",
    "x-amz-signedheaders",
    "x-amz-signature",
    "x-amz-security-token",
];

const SECRET_PARAMS: [&str; 3] = [
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
];

/// A request to presign as a URL.
#[derive(Clone, Copy, Debug)]
pub struct PresignRequest<'a> {
    pub method: &'a str,
    /// Target URL. Any query it carries is kept and signed.
    pub url: &'a str,
    /// Extra query parameters, unencoded (`partNumber`, `uploadId`).
    pub query: &'a [(&'a str, &'a str)],
    /// Headers the client must send with exactly these values, such as
    /// `content-length`. `host` is always signed.
    pub headers: &'a [(&'a str, &'a str)],
    /// 1..=[`MAX_EXPIRES_SECS`].
    pub expires_secs: u64,
    pub payload: Payload<'a>,
}

/// A presigned URL. It is a bearer credential: `Debug` redacts the
/// signature, credential and session token, and there is no `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct PresignedUrl(String);

impl PresignedUrl {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Debug for PresignedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PresignedUrl")
            .field(&redact_url(&self.0))
            .finish()
    }
}

/// `url` with the values of `X-Amz-Signature`, `X-Amz-Credential` and
/// `X-Amz-Security-Token` replaced by `[redacted]`, for logs.
pub fn redact_url(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_string();
    };
    let pieces: Vec<String> = query
        .split('&')
        .map(|piece| {
            let name = piece.split_once('=').map_or(piece, |(n, _)| n);
            if SECRET_PARAMS.contains(&name.to_ascii_lowercase().as_str()) {
                format!("{name}=[redacted]")
            } else {
                piece.to_string()
            }
        })
        .collect();
    format!("{base}?{}", pieces.join("&"))
}

fn reject_auth_params(pairs: &[(String, String)]) -> Result<(), SigV4Error> {
    for (name, _) in pairs {
        let lower = name.to_ascii_lowercase();
        if AUTH_PARAMS.contains(&lower.as_str()) {
            return Err(SigV4Error::ReservedQueryParam(name.clone()));
        }
    }
    Ok(())
}

/// Presign `req` as a query-string URL.
pub fn presign(
    params: &SigningParams<'_>,
    req: &PresignRequest<'_>,
) -> Result<PresignedUrl, SigV4Error> {
    let scope = credential_scope(params)?;
    let method = method_ok(req.method)?;
    if !(1..=MAX_EXPIRES_SECS).contains(&req.expires_secs) {
        return Err(SigV4Error::InvalidExpiry {
            max: MAX_EXPIRES_SECS,
        });
    }
    let target = split_url(req.url)?;
    let path = canonical_path(target.path, params.path_rules)?;
    let payload_hash = req.payload.hash()?;

    let mut pairs = encoded_query_pairs(target.query)?;
    for (k, v) in req.query {
        pairs.push((
            uri_encode(k.as_bytes(), false),
            uri_encode(v.as_bytes(), false),
        ));
    }
    reject_auth_params(&pairs)?;

    let map = canonical_headers(
        &target.host,
        req.headers,
        &["x-amz-date", "x-amz-security-token"],
    )?;
    let (block, signed) = header_block(&map);

    let credential = format!("{}/{scope}", params.credentials.access_key_id);
    let mut auth = vec![
        ("X-Amz-Algorithm", ALGORITHM.to_string()),
        ("X-Amz-Credential", credential),
        ("X-Amz-Date", params.amz_date.to_string()),
        ("X-Amz-Expires", req.expires_secs.to_string()),
        ("X-Amz-SignedHeaders", signed.clone()),
    ];
    if let Some(token) = &params.credentials.session_token {
        auth.push(("X-Amz-Security-Token", token.expose().to_string()));
    }
    for (k, v) in auth {
        pairs.push((k.to_string(), uri_encode(v.as_bytes(), false)));
    }
    let query = canonical_query(&mut pairs);

    let canonical_request = format!("{method}\n{path}\n{query}\n{block}\n{signed}\n{payload_hash}");
    let sig = signature(params, &scope, &canonical_request);
    Ok(PresignedUrl(format!(
        "{}{}?{query}&X-Amz-Signature={sig}",
        target.origin,
        wire_path(&target, params.path_rules, &path)
    )))
}

fn bucket_ok(bucket: &str) -> bool {
    let b = bucket.as_bytes();
    (3..=63).contains(&b.len())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-')
        && b[0].is_ascii_alphanumeric()
        && b[b.len() - 1].is_ascii_alphanumeric()
}

/// A path-style object URL, `{endpoint}/{bucket}/{key}`, with the key
/// encoded once. `endpoint` is `scheme://host[:port]` with no path.
pub fn s3_path_style_url(endpoint: &str, bucket: &str, key: &str) -> Result<String, SigV4Error> {
    let target = split_url(endpoint)?;
    if !(target.path.is_empty() || target.path == "/") || !target.query.is_empty() {
        return Err(SigV4Error::InvalidUrl(
            "endpoint must not carry a path or query",
        ));
    }
    if !bucket_ok(bucket) {
        return Err(SigV4Error::InvalidBucket);
    }
    if key.is_empty() || key.len() > 1024 {
        return Err(SigV4Error::InvalidKey);
    }
    Ok(format!("{}/{bucket}/{}", target.origin, encode_s3_key(key)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Credentials;

    fn get<'a>(
        url: &'a str,
        query: &'a [(&'a str, &'a str)],
        expires_secs: u64,
    ) -> PresignRequest<'a> {
        PresignRequest {
            method: "GET",
            url,
            query,
            headers: &[],
            expires_secs,
            payload: Payload::Unsigned,
        }
    }

    fn aws_example_creds() -> Credentials {
        Credentials::new(
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        )
    }

    #[test]
    fn aws_s3_presigned_get_example_matches_byte_for_byte() {
        let creds = aws_example_creds();
        let params = SigningParams::new(&creds, "us-east-1", "s3", "20130524T000000Z");
        let url = presign(
            &params,
            &get(
                "https://examplebucket.s3.amazonaws.com/test.txt",
                &[],
                86_400,
            ),
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://examplebucket.s3.amazonaws.com/test.txt?X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }

    #[test]
    fn presigned_part_signs_content_length() {
        let creds = aws_example_creds();
        let params = SigningParams::new(&creds, "eu-central-1", "s3", "20261217T120000Z");
        let url = presign(
            &params,
            &PresignRequest {
                method: "PUT",
                url: "https://s3.example.com/bucket/o/a+b c",
                query: &[("partNumber", "3"), ("uploadId", "x+y/z=")],
                headers: &[("Content-Length", "5242880")],
                expires_secs: 900,
                payload: Payload::Unsigned,
            },
        )
        .unwrap();
        let s = url.as_str();
        assert!(
            s.starts_with("https://s3.example.com/bucket/o/a%2Bb%20c?"),
            "{s}"
        );
        assert!(
            s.contains("X-Amz-SignedHeaders=content-length%3Bhost"),
            "{s}"
        );
        assert!(s.contains("partNumber=3&uploadId=x%2By%2Fz%3D"), "{s}");
    }

    #[test]
    fn expiry_bounds() {
        let creds = aws_example_creds();
        let params = SigningParams::new(&creds, "us-east-1", "s3", "20130524T000000Z");
        for (secs, ok) in [
            (0, false),
            (1, true),
            (MAX_EXPIRES_SECS, true),
            (MAX_EXPIRES_SECS + 1, false),
        ] {
            let r = presign(&params, &get("https://h/b/k", &[], secs));
            assert_eq!(r.is_ok(), ok, "{secs}");
        }
    }

    #[test]
    fn caller_cannot_smuggle_auth_params() {
        let creds = aws_example_creds();
        let params = SigningParams::new(&creds, "us-east-1", "s3", "20130524T000000Z");
        for (url, query) in [
            ("https://h/b/k?X-Amz-Expires=9", &[][..]),
            ("https://h/b/k", &[("x-amz-signature", "f")][..]),
        ] {
            let r = presign(&params, &get(url, query, 60));
            assert!(matches!(r, Err(SigV4Error::ReservedQueryParam(_))), "{url}");
        }
    }

    #[test]
    fn redaction() {
        let creds = aws_example_creds().with_session_token("tok/en+secret");
        let params = SigningParams::new(&creds, "us-east-1", "s3", "20130524T000000Z");
        let url = presign(&params, &get("https://h/b/k", &[], 60)).unwrap();
        let sig = url
            .as_str()
            .rsplit_once("X-Amz-Signature=")
            .unwrap()
            .1
            .to_string();
        let dbg = format!("{url:?}");
        assert!(!dbg.contains(&sig), "{dbg}");
        assert!(!dbg.contains("AKIAIOSFODNN7EXAMPLE"), "{dbg}");
        assert!(!dbg.contains("tok%2Fen"), "{dbg}");
        assert!(dbg.contains("X-Amz-Signature=[redacted]"), "{dbg}");
    }

    #[test]
    fn path_style_urls() {
        assert_eq!(
            s3_path_style_url("https://s3.example.com/", "my-bucket", "a b/c+d").unwrap(),
            "https://s3.example.com/my-bucket/a%20b/c%2Bd"
        );
        assert_eq!(
            s3_path_style_url("https://h", "Bad", "k"),
            Err(SigV4Error::InvalidBucket)
        );
        assert_eq!(
            s3_path_style_url("https://h", "bucket", ""),
            Err(SigV4Error::InvalidKey)
        );
        assert!(s3_path_style_url("https://h/x", "bucket", "k").is_err());
    }
}
