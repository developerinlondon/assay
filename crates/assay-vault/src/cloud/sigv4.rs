//! AWS Signature Version 4 header signing for the vault's cloud calls
//! (KMS, STS, IAM, S3 audit). A thin adapter over `assay-sigv4`.

use std::fmt;

pub use assay_sigv4::SigV4Error;
use assay_sigv4::{Credentials, HeaderRequest, Payload, SigningParams, sign_headers};

/// One signed request — all the fields the caller needs to construct an
/// `http::Request` against the target service.
#[derive(Clone)]
#[non_exhaustive]
pub struct SignedRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    /// A copy of the request body. Only the deprecated [`sign`] fills
    /// it; [`try_sign`] leaves it empty, so send the body you passed in.
    #[deprecated(since = "0.6.6", note = "send the body you passed to `try_sign`")]
    pub body: Vec<u8>,
}

impl fmt::Debug for SignedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| match k.as_str() {
                "authorization" | "x-amz-security-token" => (k.as_str(), "[redacted]"),
                _ => (k.as_str(), v.as_str()),
            })
            .collect();
        #[allow(deprecated)]
        let body_len = self.body.len();
        f.debug_struct("SignedRequest")
            .field("url", &assay_sigv4::redact_url(&self.url))
            .field("method", &self.method)
            .field("headers", &headers)
            .field("body_len", &body_len)
            .finish()
    }
}

/// Inputs to [`sign`].
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct SigV4Input<'a> {
    /// IAM access key ID.
    pub access_key_id: &'a str,
    /// IAM secret access key.
    pub secret_access_key: &'a str,
    /// Optional STS session token (for assumed roles).
    pub session_token: Option<&'a str>,
    pub region: &'a str,
    pub service: &'a str,
    pub method: &'a str,
    /// e.g. "https://kms.us-east-1.amazonaws.com/"
    pub url: &'a str,
    /// Caller-supplied headers; `host`, `x-amz-date` and
    /// `x-amz-content-sha256` are added by the signer.
    pub headers: &'a [(&'a str, &'a str)],
    /// Hashed for `x-amz-content-sha256`; the caller sends it.
    pub body: &'a [u8],
    /// UTC timestamp formatted as `YYYYMMDDTHHMMSSZ`. Caller passes
    /// it explicitly so tests can pin it; production callers use
    /// [`now_amz_date`].
    pub amz_date: &'a str,
}

impl fmt::Debug for SigV4Input<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigV4Input")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"[redacted]")
            .field("session_token", &self.session_token.map(|_| "[redacted]"))
            .field("region", &self.region)
            .field("service", &self.service)
            .field("method", &self.method)
            .field("url", &self.url)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// Build a `YYYYMMDDTHHMMSSZ` AMZ-date string for the current time.
pub fn now_amz_date() -> String {
    assay_sigv4::now_amz_date()
}

/// Sign a request; the result carries the URL and the headers to send.
/// Malformed input (URL, date, region, service, header) is an error.
pub fn try_sign(input: SigV4Input<'_>) -> Result<SignedRequest, SigV4Error> {
    let mut creds = Credentials::new(input.access_key_id, input.secret_access_key);
    if let Some(token) = input.session_token {
        creds = creds.with_session_token(token);
    }
    let params = SigningParams::new(&creds, input.region, input.service, input.amz_date);
    let signed = sign_headers(
        &params,
        &HeaderRequest {
            method: input.method,
            url: input.url,
            headers: input.headers,
            payload: Payload::Bytes(input.body),
            content_sha256_header: true,
        },
    )?;
    #[allow(deprecated)]
    Ok(SignedRequest {
        url: signed.url,
        method: input.method.to_string(),
        headers: signed.headers,
        body: Vec::new(),
    })
}

