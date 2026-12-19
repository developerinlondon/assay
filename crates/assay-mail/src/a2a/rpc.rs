//! JSON-RPC 2.0 framing for the A2A binding. Errors carry a
//! `google.rpc.ErrorInfo` in `data`, as A2A v1.0 section 9.5 asks.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const REFUSED: i64 = -32000;
pub const TASK_NOT_FOUND: i64 = -32001;
pub const TASK_NOT_CANCELABLE: i64 = -32002;
pub const UNSUPPORTED_OPERATION: i64 = -32004;
pub const EXTENDED_CARD_NOT_CONFIGURED: i64 = -32007;
pub const VERSION_NOT_SUPPORTED: i64 = -32009;

const ERROR_INFO: &str = "type.googleapis.com/google.rpc.ErrorInfo";
const A2A_DOMAIN: &str = "a2a-protocol.org";
const AGENTID_DOMAIN: &str = "neutronid.ai";

#[derive(Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub reason: &'static str,
    pub metadata: Value,
}

impl RpcError {
    fn new(code: i64, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            reason,
            metadata: json!({}),
        }
    }

    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = metadata;
        self
    }

    pub fn task_not_found() -> Self {
        Self::new(TASK_NOT_FOUND, "TASK_NOT_FOUND", "task not found")
    }

    pub fn not_cancelable() -> Self {
        Self::new(
            TASK_NOT_CANCELABLE,
            "TASK_NOT_CANCELABLE",
            "only a submitted task can be canceled",
        )
    }

    pub fn unsupported(why: &str) -> Self {
        Self::new(UNSUPPORTED_OPERATION, "UNSUPPORTED_OPERATION", why)
    }

    pub fn extended_card() -> Self {
        Self::new(
            EXTENDED_CARD_NOT_CONFIGURED,
            "EXTENDED_AGENT_CARD_NOT_CONFIGURED",
            "no extended agent card",
        )
    }

    pub fn version() -> Self {
        Self::new(
            VERSION_NOT_SUPPORTED,
            "VERSION_NOT_SUPPORTED",
            "A2A-Version 1.0 is required",
        )
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            METHOD_NOT_FOUND,
            "METHOD_NOT_FOUND",
            format!("method not found: {method}"),
        )
    }

    pub fn invalid_params(why: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, "INVALID_PARAMS", why)
    }

    pub fn internal() -> Self {
        Self::new(INTERNAL_ERROR, "INTERNAL", "internal error")
    }

    /// NeutronID refusals, outside A2A's reserved range.
    pub fn refused(reason: &'static str, message: impl Into<String>) -> Self {
        Self::new(REFUSED, reason, message)
    }

    fn domain(&self) -> &'static str {
        if (-32099..=-32001).contains(&self.code) {
            A2A_DOMAIN
        } else {
            AGENTID_DOMAIN
        }
    }

    pub fn body(&self, id: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": self.code,
                "message": self.message,
                "data": [{
                    "@type": ERROR_INFO,
                    "reason": self.reason,
                    "domain": self.domain(),
                    "metadata": self.metadata,
                }],
            },
        })
    }
}

pub fn reply(status: StatusCode, body: &Value) -> Response {
    let mut r = (status, body.to_string()).into_response();
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

pub fn success(id: Value, result: Value) -> Response {
    reply(
        StatusCode::OK,
        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    )
}

pub fn failure(id: Value, err: &RpcError) -> Response {
    reply(StatusCode::OK, &err.body(id))
}

pub struct Request {
    pub id: Option<Value>,
    pub method: String,
    pub params: Value,
}

pub fn parse(raw: &[u8]) -> Result<Request, Box<Response>> {
    let fail = |code: i64, reason: &'static str, msg: &str| {
        Box::new(failure(Value::Null, &RpcError::new(code, reason, msg)))
    };
    let Ok(msg) = serde_json::from_slice::<Value>(raw) else {
        return Err(fail(PARSE_ERROR, "PARSE_ERROR", "invalid JSON"));
    };
    let Some(obj) = msg.as_object() else {
        return Err(fail(
            INVALID_REQUEST,
            "INVALID_REQUEST",
            "batches are not supported; send one request object",
        ));
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(fail(
            INVALID_REQUEST,
            "INVALID_REQUEST",
            "jsonrpc must be \"2.0\"",
        ));
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Err(fail(INVALID_REQUEST, "INVALID_REQUEST", "missing method"));
    };
    let id = obj.get("id").cloned();
    if id
        .as_ref()
        .is_some_and(|v| !(v.is_string() || v.is_number() || v.is_null()))
    {
        return Err(fail(
            INVALID_REQUEST,
            "INVALID_REQUEST",
            "id must be a string or number",
        ));
    }
    Ok(Request {
        id,
        method: method.to_string(),
        params: obj.get("params").cloned().unwrap_or_else(|| json!({})),
    })
}
