//! Error types for the auth crate.
//!
//! Backends and modules return [`Error`] uniformly so callers (engine
//! HTTP handlers in phase 8) can map a single enum to status codes.

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("session not found or expired")]
    SessionNotFound,
    #[error("csrf token mismatch")]
    CsrfMismatch,
    #[error("jwt verification failed: {0}")]
    Jwt(String),
    #[error("zanzibar depth limit exceeded")]
    ZanzibarDepth,
    #[error("zanzibar cycle detected")]
    ZanzibarCycle,
    #[error("oidc error: {0}")]
    Oidc(String),
    #[error("passkey error: {0}")]
    Passkey(String),
    #[error("backend: {0:#}")]
    Backend(#[from] anyhow::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Response header carrying the reference of a logged server-side failure.
pub const FAULT_REFERENCE_HEADER: &str = "x-error-reference";

const FAULT_BODY_LIMIT: usize = 64 * 1024;

/// Log a server-side failure at ERROR under a short reference the caller can
/// quote back to the operator, and return that reference.
pub(crate) fn log_fault(context: &str, error: &dyn std::fmt::Display) -> String {
    let reference = new_reference();
    let error = format!("{error:#}");
    tracing::error!(reference = %reference, context, error, "request failed");
    reference
}

fn new_reference() -> String {
    format!("{:08x}", rand::random::<u32>())
}

/// Log a refused request (not a server fault) at WARN under a reference,
/// and return that reference.
pub(crate) fn log_refusal(context: &str, code: &str) -> String {
    let reference = new_reference();
    tracing::warn!(reference = %reference, context, error = code, "request refused");
    reference
}

/// Response extension: this 5xx's `error_description` was written for the
/// caller and may be shown as is.
#[derive(Clone, Copy)]
pub(crate) struct PublicDetail;

const GENERIC_DESCRIPTION: &str =
    "The request could not be completed. Quote the reference to the operator of this service.";

/// Layer for the auth routers: every 5xx that no handler referenced yet is
/// logged with its body and gets a reference header. A JSON object body is
/// replaced by its error code, a generic description and the reference, so
/// raw failure text stays in the log.
pub(crate) async fn reference_server_errors(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::body::{Body, HttpBody};
    let context = format!("{} {}", request.method(), request.uri().path());
    let response = next.run(request).await;
    if !response.status().is_server_error()
        || response.headers().contains_key(FAULT_REFERENCE_HEADER)
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let readable = body
        .size_hint()
        .upper()
        .is_some_and(|n| n <= FAULT_BODY_LIMIT as u64);
    let (reference, body) = if readable {
        let bytes = axum::body::to_bytes(body, FAULT_BODY_LIMIT)
            .await
            .unwrap_or_default();
        let detail = format!("{}: {}", parts.status, String::from_utf8_lossy(&bytes));
        let reference = log_fault(&context, &detail);
        let public = parts.extensions.get::<PublicDetail>().is_some();
        let body = match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(serde_json::Value::Object(map)) => {
                generic_json(&map, &reference, public).into_bytes()
            }
            _ => bytes.to_vec(),
        };
        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
        (reference, Body::from(body))
    } else {
        let reference = log_fault(&context, &format!("{} (body not read)", parts.status));
        (reference, body)
    };
    if let Ok(value) = reference.parse() {
        parts.headers.insert(FAULT_REFERENCE_HEADER, value);
    }
    axum::response::Response::from_parts(parts, body)
}

fn generic_json(
    original: &serde_json::Map<String, serde_json::Value>,
    reference: &str,
    public: bool,
) -> String {
    let code = original
        .get("error")
        .and_then(|v| v.as_str())
        .filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
        .unwrap_or("server_error");
    let description = original
        .get("error_description")
        .and_then(|v| v.as_str())
        .filter(|_| public)
        .unwrap_or(GENERIC_DESCRIPTION);
    serde_json::json!({
        "error": code,
        "error_description": description,
        "reference": reference,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    use super::*;

    async fn call(app: Router) -> (Option<String>, serde_json::Value) {
        let app = app.layer(axum::middleware::from_fn(reference_server_errors));
        let response = app
            .oneshot(Request::get("/x").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let reference = response
            .headers()
            .get(FAULT_REFERENCE_HEADER)
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        (
            reference,
            serde_json::from_slice(&bytes).unwrap_or_default(),
        )
    }

    #[tokio::test]
    async fn a_json_server_error_gets_a_reference_in_header_and_body() {
        let app = Router::new().route(
            "/x",
            get(|| async {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({"error": "server_error"})),
                )
            }),
        );
        let (reference, body) = call(app).await;
        let reference = reference.expect("5xx carries a reference header");
        assert_eq!(reference.len(), 8);
        assert_eq!(body["reference"], reference.as_str());
        assert_eq!(body["error"], "server_error");
    }

    #[tokio::test]
    async fn a_json_server_error_shows_no_raw_failure_text() {
        let app = Router::new().route(
            "/x",
            get(|| async {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({
                        "error": "load password hash: no such table: auth.users"
                    })),
                )
            }),
        );
        let (reference, body) = call(app).await;
        assert_eq!(body["error"], "server_error");
        assert_eq!(body["error_description"], GENERIC_DESCRIPTION);
        assert_eq!(body["reference"], reference.unwrap().as_str());
        assert!(!body.to_string().contains("no such table"));
    }

    #[tokio::test]
    async fn a_body_past_the_read_limit_is_passed_through_whole() {
        let big = "x".repeat(FAULT_BODY_LIMIT + 1);
        let app = Router::new().route(
            "/x",
            get(move || {
                let big = big.clone();
                async move { (StatusCode::INTERNAL_SERVER_ERROR, big) }
            }),
        );
        let app = app.layer(axum::middleware::from_fn(reference_server_errors));
        let response = app
            .oneshot(Request::get("/x").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(response.headers().contains_key(FAULT_REFERENCE_HEADER));
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(bytes.len(), FAULT_BODY_LIMIT + 1);
    }

    #[tokio::test]
    async fn client_errors_are_left_alone() {
        let app = Router::new().route(
            "/x",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    axum::Json(serde_json::json!({"error": "nope"})),
                )
            }),
        );
        let (reference, body) = call(app).await;
        assert!(reference.is_none());
        assert!(body.get("reference").is_none());
    }
}
