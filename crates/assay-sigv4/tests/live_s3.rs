//! Round-trips against a real S3-compatible store, `#[ignore]`d by
//! default: run with `--ignored`. Each test skips, and says so, unless
//! its environment is set; `ASSAY_SIGV4_REQUIRE_LIVE=1` turns that skip
//! into a failure.
//!
//! `ASSAY_SIGV4_{MINIO,E2}_{ENDPOINT,REGION,BUCKET,ACCESS_KEY_ID,SECRET_ACCESS_KEY}`,
//! plus an optional `_PREFIX` for the object keys (default `_probe/assay-sigv4`)
//! and `_CREATE_BUCKET=1` for a throwaway store with no bucket yet.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use assay_sigv4::{
    Credentials, HeaderRequest, Payload, PresignRequest, SigningParams, now_amz_date, presign,
    redact_url, s3_path_style_url, sign_headers,
};
use reqwest::{Client, Method, StatusCode};

struct Store {
    endpoint: String,
    region: String,
    bucket: String,
    prefix: String,
    create_bucket: bool,
    creds: Credentials,
}

fn store_from_env(name: &str) -> Option<Store> {
    let var = |k: &str| {
        std::env::var(format!("ASSAY_SIGV4_{name}_{k}"))
            .ok()
            .filter(|v| !v.is_empty())
    };
    let store = Store {
        endpoint: var("ENDPOINT")?,
        region: var("REGION")?,
        bucket: var("BUCKET")?,
        prefix: var("PREFIX").unwrap_or_else(|| "_probe/assay-sigv4".into()),
        create_bucket: var("CREATE_BUCKET").as_deref() == Some("1"),
        creds: Credentials::new(var("ACCESS_KEY_ID")?, var("SECRET_ACCESS_KEY")?),
    };
    Some(store)
}

impl Store {
    fn url(&self, key: &str) -> String {
        s3_path_style_url(&self.endpoint, &self.bucket, key).unwrap()
    }

    fn presign(
        &self,
        method: &str,
        url: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
    ) -> String {
        let date = now_amz_date();
        let params = SigningParams::new(&self.creds, &self.region, "s3", &date);
        let req = PresignRequest {
            method,
            url,
            query,
            headers,
            expires_secs: 300,
            payload: Payload::Unsigned,
        };
        presign(&params, &req).unwrap().into_string()
    }

    async fn signed(
        &self,
        client: &Client,
        method: &str,
        url: &str,
        body: &[u8],
    ) -> (StatusCode, String) {
        let date = now_amz_date();
        let params = SigningParams::new(&self.creds, &self.region, "s3", &date);
        let req = HeaderRequest {
            method,
            url,
            headers: &[],
            payload: Payload::Bytes(body),
            content_sha256_header: true,
        };
        let signed = sign_headers(&params, &req).unwrap();
        let mut rb = client.request(Method::from_bytes(method.as_bytes()).unwrap(), &signed.url);
        for (k, v) in &signed.headers {
            rb = rb.header(k, v);
        }
        let resp = rb
            .body(body.to_vec())
            .send()
            .await
            .unwrap_or_else(|e| panic!("{method} {}: {}", redact_url(url), e.without_url()));
        (resp.status(), resp.text().await.unwrap_or_default())
    }
}

async fn send(
    client: &Client,
    method: Method,
    url: &str,
    body: Option<Vec<u8>>,
) -> reqwest::Response {
    let mut rb = client.request(method, url);
    if let Some(b) = body {
        rb = rb.body(b);
    }
    rb.send()
        .await
        .unwrap_or_else(|e| panic!("{}: {}", redact_url(url), e.without_url()))
}

fn body_of(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn xml_field<'a>(xml: &'a str, tag: &str) -> &'a str {
    let open = format!("<{tag}>");
    let start = xml
        .find(&open)
        .unwrap_or_else(|| panic!("no <{tag}> in {xml}"))
        + open.len();
    let end = xml[start..].find(&format!("</{tag}>")).unwrap() + start;
    &xml[start..end]
}

async fn put_get_round_trip(store: &Store, client: &Client, key: &str) {
    let url = store.url(key);
    let body = body_of(1500, 7);
    let len = body.len().to_string();
    let put = store.presign("PUT", &url, &[], &[("content-length", &len)]);

    let wrong = send(client, Method::PUT, &put, Some(body_of(1501, 7))).await;
    assert_eq!(
        wrong.status(),
        StatusCode::FORBIDDEN,
        "a length other than the signed one must be refused"
    );
    let ok = send(client, Method::PUT, &put, Some(body.clone())).await;
    assert!(ok.status().is_success(), "presigned PUT: {}", ok.status());

    let get = store.presign("GET", &url, &[], &[]);
    let got = send(client, Method::GET, &get, None).await;
    assert!(got.status().is_success(), "presigned GET: {}", got.status());
    assert_eq!(got.bytes().await.unwrap().as_ref(), body.as_slice());

    let (head, sig) = get.rsplit_once("X-Amz-Signature=").unwrap();
    let flipped = if sig.starts_with('0') { "1" } else { "0" };
    let tampered = format!("{head}X-Amz-Signature={flipped}{}", &sig[1..]);
    let bad = send(client, Method::GET, &tampered, None).await;
    assert_eq!(
        bad.status(),
        StatusCode::FORBIDDEN,
        "a tampered signature must be refused"
    );
}

