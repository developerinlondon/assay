//! A2A v1.0 JSON-RPC endpoint, one per DID: `POST /{tenant}/{slug}/a2a`.
//! The path names the recipient; the credential names the caller. Every
//! send goes through [`crate::deliver::deliver`], like REST and MCP.

use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRef, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::Value;

use assay_auth::AuthCtx;
use assay_auth::agent_identity::AGENT_DID_DOMAIN;
use assay_auth::state::AdminApiKeys;

use crate::principal::{Principal, caller_principal, internal_issuer_asserts, resolve_did};
use crate::types::MailCtx;

mod methods;
mod push;
pub mod render;
pub mod rpc;

use rpc::RpcError;

pub const PROTOCOL_VERSION: &str = "1.0";
const VERSION_HEADER: &str = "a2a-version";

pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    MailCtx: FromRef<S>,
    AuthCtx: FromRef<S>,
    AdminApiKeys: FromRef<S>,
{
    Router::new().route("/{tenant}/{slug}/a2a", post(handle).get(method_not_allowed))
}

async fn method_not_allowed() -> Response {
    let mut r = StatusCode::METHOD_NOT_ALLOWED.into_response();
    r.headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("POST"));
    r
}

/// Who is calling, and the DID named by the path.
pub(crate) struct Call<'a> {
    pub ctx: &'a MailCtx,
    pub auth: &'a AuthCtx,
    pub caller: Principal,
    pub path_did: String,
    /// `None` when the path DID is not a live principal.
    pub target: Option<Principal>,
}

/// Engine machine JWTs and sessions go through the shared caller check; any
/// other bearer is tried as an MCP OAuth access token.
async fn authenticate(
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
) -> Result<Principal, Box<Response>> {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("bearer "));
    let oauth_configured = auth.oidc_provider.as_ref().is_some_and(|p| p.mcp.is_some());
    if bearer
        && oauth_configured
        && !internal_issuer_asserts(headers, auth)
        && !keys_match(keys, headers)
    {
        return crate::mcp::authenticate(auth, headers)
            .await
            .map(|c| c.principal);
    }
    caller_principal(headers, auth, keys).await
}

fn keys_match(keys: &AdminApiKeys, headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' ').map(|(_, t)| t.trim()))
        .is_some_and(|t| keys.enabled() && keys.check(t))
}

/// A browser may call only from the engine's own public origin, so a
/// session cookie cannot be used cross-site; non-browser clients send no
/// `Origin` and pass.
fn origin_allowed(ctx: &MailCtx, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let expected = url::Url::parse(ctx.base())
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default();
    origin.to_str().is_ok_and(|o| o == expected)
}

fn version_ok(headers: &HeaderMap, query: &[(String, String)]) -> bool {
    let header = headers
        .get(VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    let param = query
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("A2A-Version"))
        .map(|(_, v)| v.trim());
    header.or(param) == Some(PROTOCOL_VERSION)
}

async fn handle(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    Path((tenant, slug)): Path<(String, String)>,
    Query(query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !origin_allowed(&ctx, &headers) {
        return rpc::reply(
            StatusCode::FORBIDDEN,
            &RpcError::invalid_params("origin not allowed").body(Value::Null),
        );
    }
    let caller = match authenticate(&auth, &keys, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let request = match rpc::parse(&body) {
        Ok(r) => r,
        Err(r) => return *r,
    };
    let Some(id) = request.id.clone() else {
        return StatusCode::ACCEPTED.into_response();
    };
    if !version_ok(&headers, &query) {
        return rpc::failure(id, &RpcError::version());
    }
    let path_did = format!("did:web:{AGENT_DID_DOMAIN}:{tenant}:{slug}");
    let target = match resolve_did(&auth, &path_did).await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "a2a: resolve path DID");
            return rpc::failure(id, &RpcError::internal());
        }
    };
    let call = Call {
        ctx: &ctx,
        auth: &auth,
        caller,
        path_did,
        target,
    };
    match dispatch(&call, &request.method, &request.params).await {
        Ok(result) => rpc::success(id, result),
        Err(err) => rpc::failure(id, &err),
    }
}

async fn dispatch(call: &Call<'_>, method: &str, params: &Value) -> Result<Value, RpcError> {
    match method {
        "SendMessage" => methods::send_message(call, params).await,
        "GetTask" => methods::get_task(call, params).await,
        "ListTasks" => methods::list_tasks(call, params).await,
        "CancelTask" => methods::cancel_task(call, params).await,
        "CreateTaskPushNotificationConfig" => push::create(call, params).await,
        "GetTaskPushNotificationConfig" => push::get(call, params).await,
        "ListTaskPushNotificationConfigs" => push::list(call, params).await,
        "DeleteTaskPushNotificationConfig" => push::delete(call, params).await,
        "SendStreamingMessage" | "SubscribeToTask" => {
            Err(RpcError::unsupported("streaming is not supported"))
        }
        "GetExtendedAgentCard" => Err(RpcError::extended_card()),
        other => Err(RpcError::method_not_found(other)),
    }
}
