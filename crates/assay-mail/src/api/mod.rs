//! HTTP surface, mounted by the engine at `/api/v1/engine/messages`.
//!
//! Every route authenticates the caller as an AgentID principal (machine JWT
//! or human session) and acts as that principal. The admin api-key is refused:
//! it has no identity to send or read as.

use axum::Router;
use axum::extract::{DefaultBodyLimit, FromRef};
use axum::response::Response;
use axum::routing::{get, post, put};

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

pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    MailCtx: FromRef<S>,
    AuthCtx: FromRef<S>,
    AdminApiKeys: FromRef<S>,
{
    Router::new()
        .route("/messages", post(send::send))
        .route(
            "/messages/{id}",
            get(read::get_message).delete(delete::message),
        )
        .route("/messages/{id}/reply", post(send::reply))
        .route("/messages/{id}/ack", post(read::ack))
        .route("/inbox", get(read::inbox))
        .route("/threads/{id}", get(read::thread).delete(delete::thread))
        .route("/directory", get(read::directory))
        .route(
            "/endpoints/{did}",
            put(endpoints::put)
                .get(endpoints::get)
                .delete(endpoints::delete),
        )
        .route("/endpoints/{did}/rotate", post(endpoints::rotate))
        .route("/endpoints/{did}/test", post(endpoints::test))
        .route(
            "/blobs",
            post(blobs::upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/blobs/{id}", get(blobs::download))
        .route(
            "/uploads",
            post(uploads::create)
                .layer(DefaultBodyLimit::max(JSON_BODY_MAX))
                .get(uploads::list),
        )
        .route("/uploads/{id}", get(uploads::status).delete(uploads::abort))
        .route(
            "/uploads/{id}/sign",
            post(uploads::sign).layer(DefaultBodyLimit::max(JSON_BODY_MAX)),
        )
        .route("/uploads/{id}/complete", post(uploads::complete))
        .route("/storage/usage", get(storage::usage))
        .route(
            "/storage/settings",
            get(storage::settings)
                .put(storage::put_settings)
                .layer(DefaultBodyLimit::max(JSON_BODY_MAX)),
        )
        .route("/storage/me", get(storage::me))
        .route(
            "/storage/requests",
            get(storage::requests)
                .post(storage::create_request)
                .layer(DefaultBodyLimit::max(JSON_BODY_MAX)),
        )
        .route("/storage/requests/{id}", get(storage::request))
        .route("/storage/requests/{id}/approve", post(storage::approve))
        .route("/storage/requests/{id}/deny", post(storage::deny))
        .route("/admin/files/metrics", get(admin::metrics))
        .route("/admin/files/rearm-sweeps", post(admin::rearm_sweeps))
        .route("/files", get(storage::files))
        .route("/files/{id}", axum::routing::delete(storage::delete_file))
        .route("/owner/unread", get(owner::unread))
        .route("/owner/agents/{instance_id}/inbox", get(owner::inbox))
        .route(
            "/owner/agents/{instance_id}/threads/{thread_id}",
            get(owner::thread),
        )
        .route(
            "/owner/agents/{instance_id}/messages/{id}",
            get(owner::message),
        )
        .route("/owner/inbox", get(owner_inbox::inbox))
        .route("/owner/messages/{id}", get(owner_inbox::message))
        .route("/owner/messages/{id}/ack", post(owner_inbox::ack))
        .route("/owner/threads/{thread_id}", get(owner_inbox::thread))
        .route("/owner/delivery", get(owner_delivery::list))
        .route("/owner/delivery/{instance_id}", put(owner_delivery::put))
        .route(
            "/owner/delivery/{instance_id}/test",
            post(owner_delivery::test),
        )
        .route(
            "/owner/agents/{instance_id}/contacts",
            get(owner_delivery::contacts),
        )
        .route(
            "/owner/agents/{instance_id}/contacts/{did}/wake",
            put(owner_delivery::set_wake),
        )
        .route("/owner/notifications", get(owner_notifications::list))
        .route(
            "/owner/notifications/read",
            post(owner_notifications::mark_read),
        )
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
