//! HTTP surface, mounted by the engine at `/api/v1/engine/messages`.
//!
//! Every route authenticates the caller as an AgentID principal (machine JWT
//! or human session) and acts as that principal. The admin api-key is refused:
//! it has no identity to send or read as.

use axum::extract::DefaultBodyLimit;
use axum::response::Response;

use assay_auth::AuthCtx;
use assay_auth::state::AdminApiKeys;

use crate::types::MailCtx;

pub(crate) mod admin;
pub(crate) mod blobs;
pub mod delete;
pub(crate) mod endpoints;
pub mod envelope;
pub mod error;
pub(crate) mod owner;
pub(crate) mod owner_common;
pub(crate) mod owner_delivery;
pub(crate) mod owner_inbox;
pub(crate) mod owner_notifications;
pub(crate) mod read;
pub(crate) mod send;
pub(crate) mod storage;
pub(crate) mod uploads;

/// JSON bodies on the files routes (§5).
pub const JSON_BODY_MAX: usize = 64 * 1024;

assay_auth::route_table! {
    [MailCtx, AuthCtx, AdminApiKeys]
    post "/messages" => send::send,
    get "/messages/{id}" => read::get_message,
    delete "/messages/{id}" => delete::message,
    post "/messages/{id}/reply" => send::reply,
    post "/messages/{id}/ack" => read::ack,
    get "/inbox" => read::inbox,
    get "/threads/{id}" => read::thread,
    delete "/threads/{id}" => delete::thread,
    get "/directory" => read::directory,
    put "/endpoints/{did}" => endpoints::put,
    get "/endpoints/{did}" => endpoints::get,
    delete "/endpoints/{did}" => endpoints::delete,
    post "/endpoints/{did}/rotate" => endpoints::rotate,
    post "/endpoints/{did}/test" => endpoints::test,
    post "/blobs" => blobs::upload [DefaultBodyLimit::disable()],
    get "/blobs/{id}" => blobs::download,
    post "/uploads" => uploads::create [DefaultBodyLimit::max(JSON_BODY_MAX)],
    get "/uploads" => uploads::list,
    get "/uploads/{id}" => uploads::status,
    delete "/uploads/{id}" => uploads::abort,
    post "/uploads/{id}/sign" => uploads::sign [DefaultBodyLimit::max(JSON_BODY_MAX)],
    post "/uploads/{id}/complete" => uploads::complete,
    get "/storage/usage" => storage::usage,
    get "/storage/settings" => storage::settings [DefaultBodyLimit::max(JSON_BODY_MAX)],
    put "/storage/settings" => storage::put_settings [DefaultBodyLimit::max(JSON_BODY_MAX)],
    get "/storage/me" => storage::me,
    get "/storage/requests" => storage::requests [DefaultBodyLimit::max(JSON_BODY_MAX)],
    post "/storage/requests" => storage::create_request [DefaultBodyLimit::max(JSON_BODY_MAX)],
    get "/storage/requests/{id}" => storage::request,
    post "/storage/requests/{id}/approve" => storage::approve,
    post "/storage/requests/{id}/deny" => storage::deny,
    get "/admin/files/metrics" => admin::metrics,
    post "/admin/files/rearm-sweeps" => admin::rearm_sweeps,
    get "/files" => storage::files,
    delete "/files/{id}" => storage::delete_file,
    get "/owner/unread" => owner::unread,
    get "/owner/agents/{instance_id}/inbox" => owner::inbox,
    get "/owner/agents/{instance_id}/threads/{thread_id}" => owner::thread,
    get "/owner/agents/{instance_id}/messages/{id}" => owner::message,
    get "/owner/inbox" => owner_inbox::inbox,
    get "/owner/messages/{id}" => owner_inbox::message,
    post "/owner/messages/{id}/ack" => owner_inbox::ack,
    get "/owner/threads/{thread_id}" => owner_inbox::thread,
    get "/owner/delivery" => owner_delivery::list,
    put "/owner/delivery/{instance_id}" => owner_delivery::put,
    post "/owner/delivery/{instance_id}/test" => owner_delivery::test,
    get "/owner/agents/{instance_id}/contacts" => owner_delivery::contacts,
    put "/owner/agents/{instance_id}/contacts/{did}/wake" => owner_delivery::set_wake,
    get "/owner/notifications" => owner_notifications::list,
    post "/owner/notifications/read" => owner_notifications::mark_read,
}

/// Middleware for the messages mount: refuses a browser request from a
/// foreign `Origin` unless it carries a bearer token, so a session cookie
/// works only from the engine's own origin or a configured console origin.
/// Requests with no `Origin` (every non-browser client) pass. Mount with
/// `axum::middleware::from_fn_with_state(mail_ctx, origin_guard)`.
pub async fn origin_guard(
    axum::extract::State(ctx): axum::extract::State<MailCtx>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let headers = request.headers();
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("bearer "));
    let foreign = headers
        .get(axum::http::header::ORIGIN)
        .is_some_and(|o| !o.to_str().is_ok_and(|o| ctx.origin_allowed(o)));
    if foreign && !bearer {
        return *error::api_error(error::ApiError::Forbidden, "origin not allowed");
    }
    next.run(request).await
}

pub(crate) fn flatten(result: Result<Response, Box<Response>>) -> Response {
    result.unwrap_or_else(|response| *response)
}
