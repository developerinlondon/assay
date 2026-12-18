//! The messages tools. Each runs the same function the REST route runs,
//! as the principal the access token names, so grants, limits and audit are
//! shared with `/api/v1/engine/messages`.

use axum::http::HeaderMap;
use axum::response::Response;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use assay_auth::AuthCtx;

use super::McpCaller;
use super::rpc::{INTERNAL_ERROR, INVALID_PARAMS, RpcError};
use crate::api::read::{self, InboxQuery};
use crate::api::send::{self, Content, SendBody};
use crate::ids::now_secs;
use crate::types::MailCtx;

pub(super) const MAX_RESPONSE_BYTES: usize = 4 << 20;

const READ_UNTRUSTED: [&str; 3] = [
    "message.subject",
    "message.body.content",
    "message.sender.name",
];

pub(super) enum Failure {
    /// Shown to the model as a tool error it can act on.
    Tool(Value),
    Internal(String),
}

pub(super) type Outcome = Result<Value, Failure>;

/// `tools/call`: a tool result, or a protocol error for an unknown tool.
pub async fn call(
    ctx: &MailCtx,
    auth: &AuthCtx,
    caller: &McpCaller,
    headers: &HeaderMap,
    params: &Value,
) -> Result<Value, RpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new(INVALID_PARAMS, "missing tool name"))?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return Err(RpcError::new(INVALID_PARAMS, "arguments must be an object"));
    }
    let me = &caller.principal;
    let outcome = match name {
        "whoami" => Ok(whoami(ctx, auth, caller).await),
        "set_delivery_endpoint" => super::endpoint_tools::set(ctx, me, args).await,
        "get_delivery_endpoint" => super::endpoint_tools::get(ctx, me).await,
        "set_avatar" => super::avatar_tools::set(auth, me, args).await,
        "clear_avatar" => super::avatar_tools::clear(auth, me).await,
        n if super::console_tools::is_console(n) => {
            super::console_tools::call(ctx, auth, headers, n, args).await
        }
        n if super::grant_tools::NAMES.contains(&n) => {
            super::grant_tools::call(auth, caller, n, args).await
        }
        "directory" => unpack(read::directory_as(ctx, auth, me).await).await,
        "upload_file" => super::files::upload(ctx, me, args).await,
        "download_file" => super::files::download(ctx, me, args).await,
        "inbox" => inbox(ctx, caller, args).await,
        "read" => match parse::<IdArgs>(args) {
            Ok(a) => unpack(read::message_as(ctx, auth, me, &a.id).await)
                .await
                .map(|m| json!({ "message": m, "untrusted_fields": READ_UNTRUSTED })),
            Err(f) => Err(f),
        },
        "send" => send(ctx, auth, caller, args).await,
        "reply" => reply(ctx, auth, caller, args).await,
        "ack" => match parse::<AckArgs>(args) {
            Ok(a) => {
                let body = read::AckBody {
                    outcome: a.outcome,
                    reason: a.reason,
                };
                unpack(read::ack_as(ctx, me, &a.id, body).await).await
            }
            Err(f) => Err(f),
        },
        other if super::storage::tools().iter().any(|t| t["name"] == other) => {
            match super::storage::call(ctx, me, other, args).await {
                Some(outcome) => outcome,
                None => unreachable_tool(other),
            }
        }
        other => {
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!("unknown tool: {other}"),
            ));
        }
    };
    match outcome {
        Ok(value) => Ok(tool_result(value, false)),
        Err(Failure::Tool(value)) => Ok(tool_result(value, true)),
        Err(Failure::Internal(why)) => Err(RpcError::new(INTERNAL_ERROR, why)),
    }
}

fn tool_result(value: Value, is_error: bool) -> Value {
    let mut result = json!({
        "content": [{ "type": "text", "text": value.to_string() }],
        "isError": is_error,
    });
    if !is_error {
        result["structuredContent"] = value;
    }
    result
}

fn unreachable_tool(name: &str) -> Outcome {
    Err(tool_error("unknown_tool", name))
}

pub(crate) fn tool_error(code: &str, description: &str) -> Failure {
    Failure::Tool(json!({ "error": code, "error_description": description }))
}

pub(crate) fn parse<T: DeserializeOwned>(args: Value) -> Result<T, Failure> {
    serde_json::from_value(args).map_err(|e| tool_error("invalid_arguments", &e.to_string()))
}

