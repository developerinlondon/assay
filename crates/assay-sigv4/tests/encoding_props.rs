//! Property tests: encoding round-trips, canonical idempotence, no
//! panics on arbitrary input, and no secret in any `Debug` output.

use assay_sigv4::{
    Credentials, HeaderRequest, Payload, PresignRequest, SigningParams, presign, s3_path_style_url,
    sign_headers, uri_encode,
};
use proptest::prelude::*;

fn decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

fn creds() -> Credentials {
    Credentials::new("AKIDEXAMPLE", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY")
}

fn get(url: &str) -> PresignRequest<'_> {
    PresignRequest {
        method: "GET",
        url,
        query: &[],
        headers: &[],
        expires_secs: 300,
        payload: Payload::Unsigned,
    }
}

fn path_of(url: &str) -> &str {
    let rest = url.split_once("://").unwrap().1;
    let start = rest.find('/').unwrap();
    rest[start..].split('?').next().unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn encoding_uses_only_unreserved_and_uppercase_escapes(bytes in proptest::collection::vec(any::<u8>(), 0..64), keep_slash: bool) {
        let enc = uri_encode(&bytes, keep_slash);
        let b = enc.as_bytes();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'%' => {
                    prop_assert!(i + 2 < b.len());
                    prop_assert!(b[i + 1..i + 3].iter().all(|c| c.is_ascii_digit() || (b'A'..=b'F').contains(c)));
                    i += 3;
                }
                b'/' => { prop_assert!(keep_slash); i += 1; }
                c => { prop_assert!(c.is_ascii_alphanumeric() || b"-_.~".contains(&c), "{}", c as char); i += 1; }
            }
        }
        prop_assert_eq!(decode(&enc), bytes);
    }

    #[test]
    fn any_s3_key_round_trips_through_presign(key in "\\PC{1,80}") {
        let c = creds();
        let params = SigningParams::new(&c, "eu-central-1", "s3", "20261217T120000Z");
        let url = s3_path_style_url("https://s3.example.com", "bucket", &key).unwrap();
        let signed = presign(&params, &get(&url)).unwrap();
        let path = path_of(signed.as_str());
        prop_assert_eq!(decode(path), format!("/bucket/{key}").into_bytes());
        let again = presign(&params, &get(&format!("https://s3.example.com{path}"))).unwrap();
        prop_assert_eq!(again.as_str(), signed.as_str());
    }

    #[test]
    fn query_values_survive_and_never_use_plus(name in "[a-zA-Z]{1,8}", value in "\\PC{0,40}") {
        prop_assume!(!name.to_ascii_lowercase().starts_with("x-amz-"));
        let c = creds();
        let params = SigningParams::new(&c, "us-east-1", "s3", "20261217T120000Z");
        let query = [(name.as_str(), value.as_str())];
        let signed = presign(&params, &PresignRequest { query: &query, ..get("https://h/b/k") }).unwrap();
        let qs = signed.as_str().split_once('?').unwrap().1;
        prop_assert!(!qs.contains('+') && !qs.contains(' '));
        let found = qs.split('&').any(|p| {
            let (k, v) = p.split_once('=').unwrap();
            decode(k) == name.as_bytes() && decode(v) == value.as_bytes()
        });
        prop_assert!(found, "{} not in {}", value, qs);
    }

    #[test]
    fn arbitrary_input_never_panics(
        method in "\\PC{0,8}",
        url in "\\PC{0,60}",
        region in "\\PC{0,12}",
        date in "\\PC{0,18}",
        hname in "\\PC{0,12}",
        hvalue in "\\PC{0,24}",
        hash in "\\PC{0,70}",
        qk in "\\PC{0,8}",
        expires in any::<u64>(),
    ) {
        let c = creds().with_session_token("tok");
        let params = SigningParams::new(&c, &region, "s3", &date);
        let headers = [(hname.as_str(), hvalue.as_str())];
        let query = [(qk.as_str(), "v")];
        let _ = presign(&params, &PresignRequest {
            method: &method, url: &url, query: &query, headers: &headers,
            expires_secs: expires, payload: Payload::Sha256Hex(&hash),
        });
        let _ = sign_headers(&params, &HeaderRequest {
            method: &method, url: &url, headers: &headers,
            payload: Payload::Bytes(hash.as_bytes()), content_sha256_header: true,
        });
        let full = format!("https://s3.example.com/b/{url}");
        let _ = presign(&SigningParams::new(&c, "us-east-1", "execute-api", "20261217T120000Z"), &get(&full));
    }

    #[test]
    fn no_secret_in_debug_output(secret in "[!-~]{12,40}", token in "[!-~]{12,40}") {
        let c = Credentials::new("AKIDEXAMPLE", secret.as_str()).with_session_token(token.as_str());
        let params = SigningParams::new(&c, "us-east-1", "s3", "20261217T120000Z");
        let url = presign(&params, &get("https://h/b/k")).unwrap();
        let hdrs = sign_headers(&params, &HeaderRequest {
            method: "PUT", url: "https://h/b/k?x=1", headers: &[],
            payload: Payload::Unsigned, content_sha256_header: true,
        }).unwrap();
        let sig_q = url.as_str().rsplit_once("X-Amz-Signature=").unwrap().1.to_string();
        let auth = &hdrs.headers.iter().find(|(k, _)| k == "authorization").unwrap().1;
        let sig_h = auth.rsplit_once("Signature=").unwrap().1.to_string();
        let dbg = format!("{c:?} {params:?} {url:?} {hdrs:?}");
        for needle in [&secret, &token, &uri_encode(token.as_bytes(), false), &sig_q, &sig_h] {
            prop_assert!(!dbg.contains(needle.as_str()), "{} leaked", needle);
        }
    }
}
