//! JSON error responses: `{"error": <code>, "error_description": <text>}`.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde_json::json;

#[derive(Clone, Copy, Debug)]
pub enum ApiError {
    BadRequest,
    Forbidden,
    NotFound,
    Conflict,
    PayloadTooLarge,
    Unprocessable,
    TooManyRequests,
    Internal,
}

impl ApiError {
    fn status(self) -> StatusCode {
        match self {
            ApiError::BadRequest => StatusCode::BAD_REQUEST,
            ApiError::Forbidden => StatusCode::FORBIDDEN,
            ApiError::NotFound => StatusCode::NOT_FOUND,
            ApiError::Conflict => StatusCode::CONFLICT,
            ApiError::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ApiError::Unprocessable => StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::TooManyRequests => StatusCode::TOO_MANY_REQUESTS,
            ApiError::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn code(self) -> &'static str {
        match self {
            ApiError::BadRequest => "invalid_request",
            ApiError::Forbidden => "forbidden",
            ApiError::NotFound => "not_found",
            ApiError::Conflict => "conflict",
            ApiError::PayloadTooLarge => "body_too_large",
            ApiError::Unprocessable => "unprocessable",
            ApiError::TooManyRequests => "too_many_requests",
            ApiError::Internal => "server_error",
        }
    }
}

pub fn api_error(kind: ApiError, message: &str) -> Box<Response> {
    Box::new(
        (
            kind.status(),
            Json(json!({ "error": kind.code(), "error_description": message })),
        )
            .into_response(),
    )
}

/// Like [`api_error`] with a machine-readable `code` overriding the generic one.
pub fn api_error_code(kind: ApiError, code: &str, message: &str) -> Box<Response> {
    Box::new(
        (
            kind.status(),
            Json(json!({ "error": code, "error_description": message })),
        )
            .into_response(),
    )
}

pub fn rate_limited(retry_after_secs: u64) -> Box<Response> {
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "error": "rate_limited",
            "error_description": "too many messages to this recipient; retry later",
            "retry_after_secs": retry_after_secs,
        })),
    )
        .into_response();
    if let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    Box::new(response)
}

pub fn internal(context: &str, err: &anyhow::Error) -> Box<Response> {
    tracing::error!(error = %err, "mail: {context}");
    api_error(ApiError::Internal, context)
}

/// `413 quota_exceeded` for an agent caller (§5.1, N7): the scope that
/// refused, its headroom and the requested size, and nothing else.
pub fn quota_exceeded(
    scope: &str,
    headroom: i64,
    requested: i64,
    extra: Option<serde_json::Value>,
) -> Box<Response> {
    let mut body = json!({
        "error": "quota_exceeded",
        "error_description": format!("the {scope} storage limit is full"),
        "scope": scope,
        "headroom_bytes": headroom,
        "requested_bytes": requested,
    });
    if let (Some(serde_json::Value::Object(extra)), Some(obj)) = (extra, body.as_object_mut()) {
        obj.extend(extra);
    }
    Box::new((StatusCode::PAYLOAD_TOO_LARGE, Json(body)).into_response())
}
