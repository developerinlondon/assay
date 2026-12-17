//! `/uploads`: multipart upload sessions straight to the object store (§5).

use axum::Json;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::endpoints::Req;
use crate::files::error::{FileError, FileResult};
use crate::files::uploads::{self, CreateBody, SignBody};

pub(crate) fn respond(r: FileResult<(u16, serde_json::Value)>) -> Response {
    match r {
        Ok((status, body)) => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
            (status, Json(body)).into_response()
        }
        Err(e) => e.response(),
    }
}

async fn caller(req: &Req) -> Result<crate::principal::Principal, Response> {
    req.caller().await.map_err(|r| *r)
}

/// Read and parse a JSON body; called only after the caller is
/// authenticated (§5), and capped at [`super::JSON_BODY_MAX`].
pub(crate) async fn read_json<T: serde::de::DeserializeOwned>(
    body: axum::body::Body,
) -> Result<T, Box<Response>> {
    let bad = |m: String| Box::new(FileError::new(400, "invalid_request", m).response());
    let bytes = axum::body::to_bytes(body, super::JSON_BODY_MAX)
        .await
        .map_err(|_| bad("the JSON body is too large or unreadable".into()))?;
    let bytes = if bytes.is_empty() {
        axum::body::Bytes::from_static(b"{}")
    } else {
        bytes
    };
    serde_json::from_slice(&bytes).map_err(|e| bad(e.to_string()))
}

pub(super) async fn create(req: Req, body: axum::body::Body) -> Response {
    let me = match caller(&req).await {
        Ok(me) => me,
        Err(r) => return r,
    };
    let body: CreateBody = match read_json(body).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let owner = me.is_owner();
    respond(
        uploads::create(&req.ctx, &me, body, owner)
            .await
            .map(|v| (201, v)),
    )
}

pub(super) async fn list(req: Req) -> Response {
    match caller(&req).await {
        Ok(me) => respond(uploads::list(&req.ctx, &me).await.map(|v| (200, v))),
        Err(r) => r,
    }
}

pub(super) async fn status(req: Req, Path(id): Path<String>) -> Response {
    match caller(&req).await {
        Ok(me) => respond(uploads::status(&req.ctx, &me, &id).await.map(|v| (200, v))),
        Err(r) => r,
    }
}

pub(super) async fn sign(req: Req, Path(id): Path<String>, body: axum::body::Body) -> Response {
    let me = match caller(&req).await {
        Ok(me) => me,
        Err(r) => return r,
    };
    match read_json::<SignBody>(body).await {
        Ok(b) => respond(uploads::sign(&req.ctx, &me, &id, b).await.map(|v| (200, v))),
        Err(r) => *r,
    }
}

pub(super) async fn complete(req: Req, Path(id): Path<String>) -> Response {
    match caller(&req).await {
        Ok(me) => respond(uploads::complete(&req.ctx, &me, &id).await),
        Err(r) => r,
    }
}

pub(super) async fn abort(req: Req, Path(id): Path<String>) -> Response {
    match caller(&req).await {
        Ok(me) => match uploads::abort(&req.ctx, &me, &id).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(e) => e.response(),
        },
        Err(r) => r,
    }
}