async fn multipart_round_trip(store: &Store, client: &Client, key: &str) {
    let url = store.url(key);
    let (status, xml) = store
        .signed(client, "POST", &format!("{url}?uploads"), b"")
        .await;
    assert!(status.is_success(), "CreateMultipartUpload: {status} {xml}");
    let upload_id = xml_field(&xml, "UploadId").to_string();

    let part = body_of(64 * 1024 + 3, 11);
    let len = part.len().to_string();
    let query = [("partNumber", "1"), ("uploadId", upload_id.as_str())];
    let put = store.presign("PUT", &url, &query, &[("content-length", &len)]);
    let short = send(client, Method::PUT, &put, Some(part[1..].to_vec())).await;
    assert_eq!(
        short.status(),
        StatusCode::FORBIDDEN,
        "UploadPart with the wrong length must be refused"
    );
    let resp = send(client, Method::PUT, &put, Some(part.clone())).await;
    assert!(
        resp.status().is_success(),
        "presigned UploadPart: {}",
        resp.status()
    );
    let etag = resp.headers()["etag"].to_str().unwrap().to_string();

    let complete = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{etag}</ETag></Part></CompleteMultipartUpload>"
    );
    let done_url = format!(
        "{url}?uploadId={}",
        assay_sigv4::uri_encode(upload_id.as_bytes(), false)
    );
    let (status, xml) = store
        .signed(client, "POST", &done_url, complete.as_bytes())
        .await;
    assert!(
        status.is_success() && !xml.contains("<Error>"),
        "CompleteMultipartUpload: {status} {xml}"
    );

    let get = store.presign("GET", &url, &[], &[]);
    let got = send(client, Method::GET, &get, None).await;
    assert!(
        got.status().is_success(),
        "GET after complete: {}",
        got.status()
    );
    assert_eq!(got.bytes().await.unwrap().as_ref(), part.as_slice());
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// Delete this run's objects, and any left under the probe prefix by
/// runs that started more than an hour ago and died before cleaning up.
async fn sweep(store: &Store, client: &Client, run: u128) -> Vec<String> {
    let prefix = format!("{}/", store.prefix.trim_end_matches('/'));
    let list_url = format!(
        "{}/{}?list-type=2&prefix={}",
        store.endpoint.trim_end_matches('/'),
        store.bucket,
        assay_sigv4::uri_encode(prefix.as_bytes(), false)
    );
    let (status, xml) = store.signed(client, "GET", &list_url, b"").await;
    if !status.is_success() {
        return vec![format!("ListObjectsV2: {status} {xml}")];
    }
    let stale_before = now_nanos().saturating_sub(3_600 * 1_000_000_000);
    let mut errors = Vec::new();
    for chunk in xml.split("<Key>").skip(1) {
        let key = xml_unescape(chunk.split("</Key>").next().unwrap_or_default());
        let Some(started) = key[prefix.len()..]
            .split('/')
            .next()
            .and_then(|r| r.parse::<u128>().ok())
        else {
            continue;
        };
        if started == run || started < stale_before {
            let (status, body) = store.signed(client, "DELETE", &store.url(&key), b"").await;
            if !status.is_success() {
                errors.push(format!("DELETE {key}: {status} {body}"));
            }
        }
    }
    errors
}

async fn round_trip(name: &str) {
    let Some(store) = store_from_env(name) else {
        assert!(
            std::env::var("ASSAY_SIGV4_REQUIRE_LIVE").as_deref() != Ok("1"),
            "ASSAY_SIGV4_REQUIRE_LIVE=1 but ASSAY_SIGV4_{name}_* is not set"
        );
        eprintln!("skipping: ASSAY_SIGV4_{name}_* is not set");
        return;
    };
    let store = Arc::new(store);
    let client = Client::new();
    if store.create_bucket {
        let bucket_url = format!("{}/{}", store.endpoint.trim_end_matches('/'), store.bucket);
        let (status, body) = store.signed(&client, "PUT", &bucket_url, b"").await;
        assert!(
            status.is_success() || body.contains("BucketAlreadyOwnedByYou"),
            "CreateBucket: {status} {body}"
        );
    }
    let run = now_nanos();
    let base = format!("{}/{run}", store.prefix.trim_end_matches('/'));
    let single = format!("{base}/odd key+plus%pct~ü€(1).bin");
    let multi = format!("{base}/multi part=.bin");

    let (s, c) = (store.clone(), client.clone());
    let outcome = tokio::spawn(async move {
        put_get_round_trip(&s, &c, &single).await;
        multipart_round_trip(&s, &c, &multi).await;
    })
    .await;
    let cleanup = sweep(&store, &client, run).await;
    if let Err(e) = outcome {
        std::panic::resume_unwind(e.into_panic());
    }
    assert!(cleanup.is_empty(), "cleanup failed: {cleanup:?}");
}

#[tokio::test]
#[ignore = "needs a live S3 store; run with --ignored"]
async fn minio_round_trip() {
    round_trip("MINIO").await;
}

#[tokio::test]
#[ignore = "needs a live S3 store; run with --ignored"]
async fn e2_round_trip() {
    round_trip("E2").await;
}
