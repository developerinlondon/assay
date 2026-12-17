//! JSON-RPC framing for the Streamable HTTP transport, for both protocol
//! eras: per-request `_meta` (revision 2026-07-28) and the `initialize`
//! handshake (2025-03-26 to 2025-11-25). Every reply is one JSON object;
//! nothing is streamed and no session is kept, so the legacy era is served
//! without `Mcp-Session-Id`, which those revisions allow.

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

pub const MODERN_VERSIONS: [&str; 1] = ["2026-07-28"];
pub const LEGACY_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_VERSION: i64 = -32022;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Era {
    Modern,
    Legacy,
}

#[derive(Debug)]
pub struct Request {
    /// `None` for a notification.
    pub id: Option<Value>,
    pub method: String,
    pub params: Value,
    pub era: Era,
}

/// A JSON-RPC error for a request that carried an id.
#[derive(Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub fn supported_versions() -> Vec<&'static str> {
    MODERN_VERSIONS
        .iter()
        .chain(LEGACY_VERSIONS.iter())
        .copied()
        .collect()
}

pub fn json_reply(status: StatusCode, body: &Value) -> Response {
    let mut r = (status, body.to_string()).into_response();
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn error_body(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

pub fn success(id: Value, era: Era, mut result: Value) -> Response {
    if era == Era::Modern {
        result["resultType"] = json!("complete");
    }
    json_reply(
        StatusCode::OK,
        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    )
}

/// An unknown method is `404` in the modern era so a dual-era client can
/// tell this server from a legacy one; legacy clients read `404` as a lost
/// session, so they get the error on a `200`.
pub fn failure(id: Value, era: Era, err: &RpcError) -> Response {
    let status = if era == Era::Modern && err.code == METHOD_NOT_FOUND {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::OK
    };
    json_reply(status, &error_body(id, err.code, &err.message, None))
}

/// `403` for a request whose `Origin` this endpoint does not serve.
pub fn forbidden_origin() -> Response {
    json_reply(
        StatusCode::FORBIDDEN,
        &error_body(Value::Null, INVALID_REQUEST, "origin not allowed", None),
    )
}

fn bad_request(id: &Value, code: i64, message: &str, data: Option<Value>) -> Response {
    json_reply(
        StatusCode::BAD_REQUEST,
        &error_body(id.clone(), code, message, data),
    )
}

/// Parse one POST body into a request and settle which era serves it.
pub fn parse(headers: &HeaderMap, raw: &[u8]) -> Result<Request, Box<Response>> {
    let Ok(msg) = serde_json::from_slice::<Value>(raw) else {
        return Err(Box::new(bad_request(
            &Value::Null,
            PARSE_ERROR,
            "parse error",
            None,
        )));
    };
    let id = msg.get("id").cloned();
    let reply_id = id.clone().unwrap_or(Value::Null);
    let invalid = |why: &str| Box::new(bad_request(&reply_id, INVALID_REQUEST, why, None));
    if !msg.is_object() {
        return Err(invalid("the body must be a single JSON-RPC request"));
    }
    if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(invalid("jsonrpc must be \"2.0\""));
    }
    if id.as_ref().is_some_and(|v| !(v.is_string() || v.is_i64())) {
        return Err(invalid("id must be a string or an integer"));
    }
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return Err(invalid("missing method"));
    };
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return Err(invalid("params must be an object"));
    }
    let era = classify(headers, method, &params)
        .map_err(|(code, message, data)| Box::new(bad_request(&reply_id, code, &message, data)))?;
    Ok(Request {
        id,
        method: method.to_string(),
        params,
        era,
    })
}

type Refusal = (i64, String, Option<Value>);

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn mismatch(what: &str) -> Refusal {
    (HEADER_MISMATCH, format!("Header mismatch: {what}"), None)
}

fn unsupported(requested: &str) -> Refusal {
    (
        UNSUPPORTED_VERSION,
        "Unsupported protocol version".to_string(),
        Some(json!({ "supported": supported_versions(), "requested": requested })),
    )
}

/// Modern requests carry their version in `_meta` and mirror it, the method
/// and the tool name into headers, which must agree with the body. A request
/// without `_meta` is legacy: its version header, if any, must be a legacy
/// version, and none at all means 2025-03-26.
fn classify(headers: &HeaderMap, method: &str, params: &Value) -> Result<Era, Refusal> {
    let body_version = params
        .get("_meta")
        .and_then(|m| m.get(META_VERSION))
        .and_then(Value::as_str);
    let header_version = header_str(headers, "mcp-protocol-version");
    let Some(version) = body_version else {
        return match header_version {
            None => Ok(Era::Legacy),
            Some(h) if LEGACY_VERSIONS.contains(&h) => Ok(Era::Legacy),
            Some(h) if MODERN_VERSIONS.contains(&h) => Err(mismatch(
                "MCP-Protocol-Version is set but the body has no _meta protocolVersion",
            )),
            Some(h) => Err(unsupported(h)),
        };
    };
    if header_version != Some(version) {
        return Err(mismatch("MCP-Protocol-Version does not match the body"));
    }
    if header_str(headers, "mcp-method") != Some(method) {
        return Err(mismatch("Mcp-Method does not match the body"));
    }
    if let Some(name) = named_target(method, params) {
        let sent = header_str(headers, "mcp-name").and_then(decode_header_value);
        if sent.as_deref() != Some(name) {
            return Err(mismatch("Mcp-Name does not match the body"));
        }
    }
    if !MODERN_VERSIONS.contains(&version) {
        return Err(unsupported(version));
    }
    Ok(Era::Modern)
}

