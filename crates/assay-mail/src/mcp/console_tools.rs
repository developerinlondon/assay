//! One MCP tool per console route and per JSON messages route, built from
//! each router's `ROUTES`. A call runs the route in process with the caller's
//! own bearer, so the route's own check decides exactly as it does over REST.

use assay_auth::AuthCtx;
use assay_auth::console::routes as console;
use assay_auth::console::tenancy::TENANT_HEADER;
use assay_auth::state::AdminApiKeys;
use axum::Router;
use axum::body::Body;
use axum::extract::FromRef;
use axum::http::{HeaderMap, Request, header};
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use super::McpCaller;
use super::tools::{Failure, Outcome, tool_error, unpack};
use crate::api;
use crate::types::MailCtx;

struct Table {
    prefix: &'static str,
    mount: &'static str,
    routes: &'static [console::Route],
    router: fn() -> Router<Surface>,
}

const TABLES: [Table; 2] = [
    Table {
        prefix: "console_",
        mount: "/api/v1/engine/auth",
        routes: console::ROUTES,
        router: console::router::<Surface>,
    },
    Table {
        prefix: "mail_",
        mount: "/api/v1/engine/messages",
        routes: api::ROUTES,
        router: api::router::<Surface>,
    },
];

/// Blob bodies are raw bytes, which a JSON tool call cannot carry.
const BINARY: &[&str] = &["/blobs", "/blobs/{id}"];

#[derive(Clone)]
struct Surface(MailCtx, AuthCtx);

impl FromRef<Surface> for MailCtx {
    fn from_ref(c: &Surface) -> Self {
        c.0.clone()
    }
}

impl FromRef<Surface> for AuthCtx {
    fn from_ref(c: &Surface) -> Self {
        c.1.clone()
    }
}

impl FromRef<Surface> for AdminApiKeys {
    fn from_ref(_: &Surface) -> Self {
        AdminApiKeys::empty()
    }
}

fn entries() -> impl Iterator<Item = (&'static Table, &'static str, &'static str)> {
    TABLES.iter().flat_map(|t| {
        t.routes
            .iter()
            .filter(|(_, p, ..)| !BINARY.contains(p))
            .map(move |&(m, p, ..)| (t, m, p))
    })
}

fn name(table: &Table, method: &str, path: &str) -> String {
    let mut n = format!("{}{method}", table.prefix);
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        n.push('_');
        n.push_str(&seg.trim_matches(['{', '}']).replace('-', "_"));
    }
    n
}

fn param(seg: &str) -> Option<&str> {
    seg.strip_prefix('{')?.strip_suffix('}')
}

fn route(tool: &str) -> Option<(&'static Table, &'static str, &'static str)> {
    entries().find(|(t, m, p)| name(t, m, p) == tool)
}

pub(super) fn is_console(tool: &str) -> bool {
    route(tool).is_some()
}

/// Listed only to an agent holding a grant in some Org.
pub(super) async fn listed(auth: &AuthCtx, caller: &McpCaller) -> bool {
    let Some(console) = auth.console.as_deref() else {
        return false;
    };
    matches!(
        console.principal_grants(&caller.principal.did).await,
        Ok(grants) if !grants.is_empty()
    )
}

pub(super) fn schemas() -> Vec<Value> {
    entries()
        .map(|(table, method, path)| {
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
            props.insert(
                "org".into(),
                json!({ "type": "string", "description": "the Org to act in; your home Org when absent" }),
            );
            json!({
                "name": name(table, method, path),
                "description": format!(
                    "{} {}{path} as yourself; the route decides by your grants in the Org, \
                     as over REST.",
                    method.to_uppercase(),
                    table.mount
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

pub(super) async fn call(
    mail: &MailCtx,
    auth: &AuthCtx,
    headers: &HeaderMap,
    tool: &str,
    args: Value,
) -> Outcome {
    let (table, method, path) = route(tool).ok_or_else(|| tool_error("unknown_tool", tool))?;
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
    if let Some(org) = args.get("org").and_then(Value::as_str) {
        request = request.header(TENANT_HEADER, org);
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
        .map_err(|e| Failure::Internal(format!("build route request: {e}")))?;
    let state = Surface(mail.clone(), auth.clone());
    let Ok(response) = (table.router)().with_state(state).oneshot(request).await;
    match unpack(Ok(response)).await? {
        Value::Null => Ok(json!({ "ok": true })),
        v => Ok(v),
    }
}
