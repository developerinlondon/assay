//! S3 implementation of [`ObjectStore`]: path-style requests signed with
//! `assay-sigv4`, client URLs presigned against `public_endpoint`. Bodies
//! are streamed, never buffered, except the small XML documents S3 answers
//! with and the probe's canary objects.

use std::time::Duration;

use assay_sigv4::{
    Credentials, HeaderRequest, Payload, PresignRequest, SigningParams, now_amz_date, presign,
    s3_path_style_url, sign_headers,
};
use futures_util::StreamExt;

use super::object_store::*;
use super::xml;

#[derive(Clone, Debug)]
pub struct S3Config {
    /// `scheme://host[:port]` the engine calls.
    pub endpoint: String,
    /// Host signed into client URLs; empty means `endpoint`.
    pub public_endpoint: String,
    pub region: String,
    pub bucket: String,
    pub credentials: Credentials,
}

pub struct S3Store {
    cfg: S3Config,
    http: reqwest::Client,
}

const CONTENT_TYPE: &str = "application/octet-stream";
const DISPOSITION: &str = "attachment";

impl S3Store {
    pub fn new(cfg: S3Config) -> anyhow::Result<Self> {
        s3_path_style_url(&cfg.endpoint, &cfg.bucket, "k")
            .map_err(|e| anyhow::anyhow!("files s3 endpoint/bucket: {e}"))?;
        if !cfg.public_endpoint.is_empty() {
            s3_path_style_url(&cfg.public_endpoint, &cfg.bucket, "k")
                .map_err(|e| anyhow::anyhow!("files s3 public_endpoint: {e}"))?;
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self { cfg, http })
    }

    fn public_endpoint(&self) -> &str {
        if self.cfg.public_endpoint.is_empty() {
            &self.cfg.endpoint
        } else {
            &self.cfg.public_endpoint
        }
    }

    fn object_url(&self, endpoint: &str, key: &str) -> StoreResult<String> {
        s3_path_style_url(endpoint, &self.cfg.bucket, key)
            .map_err(|_| StoreError::new(StoreErrorKind::Definitive, "invalid_key", 0))
    }

    fn bucket_url(&self) -> String {
        format!(
            "{}/{}",
            self.cfg.endpoint.trim_end_matches('/'),
            self.cfg.bucket
        )
    }

    fn presign_url(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        ttl_secs: u64,
    ) -> StoreResult<Signed> {
        let url = self.object_url(self.public_endpoint(), key)?;
        let date = now_amz_date();
        let params = SigningParams::new(&self.cfg.credentials, &self.cfg.region, "s3", &date);
        let signed = presign(
            &params,
            &PresignRequest {
                method,
                url: &url,
                query,
                headers,
                expires_secs: ttl_secs,
                payload: Payload::Unsigned,
            },
        )
        .map_err(|_| StoreError::new(StoreErrorKind::Definitive, "presign", 0))?;
        Ok(Signed {
            url: signed.into_string(),
            expires_at: crate::ids::now_secs() + ttl_secs as f64,
        })
    }

    async fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> StoreResult<reqwest::Response> {
        let date = now_amz_date();
        let params = SigningParams::new(&self.cfg.credentials, &self.cfg.region, "s3", &date);
        let payload = match &body {
            Some(b) => Payload::Bytes(b),
            None => Payload::Bytes(&[]),
        };
        let signed = sign_headers(
            &params,
            &HeaderRequest {
                method,
                url,
                headers,
                payload,
                content_sha256_header: true,
            },
        )
        .map_err(|_| StoreError::new(StoreErrorKind::Definitive, "sign", 0))?;
        let m = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| StoreError::new(StoreErrorKind::Definitive, "method", 0))?;
        let mut rb = self.http.request(m, &signed.url);
        for (k, v) in &signed.headers {
            if k != "host" {
                rb = rb.header(k.as_str(), v.as_str());
            }
        }
        if let Some(b) = body {
            rb = rb.body(b);
        }
        let resp = rb.send().await.map_err(|e| {
            let code = if e.is_timeout() { "timeout" } else { "io" };
            StoreError::transient(code)
        })?;
        if resp.status().is_success() || resp.status().as_u16() == 206 {
            return Ok(resp);
        }
        Err(error_from(resp).await)
    }

    async fn send_xml(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> StoreResult<String> {
        let resp = self.send(method, url, headers, body).await?;
        let text = resp.text().await.map_err(|_| StoreError::transient("io"))?;
        // CompleteMultipartUpload can answer 200 with an error document.
        if let Some(code) = xml::error_code(&text) {
            return Err(StoreError::classify(500, &code));
        }
        Ok(text)
    }
}