/// A mail response as tool output: 2xx is the result, 4xx a tool error the
/// model can correct, 5xx a protocol error.
pub(super) async fn unpack(result: Result<Response, Box<Response>>) -> Outcome {
    let response = result.unwrap_or_else(|r| *r);
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
        .await
        .map_err(|e| Failure::Internal(format!("read mail response: {e}")))?;
    let mut body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(body);
    }
    if status.is_server_error() {
        let why = body["error_description"].as_str().unwrap_or("server error");
        return Err(Failure::Internal(why.to_string()));
    }
    if !body.is_object() {
        body = json!({ "error": "request_failed" });
    }
    body["status"] = json!(status.as_u16());
    Err(Failure::Tool(body))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdArgs {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AckArgs {
    id: String,
    outcome: Option<String>,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InboxArgs {
    limit: Option<i64>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
struct SendArgs {
    to: String,
    #[serde(flatten)]
    content: Content,
}

#[derive(Deserialize)]
struct ReplyArgs {
    id: String,
    #[serde(flatten)]
    content: Content,
}

async fn whoami(ctx: &MailCtx, auth: &AuthCtx, caller: &McpCaller) -> Value {
    let c = &caller.claims;
    let a2a = read::a2a_url(ctx.base(), &caller.principal.did);
    let persona = read::persona(auth, &caller.principal.tenant_id, &caller.principal.did).await;
    json!({
        "persona": persona,
        "a2a_url": a2a,
        "card_url": a2a.as_ref().map(|u| u.replace("/a2a", "/agent-card.json")),
        "did": caller.principal.did,
        "name": caller.principal.name,
        "kind": caller.principal.kind_str(),
        "tenant_id": c.tenant_id,
        "instance_id": c.instance_id,
        "blueprint_id": c.blueprint_id,
        "client_id": c.client_id,
        "scopes": c.scope.split_whitespace().collect::<Vec<_>>(),
    })
}

async fn inbox(ctx: &MailCtx, caller: &McpCaller, args: Value) -> Outcome {
    let a: InboxArgs = parse(args)?;
    let query = InboxQuery {
        limit: a.limit,
        cursor: a.cursor,
    };
    let mut page =
        unpack(read::inbox_as(ctx, &caller.principal, query, crate::types::View::Agent).await)
            .await?;
    page["untrusted_fields"] = json!(["messages[].subject"]);
    Ok(page)
}

/// Fixed window per instance, counted before the grant check so refused
/// sends cannot be used to probe without limit.
fn within_send_limit(ctx: &MailCtx, caller: &McpCaller) -> Result<(), Failure> {
    let window = ctx.limits.rate_window_secs;
    if ctx.instance_limiter.allow(
        &caller.claims.instance_id,
        ctx.limits.rate_limit_per_instance,
        window as f64,
        now_secs(),
    ) {
        return Ok(());
    }
    Err(Failure::Tool(json!({
        "error": "rate_limited",
        "error_description": "this agent is sending too fast; retry later",
        "retry_after_secs": window,
        "status": 429,
    })))
}

async fn send(ctx: &MailCtx, auth: &AuthCtx, caller: &McpCaller, args: Value) -> Outcome {
    let a: SendArgs = parse(args)?;
    within_send_limit(ctx, caller)?;
    let to = a.to.trim().to_string();
    let (to_did, to_name) = if to.starts_with("did:") {
        (Some(to), None)
    } else {
        (None, Some(to))
    };
    let body = SendBody {
        to_did,
        to_name,
        content: a.content,
    };
    unpack(send::send_as(ctx, auth, &caller.principal, body, "mcp").await).await
}

async fn reply(ctx: &MailCtx, auth: &AuthCtx, caller: &McpCaller, args: Value) -> Outcome {
    let a: ReplyArgs = parse(args)?;
    within_send_limit(ctx, caller)?;
    unpack(send::reply_as(ctx, auth, &caller.principal, &a.id, a.content, "mcp").await).await
}

/// `tools/list`, in a fixed order; the console tools only when `console`.
pub fn list(console: bool) -> Value {
    let mut tools = super::schema::tools();
    if console {
        tools.extend(super::console_tools::schemas());
    }
    json!({ "tools": tools })
}