fn named_target<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    let field = match method {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        _ => return None,
    };
    Some(params.get(field).and_then(Value::as_str).unwrap_or(""))
}

/// Plain header values pass through; `=?base64?…?=` is decoded as UTF-8.
fn decode_header_value(raw: &str) -> Option<String> {
    match raw
        .strip_prefix("=?base64?")
        .and_then(|r| r.strip_suffix("?="))
    {
        Some(encoded) => data_encoding::BASE64
            .decode(encoded.as_bytes())
            .ok()
            .and_then(|b| String::from_utf8(b).ok()),
        None => Some(raw.to_string()),
    }
}

/// Answer to a legacy `initialize`: the client's version when this server
/// speaks it, else the newest legacy version, which the client may refuse.
pub fn negotiate_legacy(params: &Value) -> &'static str {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    LEGACY_VERSIONS
        .iter()
        .find(|v| Some(**v) == requested)
        .copied()
        .unwrap_or(LEGACY_VERSIONS[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modern_headers(method: &str, name: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("mcp-protocol-version", "2026-07-28".parse().unwrap());
        h.insert("mcp-method", method.parse().unwrap());
        if let Some(n) = name {
            h.insert("mcp-name", n.parse().unwrap());
        }
        h
    }

    fn modern_params(extra: Value) -> Value {
        let mut p = json!({ "_meta": { META_VERSION: "2026-07-28" } });
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        p
    }

    #[test]
    fn modern_requests_need_headers_that_match_the_body() {
        let p = modern_params(json!({ "name": "send" }));
        assert_eq!(
            classify(
                &modern_headers("tools/call", Some("send")),
                "tools/call",
                &p
            ),
            Ok(Era::Modern)
        );
        let wrong_name = classify(
            &modern_headers("tools/call", Some("read")),
            "tools/call",
            &p,
        );
        assert_eq!(wrong_name.unwrap_err().0, HEADER_MISMATCH);
        let no_name = classify(&modern_headers("tools/call", None), "tools/call", &p);
        assert_eq!(no_name.unwrap_err().0, HEADER_MISMATCH);
        let wrong_method = classify(&modern_headers("tools/list", None), "tools/call", &p);
        assert_eq!(wrong_method.unwrap_err().0, HEADER_MISMATCH);
    }

    #[test]
    fn base64_names_are_decoded_before_comparison() {
        let p = modern_params(json!({ "name": "send" }));
        let h = modern_headers("tools/call", Some("=?base64?c2VuZA==?="));
        assert_eq!(classify(&h, "tools/call", &p), Ok(Era::Modern));
    }

    #[test]
    fn unknown_versions_list_what_is_supported() {
        let mut p = modern_params(json!({}));
        p["_meta"][META_VERSION] = json!("1900-01-01");
        let mut h = modern_headers("tools/list", None);
        h.insert("mcp-protocol-version", "1900-01-01".parse().unwrap());
        let (code, _, data) = classify(&h, "tools/list", &p).unwrap_err();
        assert_eq!(code, UNSUPPORTED_VERSION);
        assert_eq!(data.unwrap()["supported"][0], "2026-07-28");
    }

    #[test]
    fn requests_without_meta_are_legacy_unless_the_header_claims_modern() {
        let p = json!({});
        assert_eq!(
            classify(&HeaderMap::new(), "initialize", &p),
            Ok(Era::Legacy)
        );
        let mut h = HeaderMap::new();
        h.insert("mcp-protocol-version", "2025-06-18".parse().unwrap());
        assert_eq!(classify(&h, "tools/list", &p), Ok(Era::Legacy));
        h.insert("mcp-protocol-version", "2026-07-28".parse().unwrap());
        assert_eq!(
            classify(&h, "tools/list", &p).unwrap_err().0,
            HEADER_MISMATCH
        );
        h.insert("mcp-protocol-version", "2099-01-01".parse().unwrap());
        assert_eq!(
            classify(&h, "tools/list", &p).unwrap_err().0,
            UNSUPPORTED_VERSION
        );
    }

    #[test]
    fn legacy_negotiation_echoes_known_versions_only() {
        assert_eq!(
            negotiate_legacy(&json!({ "protocolVersion": "2025-06-18" })),
            "2025-06-18"
        );
        assert_eq!(
            negotiate_legacy(&json!({ "protocolVersion": "2024-11-05" })),
            "2025-11-25"
        );
    }
}