async fn error_from(resp: reqwest::Response) -> StoreError {
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    let code = xml::error_code(&body).unwrap_or_else(|| format!("http_{status}"));
    StoreError::classify(status, &code)
}

fn q(url: &str, pairs: &[(&str, &str)]) -> String {
    let mut s = url.to_string();
    for (i, (k, v)) in pairs.iter().enumerate() {
        s.push(if i == 0 { '?' } else { '&' });
        s.push_str(&assay_sigv4::uri_encode(k.as_bytes(), false));
        s.push('=');
        s.push_str(&assay_sigv4::uri_encode(v.as_bytes(), false));
    }
    s
}

#[async_trait::async_trait]
impl ObjectStore for S3Store {
    async fn create_multipart(&self, key: &str) -> StoreResult<String> {
        let url = q(
            &self.object_url(&self.cfg.endpoint, key)?,
            &[("uploads", "")],
        );
        let text = self
            .send_xml(
                "POST",
                &url,
                &[
                    ("content-type", CONTENT_TYPE),
                    ("content-disposition", DISPOSITION),
                ],
                None,
            )
            .await?;
        xml::tag(&text, "UploadId").ok_or_else(|| StoreError::transient("no_upload_id"))
    }

    fn presign_part(
        &self,
        key: &str,
        upload_id: &str,
        number: u32,
        size: u64,
        ttl_secs: u64,
    ) -> StoreResult<Signed> {
        let n = number.to_string();
        let len = size.to_string();
        self.presign_url(
            "PUT",
            key,
            &[("partNumber", &n), ("uploadId", upload_id)],
            &[("content-length", &len)],
            ttl_secs,
        )
    }

