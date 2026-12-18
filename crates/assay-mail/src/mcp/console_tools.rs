//! One MCP tool per console route, built from [`ROUTES`]. A call runs the
//! route in process with the caller's own bearer, so the route's role check
//! decides exactly as it does over REST.

use assay_auth::AuthCtx;
use assay_auth::console::routes::{ROUTES, router};
use assay_auth::console::tenancy::effective_role;
use assay_auth::state::AdminApiKeys;
use axum::body::Body;
use axum::extract::FromRef;
use axum::http::{HeaderMap, Request, header};
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use super::McpCaller;
use super::tools::{Failure, Outcome, tool_error, unpack};

const PREFIX: &str = "console_";

#[derive(Clone)]
struct Console(AuthCtx);

impl FromRef<Console> for AuthCtx {
    fn from_ref(c: &Console) -> Self {
        c.0.clone()
    }
}

impl FromRef<Console> for AdminApiKeys {
    fn from_ref(_: &Console) -> Self {
        AdminApiKeys::empty()
    }
}

fn name(method: &str, path: &str) -> String {
    let mut n = format!("{PREFIX}{method}");
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        n.push('_');
        n.push_str(&seg.trim_matches(['{', '}']).replace('-', "_"));
    }
    n
}

fn param(seg: &str) -> Option<&str> {
    seg.strip_prefix('{')?.strip_suffix('}')
}

fn route(tool: &str) -> Option<(&'static str, &'static str)> {
    ROUTES.iter().copied().find(|(m, p)| name(m, p) == tool)
}

pub(super) fn is_console(tool: &str) -> bool {
    tool.starts_with(PREFIX) && route(tool).is_some()
}

/// Listed only to an agent with a role in its own tenant.
pub(super) async fn listed(auth: &AuthCtx, caller: &McpCaller) -> bool {
    let Some(console) = auth.console.as_deref() else {
        return false;
    };
    let me = &caller.principal;
    matches!(
        effective_role(console, &me.tenant_id, &me.did).await,
        Ok(Some(_))
    )
}

pub(super) fn schemas() -> Vec<Value> {
    ROUTES
        .iter()
        .map(|(method, path)| {
            let required: Vec<&str> = path.split('/').filter_map(param).collect();
            let mut props: Map<String, Value> = required
                .iter()
                .map(|p| ((*p).to_string(), json!({ "type": "string" })))
                .collect();
            props.insert(
                "query".into(),
                json!({ "type": "object", "additionalProperties": { "type": "string" } }),
            );
            props.insert("body".into(), json!({ "type": "object" }));
            json!({
                "name": name(method, path),
                "description": format!(
                    "{} /api/v1/engine/auth{path} as yourself; your role in your Org decides, \
                     as over REST.",
                    method.to_uppercase()
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": props,
                    "required": required,
                    "additionalProperties": false,
                },
            })
        })
        .collect()
}

pub(super) async fn call(auth: &AuthCtx, headers: &HeaderMap, tool: &str, args: Value) -> Outcome {
    let (method, path) = route(tool).ok_or_else(|| tool_error("unknown_tool", tool))?;
    let mut url = url::Url::parse("http://console/").expect("static base url");
    {
        let mut segs = url.path_segments_mut().expect("base url has a path");
        segs.clear();
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            match param(seg) {
                Some(p) => segs.push(args.get(p).and_then(Value::as_str).ok_or_else(|| {
                    tool_error("invalid_arguments", &format!("`{p}` is required"))
                })?),
                None => segs.push(seg),
            };
        }
    }
    if let Some(query) = args.get("query").and_then(Value::as_object) {
        let mut pairs = url.query_pairs_mut();
        for (k, v) in query {
            pairs.append_pair(k, v.as_str().unwrap_or(&v.to_string()));
        }
    }
    let mut request = Request::builder()
        .method(method.to_uppercase().as_str())
        .uri(&url[url::Position::BeforePath..]);
    if let Some(bearer) = headers.get(header::AUTHORIZATION) {
        request = request.header(header::AUTHORIZATION, bearer);
    }
    let body = match args.get("body") {
        Some(b) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let request = request
        .body(body)
        .map_err(|e| Failure::Internal(format!("build console request: {e}")))?;
    let Ok(response) = router::<Console>()
        .with_state(Console(auth.clone()))
        .oneshot(request)
        .await;
    match unpack(Ok(response)).await? {
        Value::Null => Ok(json!({ "ok": true })),
        v => Ok(v),
    }
}
