//! File upload and download: `POST /blobs`, `GET /blobs/{id}`. Bytes live
//! in the database; downloads are served as inert attachments so an
//! uploaded HTML file never runs on the engine's origin.

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use data_encoding::{BASE64, HEXLOWER};
use serde::Deserialize;

use super::endpoints::Req;
use super::error::{ApiError, api_error, api_error_code, internal};
use super::flatten;
use crate::blobs;
use crate::parts::hex_sha256;
use crate::store::Blob;

#[derive(Debug, Default, Deserialize)]
pub struct UploadQuery {
    filename: Option<String>,
}

pub(super) async fn upload(req: Req, Query(query): Query<UploadQuery>, body: Body) -> Response {
    flatten(upload_inner(&req, query, body).await)
}

fn too_large(max: usize) -> Box<Response> {
    api_error(
        ApiError::PayloadTooLarge,
        &format!("a file is at most {max} bytes"),
    )
}

/// Authenticate from the headers, refuse a declared oversize body, wait for
/// an upload slot, and only then read at most `max_file_bytes`.
async fn read_upload(req: &Req, body: Body) -> Result<Bytes, Box<Response>> {
    let max = req.ctx.limits.max_file_bytes;
    let declared = req
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max as u64) {
        return Err(too_large(max));
    }
    let limits = &req.ctx.limits;
    let _slot =
        match tokio::time::timeout(limits.upload_slot_wait, req.ctx.upload_gate.acquire()).await {
            Ok(Ok(slot)) => slot,
            Ok(Err(_)) => return Err(api_error(ApiError::Internal, "upload gate closed")),
            Err(_) => return Err(busy(limits.upload_slot_wait.as_secs().max(1))),
        };
    match tokio::time::timeout(limits.upload_read_timeout, axum::body::to_bytes(body, max)).await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(_)) => Err(too_large(max)),
        Err(_) => Err(api_error_code(
            ApiError::BadRequest,
            "upload_timed_out",
            "upload timed out",
        )),
    }
}

/// A caller's one upload in progress; released when dropped.
struct OneUpload {
    set: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    did: String,
}

impl OneUpload {
    fn claim(ctx: &crate::types::MailCtx, did: &str) -> Option<Self> {
        let mut set = ctx.uploading.lock().unwrap_or_else(|e| e.into_inner());
        set.insert(did.to_string()).then(|| Self {
            set: ctx.uploading.clone(),
            did: did.to_string(),
        })
    }
}

impl Drop for OneUpload {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.did);
    }
}

/// Every upload slot is taken; the client should come back later.
fn busy(retry_after: u64) -> Box<Response> {
    let mut r = (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "error": "uploads_busy",
            "error_description": "every upload slot is in use; retry later",
        })),
    )
        .into_response();
    if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
        r.headers_mut().insert(header::RETRY_AFTER, v);
    }
    Box::new(r)
}

async fn upload_inner(
    req: &Req,
    query: UploadQuery,
    body: Body,
) -> Result<Response, Box<Response>> {
    let caller = req.caller().await?;
    let _one = OneUpload::claim(&req.ctx, &caller.did).ok_or_else(|| {
        api_error_code(
            ApiError::TooManyRequests,
            "upload_in_progress",
            "this caller already has an upload in progress",
        )
    })?;
    let body = read_upload(req, body).await?;
    let headers = &req.headers;
    let ctx = &req.ctx;
    if let Some(claimed) = headers
        .get("x-content-sha256")
        .and_then(|v| v.to_str().ok())
        && !claimed.trim().eq_ignore_ascii_case(&hex_sha256(&body))
    {
        return Err(api_error_code(
            ApiError::Unprocessable,
            "digest_mismatch",
            "X-Content-SHA256 does not match the uploaded bytes",
        ));
    }
    let media_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    match blobs::store(ctx, &caller, &body, media_type, query.filename)
        .await
        .map_err(|e| internal("store blob", &e))?
    {
        blobs::Stored::Created(b) => {
            Ok((StatusCode::CREATED, Json(blobs::view(ctx, &b))).into_response())
        }
        blobs::Stored::Existing(b) => Ok(Json(blobs::view(ctx, &b)).into_response()),
        blobs::Stored::OverQuota => Err(api_error_code(
            ApiError::PayloadTooLarge,
            "quota_exceeded",
            "the tenant's file quota is full",
        )),
        blobs::Stored::OverAgentCap(headroom) => Err(super::error::quota_exceeded(
            "agent",
            headroom,
            body.len() as i64,
            None,
        )),
        blobs::Stored::TooLarge => Err(api_error(
            ApiError::PayloadTooLarge,
            &format!("a file is at most {} bytes", ctx.limits.max_file_bytes),
        )),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct DownloadQuery {
    redirect: Option<bool>,
}

pub(super) async fn download(
    req: Req,
    Path(id): Path<String>,
    Query(q): Query<DownloadQuery>,
) -> Response {
    let caller = match req.caller().await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    match crate::files::download::authorize(&req.ctx, &caller, &id).await {
        Ok(crate::files::download::Download::Db(blob)) => file_response(&blob),
        Ok(crate::files::download::Download::S3 {
            url, expires_at, ..
        }) => {
            if q.redirect == Some(false) {
                let mut r = Json(serde_json::json!({ "url": url, "expires_at": expires_at }))
                    .into_response();
                r.headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                return r;
            }
            let mut r = StatusCode::FOUND.into_response();
            if let Ok(v) = HeaderValue::from_str(&url) {
                r.headers_mut().insert(header::LOCATION, v);
            }
            r.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            r
        }
        Err(e) => e.response(),
    }
}

/// Always `attachment`, with an ASCII fallback name and the exact name as
/// RFC 5987 `filename*` (RFC 6266), so no filename can drop the header.
pub(crate) fn content_disposition(name: &str) -> HeaderValue {
    HeaderValue::from_str(&crate::files::content::content_disposition(name))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

pub(crate) fn file_response(blob: &Blob) -> Response {
    let content = blob.content.clone().unwrap_or_default();
    let digest = HEXLOWER
        .decode(blob.sha256.as_bytes())
        .map(|d| BASE64.encode(&d))
        .unwrap_or_default();
    let name = blob.filename.clone().unwrap_or_else(|| blob.id.clone());
    let mut r = (StatusCode::OK, content).into_response();
    let h = r.headers_mut();
    let set = |h: &mut HeaderMap, k: header::HeaderName, v: String| {
        if let Ok(v) = HeaderValue::from_str(&v) {
            h.insert(k, v);
        }
    };
    set(
        h,
        header::CONTENT_TYPE,
        crate::files::content::inert_type(&blob.media_type).to_string(),
    );
    h.insert(header::CONTENT_DISPOSITION, content_disposition(&name));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    set(h, header::ETAG, format!("\"{}\"", blob.sha256));
    set(
        h,
        header::HeaderName::from_static("repr-digest"),
        format!("sha-256=:{digest}:"),
    );
    r
}

#[cfg(test)]
mod tests {
    use super::content_disposition;

    #[test]
    fn non_ascii_names_keep_the_attachment_header() {
        let v = content_disposition("rapport \u{e9}t\u{e9} \"v2\".pdf");
        let v = v.to_str().unwrap();
        assert!(
            v.starts_with("attachment; filename=\"rapport__t___v2_.pdf\""),
            "{v}"
        );
        assert!(
            v.ends_with("filename*=UTF-8''rapport%20%C3%A9t%C3%A9%20%22v2%22.pdf"),
            "{v}"
        );
        assert_eq!(
            content_disposition("a\r\nb")
                .to_str()
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}
