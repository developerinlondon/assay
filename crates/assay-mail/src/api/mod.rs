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

pub(crate) mod blobs;
pub(crate) mod endpoints;
pub mod envelope;
pub mod error;
pub(crate) mod owner;
pub(crate) mod read;
pub(crate) mod send;

pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    MailCtx: FromRef<S>,
    AuthCtx: FromRef<S>,
    AdminApiKeys: FromRef<S>,
{
    Router::new()
        .route("/messages", post(send::send))
        .route("/messages/{id}", get(read::get_message))
        .route("/messages/{id}/reply", post(send::reply))
        .route("/messages/{id}/ack", post(read::ack))
        .route("/inbox", get(read::inbox))
        .route("/threads/{id}", get(read::thread))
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