/// Sign a request and return the URL, headers and a copy of the body.
///
/// # Panics
///
/// On malformed input, as this function always has: a URL that does not
/// parse or has no host, or a date shorter than `YYYYMMDD`. It now also
/// panics on anything else [`try_sign`] rejects, such as a region or
/// service with characters outside `[A-Za-z0-9_-]`.
#[deprecated(
    since = "0.6.6",
    note = "use `try_sign`, which returns an error instead of panicking"
)]
pub fn sign(input: SigV4Input<'_>) -> SignedRequest {
    let mut signed = try_sign(input).unwrap_or_else(|e| panic!("sigv4: {e}"));
    #[allow(deprecated)]
    {
        signed.body = input.body.to_vec();
    }
    signed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authorization(signed: &SignedRequest) -> &str {
        signed
            .headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str())
            .unwrap()
    }

    /// Deterministic self-test — same inputs produce same signature
    /// twice, and the credential scope is well-formed.
    #[test]
    fn signature_is_deterministic() {
        let inputs = SigV4Input {
            access_key_id: "AKIDEXAMPLE",
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            session_token: None,
            region: "us-east-1",
            service: "iam",
            method: "GET",
            url: "https://iam.amazonaws.com/?Action=ListUsers&Version=2010-05-08",
            headers: &[],
            body: b"",
            amz_date: "20150830T123600Z",
        };
        let a = try_sign(inputs).unwrap();
        let b = try_sign(inputs).unwrap();
        let auth_a = authorization(&a);
        let auth_b = authorization(&b);
        assert_eq!(auth_a, auth_b);
        assert!(auth_a.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request"
        ));
    }

    #[test]
    fn body_hash_round_trips() {
        let signed = try_sign(SigV4Input {
            access_key_id: "AK",
            secret_access_key: "secret",
            session_token: None,
            region: "us-east-1",
            service: "s3",
            method: "PUT",
            url: "https://bucket.s3.us-east-1.amazonaws.com/key",
            headers: &[],
            body: b"hello",
            amz_date: "20240101T000000Z",
        })
        .unwrap();
        let body_hash = signed
            .headers
            .iter()
            .find(|(k, _)| k == "x-amz-content-sha256")
            .map(|(_, v)| v.as_str())
            .unwrap();
        // SHA-256("hello")
        assert_eq!(
            body_hash,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn session_token_included_in_signed_headers() {
        let signed = try_sign(SigV4Input {
            access_key_id: "AK",
            secret_access_key: "secret",
            session_token: Some("session-token-value"),
            region: "us-east-1",
            service: "kms",
            method: "POST",
            url: "https://kms.us-east-1.amazonaws.com/",
            headers: &[("content-type", "application/x-amz-json-1.1")],
            body: b"{}",
            amz_date: "20240101T000000Z",
        })
        .unwrap();
        assert!(
            signed
                .headers
                .iter()
                .any(|(k, v)| k == "x-amz-security-token" && v == "session-token-value")
        );
        // SignedHeaders must include x-amz-security-token alphabetically.
        assert!(authorization(&signed).contains(
            "SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
        ));
    }

    /// Output of the previous in-crate signer for the request shapes the
    /// vault sends (KMS, STS with a session token, IAM, S3 audit PUT).
    /// The switch to `assay-sigv4` must reproduce it header for header.
    #[test]
    fn matches_previous_signer_output() {
        type Case<'a> = (
            &'a str,
            Option<&'a str>,
            &'a str,
            &'a str,
            &'a [(&'a str, &'a str)],
            &'a [u8],
            &'a str,
        );
        let cases: [Case<'_>; 4] = [
            (
                "kms",
                None,
                "https://kms.eu-west-1.amazonaws.com/",
                "eu-west-1",
                &[
                    ("content-type", "application/x-amz-json-1.1"),
                    ("x-amz-target", "TrentService.Decrypt"),
                ],
                b"{\"CiphertextBlob\":\"AAAA\"}",
                "7390b10a00cb94e4aa3fb858d67e5e8e74c03b595c98642e7399d7e1ee4c5ae0",
            ),
            (
                "sts",
                Some("FwoGZXIvYXdzEXAMPLE+/=="),
                "https://sts.us-east-1.amazonaws.com/",
                "us-east-1",
                &[("content-type", "application/x-www-form-urlencoded")],
                b"Action=AssumeRole&Version=2011-06-15",
                "c85bc9447b243d891395a9818ce9026da3a0d27ad4895bf68f4e84945ebacecd",
            ),
            (
                "iam",
                None,
                "https://iam.amazonaws.com/",
                "us-east-1",
                &[("content-type", "application/x-www-form-urlencoded")],
                b"Action=CreateAccessKey&UserName=u",
                "df4ebbc13d89560dd82738e38101464f9c7a5e0facba5b47e0a21aff2f0b44b6",
            ),
            (
                "s3",
                None,
                "https://audit-bucket.s3.eu-central-1.amazonaws.com/vault/audit/1734400000000-kv.read.json",
                "eu-central-1",
                &[("content-type", "application/json")],
                b"{\"event\":\"kv.read\"}",
                "efeb62521275017dea60a5ed40006580aaf20419756e266f81a1f45f2e7a30fa",
            ),
        ];
        for (service, token, url, region, headers, body, signature) in cases {
            let signed = try_sign(SigV4Input {
                access_key_id: "AKIDEXAMPLE",
                secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
                session_token: token,
                region,
                service,
                method: if service == "s3" { "PUT" } else { "POST" },
                url,
                headers,
                body,
                amz_date: "20261217T101500Z",
            })
            .unwrap();
            assert_eq!(signed.url, url, "{service}");
            let names: Vec<&str> = signed.headers.iter().map(|(k, _)| k.as_str()).collect();
            let mut want: Vec<&str> = headers.iter().map(|(k, _)| *k).collect();
            want.extend(["host", "x-amz-content-sha256", "x-amz-date"]);
            if token.is_some() {
                want.push("x-amz-security-token");
            }
            want.sort();
            want.push("authorization");
            assert_eq!(names, want, "{service}");
            assert!(
                authorization(&signed).ends_with(&format!("Signature={signature}")),
                "{service}"
            );
        }
    }

    #[test]
    fn bad_input_is_an_error_not_a_panic() {
        let input = SigV4Input {
            access_key_id: "AK",
            secret_access_key: "secret",
            session_token: None,
            region: "us-east-1",
            service: "kms",
            method: "POST",
            url: "not a url",
            headers: &[],
            body: b"",
            amz_date: "2024",
        };
        assert!(try_sign(input).is_err());
        assert!(
            try_sign(SigV4Input {
                url: "https://kms.us-east-1.amazonaws.com/",
                ..input
            })
            .is_err()
        );
    }

    #[test]
    fn debug_redacts_secrets() {
        let input = SigV4Input {
            access_key_id: "AK",
            secret_access_key: "very-secret-key",
            session_token: Some("very-secret-token"),
            region: "us-east-1",
            service: "kms",
            method: "POST",
            url: "https://kms.us-east-1.amazonaws.com/",
            headers: &[],
            body: b"",
            amz_date: "20240101T000000Z",
        };
        let signed = try_sign(input).unwrap();
        let sig = authorization(&signed)
            .rsplit_once("Signature=")
            .unwrap()
            .1
            .to_string();
        let dbg = format!("{input:?} {signed:?}");
        assert!(!dbg.contains("very-secret"), "{dbg}");
        assert!(!dbg.contains(&sig), "{dbg}");
    }

    #[test]
    #[allow(deprecated)]
    fn deprecated_sign_keeps_the_old_contract() {
        let input = SigV4Input {
            access_key_id: "AK",
            secret_access_key: "secret",
            session_token: None,
            region: "us-east-1",
            service: "s3",
            method: "PUT",
            url: "https://bucket.s3.us-east-1.amazonaws.com/key",
            headers: &[],
            body: b"hello",
            amz_date: "20240101T000000Z",
        };
        let old = sign(input);
        let new = try_sign(input).unwrap();
        assert_eq!(old.body, b"hello");
        assert!(new.body.is_empty());
        assert_eq!(old.headers, new.headers);
        assert_eq!(old.url, new.url);
        let bad_url = std::panic::catch_unwind(|| {
            sign(SigV4Input {
                url: "not a url",
                ..input
            })
        });
        assert!(bad_url.is_err(), "a bad URL still panics, as before");
    }
}
