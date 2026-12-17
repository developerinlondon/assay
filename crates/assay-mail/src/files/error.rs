//! A files-tier refusal, rendered as JSON by REST and as a tool error by MCP.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub struct FileError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    /// Extra top-level fields (`scope`, `headroom_bytes`, ...).
    pub extra: Value,
    pub retry_after: Option<u64>,
}

pub type FileResult<T> = Result<T, FileError>;

impl FileError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            extra: Value::Null,
            retry_after: None,
        }
    }

    pub fn with(mut self, extra: Value) -> Self {
        self.extra = extra;
        self
    }

    pub fn retry(mut self, secs: u64) -> Self {
        self.retry_after = Some(secs);
        self
    }

    pub fn not_found() -> Self {
        Self::new(404, "not_found", "file not found")
    }

    pub fn internal(context: &str, e: &anyhow::Error) -> Self {
        tracing::error!(error = %e, "files: {context}");
        Self::new(500, "server_error", context)
    }

    pub fn body(&self) -> Value {
        let mut body = json!({ "error": self.code, "error_description": self.message });
        if let (Value::Object(extra), Some(obj)) = (&self.extra, body.as_object_mut()) {
            obj.extend(extra.clone());
        }
        if let (Some(secs), Some(obj)) = (self.retry_after, body.as_object_mut()) {
            obj.insert("retry_after_secs".into(), json!(secs));
        }
        body
    }

    pub fn response(&self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut r = (status, Json(self.body())).into_response();
        if let Some(secs) = self.retry_after
            && let Ok(v) = HeaderValue::from_str(&secs.to_string())
        {
            r.headers_mut().insert(header::RETRY_AFTER, v);
        }
        r
    }
}

impl From<anyhow::Error> for FileError {
    fn from(e: anyhow::Error) -> Self {
        Self::internal("files store", &e)
    }
}

impl From<super::object_store::StoreError> for FileError {
    fn from(e: super::object_store::StoreError) -> Self {
        tracing::warn!(code = %e.code, status = e.status, "files: object store call failed");
        Self::new(503, "storage_unavailable", "the file store is unavailable").retry(30)
    }
}
