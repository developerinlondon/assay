//! HTTP surface, mounted by the engine at `/api/v1/engine/messages`.
//!
//! Every route authenticates the caller as a NeutronID principal (machine JWT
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
    post "/messages" => send::send ["self"],
    get "/messages/{id}" => read::get_message ["self"],
    delete "/messages/{id}" => delete::message ["mail.delete"],
    post "/messages/{id}/reply" => send::reply ["self"],
    post "/messages/{id}/ack" => read::ack ["self"],
    get "/inbox" => read::inbox ["self"],
    get "/threads/{id}" => read::thread ["self"],
    delete "/threads/{id}" => delete::thread ["mail.delete"],
    get "/directory" => read::directory ["self"],
    put "/endpoints/{did}" => endpoints::put ["self"],
    get "/endpoints/{did}" => endpoints::get ["self"],
    delete "/endpoints/{did}" => endpoints::delete ["self"],
    post "/endpoints/{did}/rotate" => endpoints::rotate ["self"],
    post "/endpoints/{did}/test" => endpoints::test ["self"],
    post "/blobs" => blobs::upload ["self"] [DefaultBodyLimit::disable()],
    get "/blobs/{id}" => blobs::download ["self"],
    post "/uploads" => uploads::create ["self"] [DefaultBodyLimit::max(JSON_BODY_MAX)],
    get "/uploads" => uploads::list ["self"],
    get "/uploads/{id}" => uploads::status ["self"],
    delete "/uploads/{id}" => uploads::abort ["self"],
    post "/uploads/{id}/sign" => uploads::sign ["self"] [DefaultBodyLimit::max(JSON_BODY_MAX)],
    post "/uploads/{id}/complete" => uploads::complete ["self"],
    get "/storage/usage" => storage::usage ["storage.read"],
    get "/storage/settings" => storage::settings ["storage.read"] [DefaultBodyLimit::max(JSON_BODY_MAX)],
    put "/storage/settings" => storage::put_settings ["storage.write"] [DefaultBodyLimit::max(JSON_BODY_MAX)],
    get "/storage/me" => storage::me ["self"],
    get "/storage/requests" => storage::requests ["storage.read"] [DefaultBodyLimit::max(JSON_BODY_MAX)],
    post "/storage/requests" => storage::create_request ["self"] [DefaultBodyLimit::max(JSON_BODY_MAX)],
    get "/storage/requests/{id}" => storage::request ["storage.read"],
    post "/storage/requests/{id}/approve" => storage::approve ["storage.write"],
    post "/storage/requests/{id}/deny" => storage::deny ["storage.write"],
    get "/admin/files/metrics" => admin::metrics ["open"],
    post "/admin/files/rearm-sweeps" => admin::rearm_sweeps ["open"],
    get "/files" => storage::files ["storage.read"],
    delete "/files/{id}" => storage::delete_file ["files.delete"],
    get "/owner/unread" => owner::unread ["mail.read"],
    get "/owner/agents/{instance_id}/inbox" => owner::inbox ["mail.read"],
    get "/owner/agents/{instance_id}/threads/{thread_id}" => owner::thread ["mail.read"],
    get "/owner/agents/{instance_id}/messages/{id}" => owner::message ["mail.read"],
    get "/owner/inbox" => owner_inbox::inbox ["mail.read"],
    get "/owner/messages/{id}" => owner_inbox::message ["mail.read"],
    post "/owner/messages/{id}/ack" => owner_inbox::ack ["mail.manage"],
    get "/owner/threads/{thread_id}" => owner_inbox::thread ["mail.read"],
    get "/owner/delivery" => owner_delivery::list ["mail.read"],
    put "/owner/delivery/{instance_id}" => owner_delivery::put ["mail.manage"],
    post "/owner/delivery/{instance_id}/test" => owner_delivery::test ["mail.manage"],
    get "/owner/agents/{instance_id}/contacts" => owner_delivery::contacts ["mail.read"],
    put "/owner/agents/{instance_id}/contacts/{did}/wake" => owner_delivery::set_wake ["mail.manage"],
    get "/owner/notifications" => owner_notifications::list ["notifications.read"],
    post "/owner/notifications/read" => owner_notifications::mark_read ["notifications.read"],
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
