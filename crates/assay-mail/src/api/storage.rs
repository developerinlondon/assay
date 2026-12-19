//! Storage routes (§9.4, §9.5, §10). The credential type alone picks the
//! branch (N3): a console session or a personal access token is the owner
//! branch, checked by `caller()` for the tenant and scope; anything else is
//! the agent branch, which sees only its own files and usage.

use axum::Json;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::Value;

use assay_auth::console::routes::{Access, Caller, Scope, caller};

use super::endpoints::Req;
use crate::files::error::{FileError, FileResult};
use crate::files::storage;
use crate::store::file_sql::Scope as FileScope;

const PAT_PREFIX: &str = assay_auth::console::routes::owner::PAT_PREFIX;

/// A PAT, or a session cookie with no bearer token at all.
pub(crate) fn owner_credential(headers: &HeaderMap) -> bool {
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        });
    match bearer {
        Some(token) => token.trim().starts_with(PAT_PREFIX),
        None => headers.contains_key(axum::http::header::COOKIE),
    }
}

fn reply(r: FileResult<Value>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.response(),
    }
}

async fn as_owner(req: &Req, scope: Scope) -> Result<Caller, Box<Response>> {
    caller(&req.headers, &req.auth, &req.keys, Access::Manage(scope)).await
}

async fn body<T: serde::de::DeserializeOwned>(b: axum::body::Body) -> Result<T, Box<Response>> {
    super::uploads::read_json(b).await
}

macro_rules! tri {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(r) => return *r,
        }
    };
}

#[derive(Debug, Default, Deserialize)]
pub struct UsageQuery {
    did: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

pub(super) async fn usage(req: Req, Query(q): Query<UsageQuery>) -> Response {
    let o = tri!(as_owner(&req, Scope::StorageRead).await);
    reply(
        storage::usage(
            &req.ctx,
            &o.tenant_id,
            q.did.as_deref(),
            q.limit.unwrap_or(50),
            q.cursor.as_deref(),
        )
        .await,
    )
}

pub(super) async fn settings(req: Req) -> Response {
    let o = tri!(as_owner(&req, Scope::StorageRead).await);
    reply(storage::settings_view(&req.ctx, &o.tenant_id).await)
}

pub(super) async fn put_settings(req: Req, b: axum::body::Body) -> Response {
    let o = tri!(as_owner(&req, Scope::StorageWrite).await);
    let b = tri!(body(b).await);
    reply(storage::put_settings(&req.ctx, &o.tenant_id, &o.actor(), b).await)
}

#[derive(Debug, Default, Deserialize)]
pub struct StateQuery {
    state: Option<String>,
}

pub(super) async fn requests(req: Req, Query(q): Query<StateQuery>) -> Response {
    if !owner_credential(&req.headers) {
        return FileError::new(403, "forbidden", "only the tenant owner lists requests").response();
    }
    let o = tri!(as_owner(&req, Scope::StorageRead).await);
    reply(storage::list_requests(&req.ctx, &o.tenant_id, q.state.as_deref()).await)
}

pub(super) async fn create_request(req: Req, b: axum::body::Body) -> Response {
    if owner_credential(&req.headers) {
        return FileError::new(
            403,
            "forbidden",
            "agents ask for more storage; owners set it",
        )
        .response();
    }
    let me = tri!(req.caller().await);
    let b = tri!(body(b).await);
    match storage::create_request(&req.ctx, &me, b).await {
        Ok(v) => (axum::http::StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => e.response(),
    }
}

pub(super) async fn request(req: Req, Path(id): Path<String>) -> Response {
    let o = tri!(as_owner(&req, Scope::StorageRead).await);
    reply(
        storage::get_request(&req.ctx, &o.tenant_id, &id)
            .await
            .map(|r| serde_json::json!({ "request": r, "untrusted_fields": ["request.reason"] })),
    )
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveBody {
    cap_bytes: Option<i64>,
}

pub(super) async fn approve(req: Req, Path(id): Path<String>, b: axum::body::Body) -> Response {
    let o = tri!(as_owner(&req, Scope::StorageWrite).await);
    let b: ApproveBody = tri!(body(b).await);
    let cap = b.cap_bytes;
    reply(storage::approve(&req.ctx, &o.tenant_id, &o.actor(), &id, cap).await)
}

pub(super) async fn deny(req: Req, Path(id): Path<String>) -> Response {
    let o = tri!(as_owner(&req, Scope::StorageWrite).await);
    reply(storage::deny(&req.ctx, &o.tenant_id, &o.actor(), &id).await)
}

pub(super) async fn me(req: Req) -> Response {
    let me = tri!(req.caller().await);
    reply(storage::me(&req.ctx, &me).await)
}

#[derive(Debug, Default, Deserialize)]
pub struct FilesQuery {
    did: Option<String>,
    state: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

pub(super) async fn files(req: Req, Query(q): Query<FilesQuery>) -> Response {
    let limit = q.limit.unwrap_or(50);
    if owner_credential(&req.headers) {
        let o = tri!(as_owner(&req, Scope::StorageRead).await);
        let mail_read = o.session_id().is_some() || as_owner(&req, Scope::MailRead).await.is_ok();
        let scope = FileScope {
            tenant_id: &o.tenant_id,
            uploader_did: q.did.as_deref(),
        };
        return reply(
            storage::list_files(
                &req.ctx,
                scope,
                q.state.as_deref(),
                q.cursor.as_deref(),
                limit,
                mail_read,
            )
            .await,
        );
    }
    let me = tri!(req.caller().await);
    if q.did.as_deref().is_some_and(|d| d != me.did) {
        return FileError::new(403, "forbidden", "an agent lists only its own files").response();
    }
    let scope = FileScope {
        tenant_id: &me.tenant_id,
        uploader_did: Some(&me.did),
    };
    reply(
        storage::list_files(
            &req.ctx,
            scope,
            q.state.as_deref(),
            q.cursor.as_deref(),
            limit,
            true,
        )
        .await,
    )
}

#[derive(Debug, Default, Deserialize)]
pub struct DeleteQuery {
    force: Option<bool>,
}

pub(super) async fn delete_file(
    req: Req,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> Response {
    let force = q.force.unwrap_or(false);
    if owner_credential(&req.headers) {
        let o = tri!(as_owner(&req, Scope::StorageWrite).await);
        let mail_read = o.session_id().is_some() || as_owner(&req, Scope::MailRead).await.is_ok();
        let scope = FileScope {
            tenant_id: &o.tenant_id,
            uploader_did: None,
        };
        return reply(
            storage::delete_file(&req.ctx, scope, &o.actor(), &id, force, mail_read).await,
        );
    }
    let me = tri!(req.caller().await);
    let scope = FileScope {
        tenant_id: &me.tenant_id,
        uploader_did: Some(&me.did),
    };
    reply(storage::delete_file(&req.ctx, scope, &me.did, &id, force, true).await)
}
