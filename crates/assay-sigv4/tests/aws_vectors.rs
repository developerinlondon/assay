//! The AWS SigV4 test suite, run in header and query-string form.

use std::fs;
use std::path::{Path, PathBuf};

use assay_sigv4::{
    Credentials, HeaderRequest, PathRules, Payload, PresignRequest, SigningParams, presign,
    sign_headers,
};

/// Its request is already percent-encoded, yet the expected canonical
/// URI encodes it only once. Every other non-S3 case, and the services
/// themselves, encode the path twice (see `double-url-encode`), so this
/// fixture contradicts the rest of the suite.
const SKIP: &[&str] = &["get-space-normalized"];

struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn suite_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/aws-sig-v4-test-suite")
}

fn parse_request(raw: &[u8]) -> Request {
    let split = raw.windows(2).position(|w| w == b"\n\n");
    let (head, body) = match split {
        Some(i) => (&raw[..i], raw[i + 2..].to_vec()),
        None => (raw, Vec::new()),
    };
    let head = String::from_utf8(head.to_vec()).expect("utf-8 request head");
    let mut lines = head.lines();
    let first = lines.next().expect("request line");
    let (method, rest) = first.split_once(' ').expect("method");
    let target = rest.strip_suffix(" HTTP/1.1").expect("http version");
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if line.starts_with(' ') || line.starts_with('\t') {
            let last = headers.last_mut().expect("continuation after a header");
            last.1.push('\n');
            last.1.push_str(line);
        } else if let Some((k, v)) = line.split_once(':') {
            headers.push((k.to_string(), v.to_string()));
        }
    }
    Request {
        method: method.to_string(),
        target: target.to_string(),
        headers,
        body,
    }
}

fn read(dir: &Path, file: &str) -> String {
    fs::read_to_string(dir.join(file)).unwrap_or_else(|e| panic!("{}/{file}: {e}", dir.display()))
}

struct Case {
    name: String,
    req: Request,
    creds: Credentials,
    region: String,
    service: String,
    amz_date: String,
    normalize: bool,
    sign_body: bool,
    expires: u64,
}

fn load_case(dir: &Path) -> Case {
    let ctx: serde_json::Value =
        serde_json::from_str(&read(dir, "context.json")).expect("context.json");
    let c = &ctx["credentials"];
    let mut creds = Credentials::new(
        c["access_key_id"].as_str().expect("access_key_id"),
        c["secret_access_key"].as_str().expect("secret_access_key"),
    );
    let omit_token = ctx["omit_session_token"].as_bool().unwrap_or(false);
    if let (Some(token), false) = (c["token"].as_str(), omit_token) {
        creds = creds.with_session_token(token);
    }
    let ts = ctx["timestamp"].as_str().expect("timestamp");
    Case {
        name: dir.file_name().unwrap().to_string_lossy().into_owned(),
        req: parse_request(&fs::read(dir.join("request.txt")).expect("request.txt")),
        creds,
        region: ctx["region"].as_str().expect("region").into(),
        service: ctx["service"].as_str().expect("service").into(),
        amz_date: ts.replace(['-', ':'], ""),
        normalize: ctx["normalize"].as_bool().expect("normalize"),
        sign_body: ctx["sign_body"].as_bool().unwrap_or(true),
        expires: ctx["expiration_in_seconds"].as_u64().expect("expiration"),
    }
}

fn case_url(req: &Request) -> String {
    let host = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.as_str())
        .expect("host header");
    format!("https://{host}{}", req.target)
}

fn signed_headers_of(req: &Request) -> Vec<(&str, &str)> {
    req.headers
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("x-amz-date"))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect()
}

fn params_for(case: &Case) -> SigningParams<'_> {
    let mut params = SigningParams::new(&case.creds, &case.region, &case.service, &case.amz_date);
    params.path_rules = PathRules::Double {
        normalize: case.normalize,
    };
    params
}

fn header_signature(case: &Case) -> Result<String, String> {
    let params = params_for(case);
    let url = case_url(&case.req);
    let headers = signed_headers_of(&case.req);
    let signed = sign_headers(
        &params,
        &HeaderRequest {
            method: &case.req.method,
            url: &url,
            headers: &headers,
            payload: Payload::Bytes(&case.req.body),
            content_sha256_header: case.sign_body,
        },
    )
    .map_err(|e| e.to_string())?;
    let auth = signed
        .headers
        .iter()
        .find(|(k, _)| k == "authorization")
        .map(|(_, v)| v.clone())
        .ok_or("no authorization header")?;
    Ok(auth
        .rsplit_once("Signature=")
        .ok_or("no signature")?
        .1
        .to_string())
}

fn query_signature(case: &Case) -> Result<String, String> {
    let params = params_for(case);
    let url = case_url(&case.req);
    let headers = signed_headers_of(&case.req);
    let presigned = presign(
        &params,
        &PresignRequest {
            method: &case.req.method,
            url: &url,
            query: &[],
            headers: &headers,
            expires_secs: case.expires,
            payload: Payload::Bytes(&case.req.body),
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(presigned
        .as_str()
        .rsplit_once("X-Amz-Signature=")
        .ok_or("no signature")?
        .1
        .to_string())
}

#[test]
fn aws_sigv4_suite_header_and_query() {
    let mut dirs: Vec<PathBuf> = fs::read_dir(suite_dir())
        .expect("suite dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.join("context.json").exists())
        .collect();
    dirs.sort();
    let mut failures = Vec::new();
    let mut checked = 0;
    for dir in &dirs {
        let case = load_case(dir);
        if SKIP.contains(&case.name.as_str()) {
            continue;
        }
        for (form, got, file) in [
            ("header", header_signature(&case), "header-signature.txt"),
            ("query", query_signature(&case), "query-signature.txt"),
        ] {
            let want = read(dir, file).trim().to_string();
            checked += 1;
            if got.as_deref() != Ok(want.as_str()) {
                failures.push(format!("{} [{form}]: got {got:?}, want {want}", case.name));
            }
        }
    }
    assert_eq!(checked, 74, "every case but the skipped one, in both forms");
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn non_s3_paths_are_double_encoded() {
    let dir = suite_dir().join("double-url-encode");
    let req = parse_request(&fs::read(dir.join("request.txt")).unwrap());
    let creds = Credentials::new("AKIDEXAMPLE", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY");
    let params = SigningParams::new(&creds, "us-east-2", "lambda", "20210511T154045Z");
    let url = case_url(&req);
    let headers = signed_headers_of(&req);
    let signed = sign_headers(
        &params,
        &HeaderRequest {
            method: &req.method,
            url: &url,
            headers: &headers,
            payload: Payload::Bytes(&req.body),
            content_sha256_header: false,
        },
    )
    .unwrap();
    let want = read(&dir, "header-signed-request.txt");
    let want_auth = want
        .lines()
        .find_map(|l| l.strip_prefix("Authorization:"))
        .unwrap()
        .trim();
    let got_auth = &signed
        .headers
        .iter()
        .find(|(k, _)| k == "authorization")
        .unwrap()
        .1;
    assert_eq!(got_auth, want_auth);
    assert_eq!(signed.url, url, "the wire path is sent as given");
}