    async fn list_parts(&self, key: &str, upload_id: &str) -> StoreResult<Vec<StoredPart>> {
        let base = self.object_url(&self.cfg.endpoint, key)?;
        let mut parts = Vec::new();
        let mut marker = String::new();
        loop {
            let mut pairs = vec![("uploadId", upload_id)];
            if !marker.is_empty() {
                pairs.push(("part-number-marker", &marker));
            }
            let text = self.send_xml("GET", &q(&base, &pairs), &[], None).await?;
            for p in xml::blocks(&text, "Part") {
                parts.push(StoredPart {
                    number: xml::tag(p, "PartNumber")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0),
                    size: xml::tag(p, "Size")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0),
                    etag: xml::tag(p, "ETag").unwrap_or_default(),
                });
            }
            match (
                xml::tag(&text, "IsTruncated").as_deref(),
                xml::tag(&text, "NextPartNumberMarker"),
            ) {
                (Some("true"), Some(next)) if next != marker => marker = next,
                _ => return Ok(parts),
            }
        }
    }

    async fn complete(&self, key: &str, upload_id: &str, parts: &[StoredPart]) -> StoreResult<()> {
        let url = q(
            &self.object_url(&self.cfg.endpoint, key)?,
            &[("uploadId", upload_id)],
        );
        let mut body = String::from("<CompleteMultipartUpload>");
        for p in parts {
            body.push_str(&format!(
                "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                p.number,
                xml::escape(&p.etag)
            ));
        }
        body.push_str("</CompleteMultipartUpload>");
        self.send_xml(
            "POST",
            &url,
            &[("content-type", "application/xml")],
            Some(body.into_bytes()),
        )
        .await
        .map(|_| ())
    }

    async fn abort(&self, key: &str, upload_id: &str) -> StoreResult<()> {
        let url = q(
            &self.object_url(&self.cfg.endpoint, key)?,
            &[("uploadId", upload_id)],
        );
        self.send("DELETE", &url, &[], None).await.map(|_| ())
    }

    async fn head(&self, key: &str) -> StoreResult<ObjectHead> {
        let url = self.object_url(&self.cfg.endpoint, key)?;
        let resp = self.send("HEAD", &url, &[], None).await?;
        let size = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| StoreError::transient("no_length"))?;
        Ok(ObjectHead { size })
    }

    async fn get_stream(&self, key: &str, from: u64) -> StoreResult<ByteStream> {
        let url = self.object_url(&self.cfg.endpoint, key)?;
        let range = format!("bytes={from}-");
        let headers: Vec<(&str, &str)> = if from > 0 {
            vec![("range", range.as_str())]
        } else {
            Vec::new()
        };
        let resp = self.send("GET", &url, &headers, None).await?;
        if from > 0 && resp.status().as_u16() != 206 {
            // A store that ignores Range would restart from byte 0.
            return Err(StoreError::transient("range_ignored"));
        }
        Ok(Box::pin(
            resp.bytes_stream()
                .map(|r| r.map_err(|_| StoreError::transient("read"))),
        ))
    }

    fn presign_get(
        &self,
        key: &str,
        ttl_secs: u64,
        overrides: Option<&GetOverrides>,
    ) -> StoreResult<Signed> {
        let query: Vec<(&str, &str)> = match overrides {
            Some(o) => vec![
                (
                    "response-content-disposition",
                    o.content_disposition.as_str(),
                ),
                ("response-content-type", o.content_type.as_str()),
            ],
            None => Vec::new(),
        };
        self.presign_url("GET", key, &query, &[], ttl_secs)
    }

    async fn put_small(&self, key: &str, body: Vec<u8>) -> StoreResult<()> {
        let url = self.object_url(&self.cfg.endpoint, key)?;
        self.send(
            "PUT",
            &url,
            &[
                ("content-type", CONTENT_TYPE),
                ("content-disposition", DISPOSITION),
            ],
            Some(body),
        )
        .await
        .map(|_| ())
    }

    async fn delete(&self, key: &str) -> StoreResult<()> {
        let url = self.object_url(&self.cfg.endpoint, key)?;
        self.send("DELETE", &url, &[], None).await.map(|_| ())
    }

    async fn list_objects(&self, prefix: &str) -> StoreResult<Vec<ListedObject>> {
        let base = self.bucket_url();
        let mut out = Vec::new();
        let mut token = String::new();
        loop {
            let mut pairs = vec![("list-type", "2"), ("prefix", prefix)];
            if !token.is_empty() {
                pairs.push(("continuation-token", &token));
            }
            let text = self.send_xml("GET", &q(&base, &pairs), &[], None).await?;
            for c in xml::blocks(&text, "Contents") {
                out.push(ListedObject {
                    key: xml::tag(c, "Key").unwrap_or_default(),
                    size: xml::tag(c, "Size")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0),
                    last_modified: xml::tag(c, "LastModified")
                        .and_then(|v| xml::timestamp(&v))
                        .unwrap_or(0.0),
                });
            }
            match xml::tag(&text, "NextContinuationToken") {
                Some(next) if xml::tag(&text, "IsTruncated").as_deref() == Some("true") => {
                    token = next
                }
                _ => return Ok(out),
            }
        }
    }

    async fn list_multipart(&self, prefix: &str) -> StoreResult<Vec<ListedUpload>> {
        let base = self.bucket_url();
        let mut out = Vec::new();
        let (mut key_marker, mut id_marker) = (String::new(), String::new());
        loop {
            let mut pairs = vec![("uploads", ""), ("prefix", prefix)];
            if !key_marker.is_empty() {
                pairs.push(("key-marker", &key_marker));
                pairs.push(("upload-id-marker", &id_marker));
            }
            let text = self.send_xml("GET", &q(&base, &pairs), &[], None).await?;
            for u in xml::blocks(&text, "Upload") {
                out.push(ListedUpload {
                    key: xml::tag(u, "Key").unwrap_or_default(),
                    upload_id: xml::tag(u, "UploadId").unwrap_or_default(),
                    initiated: xml::tag(u, "Initiated")
                        .and_then(|v| xml::timestamp(&v))
                        .unwrap_or(0.0),
                });
            }
            let truncated = xml::tag(&text, "IsTruncated").as_deref() == Some("true");
            let next = (
                xml::tag(&text, "NextKeyMarker").unwrap_or_default(),
                xml::tag(&text, "NextUploadIdMarker").unwrap_or_default(),
            );
            if !truncated || next.0.is_empty() || next == (key_marker.clone(), id_marker.clone()) {
                return Ok(out);
            }
            (key_marker, id_marker) = next;
        }
    }

    async fn get_versioning(&self) -> StoreResult<Versioning> {
        let url = q(&self.bucket_url(), &[("versioning", "")]);
        match self.send_xml("GET", &url, &[], None).await {
            Ok(text) => Ok(match xml::tag(&text, "Status").as_deref() {
                Some("Enabled") => Versioning::Enabled,
                Some("Suspended") => Versioning::Suspended,
                _ => Versioning::Off,
            }),
            Err(e) if e.code == "AccessDenied" => Ok(Versioning::Unknown),
            Err(e) => Err(e),
        }
    }

    async fn probe_put(&self, url: &str, body: Vec<u8>) -> StoreResult<u16> {
        let resp = self
            .http
            .put(url)
            .body(body)
            .send()
            .await
            .map_err(|_| StoreError::transient("io"))?;
        let status = resp.status().as_u16();
        if status >= 500 {
            return Err(StoreError::classify(status, "probe"));
        }
        Ok(status)
    }

    async fn probe_get(&self, url: &str) -> StoreResult<(u16, Option<String>, Option<String>)> {
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|_| StoreError::transient("io"))?;
        let status = resp.status().as_u16();
        if status >= 500 {
            return Err(StoreError::classify(status, "probe"));
        }
        let h = |n: reqwest::header::HeaderName| {
            resp.headers()
                .get(n)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        Ok((
            status,
            h(reqwest::header::CONTENT_TYPE),
            h(reqwest::header::CONTENT_DISPOSITION),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_urls_sign_their_length_and_get_urls_carry_both_overrides() {
        let s = S3Store::new(S3Config {
            endpoint: "https://s3.example.com".into(),
            public_endpoint: String::new(),
            region: "eu-central-1".into(),
            bucket: "agentid-files".into(),
            credentials: Credentials::new("AKID", "secret"),
        })
        .unwrap();
        let part = s.presign_part("p/o/k", "up1", 3, 6, 900).unwrap();
        assert!(
            part.url
                .contains("X-Amz-SignedHeaders=content-length%3Bhost"),
            "{}",
            part.url
        );
        assert!(part.url.contains("partNumber=3") && part.url.contains("uploadId=up1"));
        let o = GetOverrides {
            content_type: "video/mp4".into(),
            content_disposition: "attachment".into(),
        };
        let get = s.presign_get("p/o/k", 300, Some(&o)).unwrap();
        assert!(get.url.contains("response-content-type=video%2Fmp4"));
        assert!(get.url.contains("response-content-disposition=attachment"));
        assert!(get.url.contains("X-Amz-Expires=300"));
    }

    #[tokio::test]
    async fn a_ranged_read_answered_with_200_is_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut c, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = c.read(&mut buf).await;
                let _ = c
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nwhole",
                    )
                    .await;
            }
        });
        let s = S3Store::new(S3Config {
            endpoint: format!("http://127.0.0.1:{port}"),
            public_endpoint: String::new(),
            region: "us-east-1".into(),
            bucket: "agentid-files".into(),
            credentials: Credentials::new("AKID", "secret"),
        })
        .unwrap();
        assert!(
            s.get_stream("p/o/k", 0).await.is_ok(),
            "a full read may answer 200"
        );
        let err = s
            .get_stream("p/o/k", 3)
            .await
            .err()
            .expect("a ranged read needs 206");
        assert!(err.is_transient(), "{err}");
    }
}
