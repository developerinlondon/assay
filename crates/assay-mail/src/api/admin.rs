//! Operator routes behind the admin api-key: the files metrics in the
//! Prometheus text format, and re-arming the sweeps after the deployment
//! marker breaker opened (§12.1).

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::endpoints::Req;
use crate::files::error::FileError;

fn operator(req: &Req) -> Result<(), Box<Response>> {
    let token = req
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if req.keys.enabled() && !token.is_empty() && req.keys.check(token) {
        Ok(())
    } else {
        Err(Box::new(
            FileError::new(403, "forbidden", "operator routes need the admin key").response(),
        ))
    }
}

pub(super) async fn metrics(req: Req) -> Response {
    if let Err(r) = operator(&req) {
        return *r;
    }
    let mut r = req.ctx.files.metrics.render().into_response();
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4"),
    );
    r
}

pub(super) async fn rearm_sweeps(req: Req) -> Response {
    if let Err(r) = operator(&req) {
        return *r;
    }
    match crate::files::probe::rearm(&req.ctx).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => FileError::new(409, "rearm_failed", e.to_string()).response(),
    }
}
