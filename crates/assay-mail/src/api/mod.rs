//! HTTP surface, mounted by the engine at `/api/v1/engine/mail`.
//!
//! Every route authenticates the caller as an AgentID principal (machine JWT
//! or human session) and acts as that principal. The admin api-key is refused:
//! it has no identity to send or read as.

use axum::Router;
use axum::extract::FromRef;
use axum::response::Response;
use axum::routing::{get, post};

use assay_auth::AuthCtx;
use assay_auth::state::AdminApiKeys;

use crate::types::MailCtx;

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

pub(crate) fn flatten(result: Result<Response, Box<Response>>) -> Response {
    result.unwrap_or_else(|response| *response)
}
