//! `POST /messages` and `POST /messages/{id}/reply`.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use assay_auth::AuthCtx;
use assay_auth::state::AdminApiKeys;

use super::error::{ApiError, api_error, api_error_code, internal, rate_limited};
use super::flatten;
use crate::deliver::{Accepted, Outgoing, Placement, SendError, deliver, deny};
use crate::parts::{self, Part, PartError, media_type_for_format};
use crate::principal::{Principal, caller_principal, parse_did, resolve_did, tenant_principals};
use crate::types::{BODY_FORMATS, KINDS, MIN_TTL_SECS, MailCtx};

const MAX_SUBJECT_CHARS: usize = 256;
pub(crate) const MAX_KEY_CHARS: usize = 128;

#[derive(Debug, Deserialize)]
pub struct SendBody {
    /// Recipient DID. Exactly one of `to_did` / `to_name` is required.
    pub(crate) to_did: Option<String>,
    /// Recipient name from `GET /directory`, resolved inside the sender's tenant.
    pub(crate) to_name: Option<String>,
    #[serde(flatten)]
    pub(crate) content: Content,
}

#[derive(Debug, Deserialize)]
pub struct Content {
    #[serde(default = "default_kind")]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) subject: Option<String>,
    /// Shorthand for one text part. Exactly one of `body` / `parts`.
    #[serde(default)]
    pub(crate) body: Option<String>,
    #[serde(default = "default_format")]
    pub(crate) body_format: String,
    /// A2A v1.0 parts.
    #[serde(default)]
    pub(crate) parts: Option<Vec<Value>>,
    #[serde(default)]
    pub(crate) idempotency_key: Option<String>,
    /// Seconds until the message expires; capped at the configured default.
    #[serde(default)]
    pub(crate) ttl_secs: Option<u64>,
    /// On a reply from a task's recipient: the task now needs the sender's input.
    #[serde(default)]
    pub(crate) input_required: bool,
}

fn default_kind() -> String {
    "message".to_string()
}

fn default_format() -> String {
    "text".to_string()
}

pub(crate) fn part_error(e: PartError) -> SendError {
    match e {
        PartError::Invalid(why) => SendError::Invalid(why),
        PartError::TooLarge(why) => SendError::TooLarge(why),
    }
}

/// Validate the content and turn it into parts.
pub(crate) fn content_parts(content: &Content, ctx: &MailCtx) -> Result<Vec<Part>, SendError> {
    if !KINDS.contains(&content.kind.as_str()) {
        return Err(SendError::Invalid(format!(
            "kind must be one of {}",
            KINDS.join(", ")
        )));
    }
    if content
        .subject
        .as_deref()
        .is_some_and(|s| s.chars().count() > MAX_SUBJECT_CHARS)
    {
        return Err(SendError::Invalid(format!(
            "subject exceeds {MAX_SUBJECT_CHARS} characters"
        )));
    }
    if content.ttl_secs.is_some_and(|t| t < MIN_TTL_SECS) {
        return Err(SendError::Invalid(format!(
            "ttl_secs must be at least {MIN_TTL_SECS}"
        )));
    }
    let key = content.idempotency_key.as_deref();
    if key.is_some_and(|k| k.is_empty() || k.chars().count() > MAX_KEY_CHARS) {
        return Err(SendError::Invalid(format!(
            "idempotency_key must be 1-{MAX_KEY_CHARS} characters"
        )));
    }
    match (&content.body, &content.parts) {
        (Some(body), None) => {
            if !BODY_FORMATS.contains(&content.body_format.as_str()) {
                return Err(SendError::Invalid(format!(
                    "body_format must be one of {}",
                    BODY_FORMATS.join(", ")
                )));
            }
            if body.len() > ctx.limits.max_body_bytes {
                return Err(SendError::TooLarge(format!(
                    "body exceeds {} bytes",
                    ctx.limits.max_body_bytes
                )));
            }
            Ok(vec![Part::text(
                body,
                media_type_for_format(&content.body_format),
            )])
        }
        (None, Some(values)) => {
            parts::parse_all(values, &ctx.limits, &ctx.blob_origins()).map_err(part_error)
        }
        _ => Err(SendError::Invalid(
            "provide exactly one of body or parts".into(),
        )),
    }
}

/// Fill blob references from the blob record. Only the uploader may
/// reference a blob; anything else is refused as if the id were wrong.
pub(crate) async fn bind_blobs(
    ctx: &MailCtx,
    sender: &Principal,
    parts: &mut [Part],
) -> Result<(), SendError> {
    for part in parts.iter_mut().filter(|p| p.blob_id.is_some()) {
        let id = part.blob_id.clone().unwrap_or_default();
        let blob = ctx
            .store
            .get_blob(&id, false)
            .await
            .map_err(|e| SendError::Internal(format!("load blob: {e}")))?
            .filter(|b| b.uploader_did == sender.did)
            .ok_or_else(|| SendError::Invalid("unknown blob reference".into()))?;
        part.url = Some(format!("{}{}{}", ctx.base(), parts::BLOB_PATH, blob.id));
        part.sha256 = Some(blob.sha256);
        part.size_bytes = blob.size_bytes;
        part.media_type = part.media_type.take().or(Some(blob.media_type));
        part.filename = part.filename.take().or(blob.filename);
    }
    Ok(())
}

pub(crate) fn error_response(e: SendError) -> Box<Response> {
    match e {
        SendError::Invalid(why) => api_error(ApiError::BadRequest, &why),
        SendError::NotFound(why) => api_error(ApiError::NotFound, why),
        SendError::NotReachable => api_error(ApiError::Forbidden, "recipient not reachable"),
        SendError::HopLimit { depth, cap } => api_error_code(
            ApiError::Unprocessable,
            "hop_limit_exceeded",
            &format!("reply chain is already {depth} hops deep (cap {cap})"),
        ),
        SendError::RateLimited { retry_after } => rate_limited(retry_after),
        SendError::TooLarge(why) => api_error(ApiError::PayloadTooLarge, &why),
        SendError::IdempotencyReused => api_error_code(
            ApiError::Conflict,
            "idempotency_key_reused",
            "this idempotency_key was already used for a different message",
        ),
        SendError::TaskClosed => api_error_code(
            ApiError::Conflict,
            "task_closed",
            "the task is finished; start a new one",
        ),
        SendError::Internal(why) => internal(&why, &anyhow::anyhow!("send failed")),
    }
}

pub(crate) async fn resolve_recipient(
    ctx: &MailCtx,
    auth: &AuthCtx,
    sender: &Principal,
    to_did: Option<&str>,
    to_name: Option<&str>,
    source: &'static str,
) -> Result<Principal, Box<Response>> {
    match (to_did, to_name) {
        (Some(did), None) => {
            let found = resolve_did(auth, did)
                .await
                .map_err(|e| internal("resolve recipient", &e))?;
            if let Some(found) = found {
                return Ok(found);
            }
            // Outside the sender's own tenant, "no such DID" must look the
            // same as "not granted", or the status code maps who exists.
            if parse_did(did).is_some_and(|(tenant, _)| tenant == sender.tenant_id) {
                return Err(api_error(ApiError::NotFound, "recipient not found"));
            }
            Err(error_response(
                deny(ctx, auth, sender, "(unresolved)", source).await,
            ))
        }
        (None, Some(name)) => resolve_by_name(auth, sender, name).await,
        _ => Err(api_error(
            ApiError::BadRequest,
            "provide exactly one of to_did or to_name",
        )),
    }
}

async fn resolve_by_name(
    auth: &AuthCtx,
    sender: &Principal,
    name: &str,
) -> Result<Principal, Box<Response>> {
    let mut matches: Vec<Principal> = tenant_principals(auth, &sender.tenant_id)
        .await
        .map_err(|e| internal("list tenant principals", &e))?
        .into_iter()
        .filter(|p| p.did != sender.did)
        .filter(|p| {
            p.name.eq_ignore_ascii_case(name)
                || parse_did(&p.did).is_some_and(|(_, slug)| slug == name)
        })
        .collect();
    match matches.len() {
        0 => Err(api_error(
            ApiError::NotFound,
            "no principal with that name in your tenant",
        )),
        1 => Ok(matches.remove(0)),
        _ => Err(api_error_code(
            ApiError::Conflict,
            "ambiguous_recipient",
            "several principals share that name; send by to_did",
        )),
    }
}

pub(crate) fn accepted(a: &Accepted) -> Response {
    let status = if a.duplicate {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    let m = &a.stored.message;
    (
        status,
        Json(json!({
            "id": m.id,
            "thread_id": m.thread_id,
            "task_id": m.task_id,
            "task_state": a.stored.task.state,
            "recipient_did": m.recipient_did,
            "state": a.stored.delivery.state,
            "duplicate": a.duplicate,
        })),
    )
        .into_response()
}

pub(super) async fn send(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<SendBody>,
) -> Response {
    flatten(send_inner(&ctx, &auth, &keys, &headers, body).await)
}

async fn send_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: SendBody,
) -> Result<Response, Box<Response>> {
    let sender = caller_principal(headers, auth, keys).await?;
    send_as(ctx, auth, &sender, body, "rest").await
}

fn outgoing<'a>(
    sender: &'a Principal,
    recipient: &'a Principal,
    content: Content,
    parts: Vec<Part>,
    subject: String,
    placement: Placement<'a>,
    source: &'static str,
) -> Outgoing<'a> {
    Outgoing {
        sender,
        recipient,
        kind: content.kind,
        subject,
        parts,
        placement,
        idempotency_key: content.idempotency_key,
        message_ref: None,
        ttl_secs: content.ttl_secs,
        input_required: content.input_required,
        source,
    }
}

/// Send as `sender`, an already-authenticated principal.
pub(crate) async fn send_as(
    ctx: &MailCtx,
    auth: &AuthCtx,
    sender: &Principal,
    body: SendBody,
    source: &'static str,
) -> Result<Response, Box<Response>> {
    let mut parts = content_parts(&body.content, ctx).map_err(error_response)?;
    let recipient = resolve_recipient(
        ctx,
        auth,
        sender,
        body.to_did.as_deref(),
        body.to_name.as_deref(),
        source,
    )
    .await?;
    bind_blobs(ctx, sender, &mut parts)
        .await
        .map_err(error_response)?;
    let subject = body.content.subject.clone().unwrap_or_default();
    let out = outgoing(
        sender,
        &recipient,
        body.content,
        parts,
        subject,
        Placement::Fresh,
        source,
    );
    deliver(ctx, auth, out)
        .await
        .map(|a| accepted(&a))
        .map_err(error_response)
}

pub(super) async fn reply(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(content): Json<Content>,
) -> Response {
    flatten(reply_inner(&ctx, &auth, &keys, &headers, &id, content).await)
}

async fn reply_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
    content: Content,
) -> Result<Response, Box<Response>> {
    let sender = caller_principal(headers, auth, keys).await?;
    reply_as(ctx, auth, &sender, id, content, "rest").await
}

/// Reply to message `id` as `sender`, an already-authenticated principal.
pub(crate) async fn reply_as(
    ctx: &MailCtx,
    auth: &AuthCtx,
    sender: &Principal,
    id: &str,
    content: Content,
    source: &'static str,
) -> Result<Response, Box<Response>> {
    let mut parts = content_parts(&content, ctx).map_err(error_response)?;
    let parent = super::read::visible_message(ctx, sender, id, crate::types::View::Agent).await?;
    let other = if parent.message.sender_did == sender.did {
        &parent.message.recipient_did
    } else {
        &parent.message.sender_did
    };
    let recipient = resolve_did(auth, other)
        .await
        .map_err(|e| internal("resolve reply recipient", &e))?
        .ok_or_else(|| api_error(ApiError::NotFound, "the other party no longer exists"))?;
    bind_blobs(ctx, sender, &mut parts)
        .await
        .map_err(error_response)?;
    let subject = content
        .subject
        .clone()
        .unwrap_or_else(|| reply_subject(&parent.message.subject));
    let placement = Placement::Reply {
        parent: &parent,
        strict: false,
    };
    let out = outgoing(
        sender, &recipient, content, parts, subject, placement, source,
    );
    deliver(ctx, auth, out)
        .await
        .map(|a| accepted(&a))
        .map_err(error_response)
}

pub(crate) fn reply_subject(parent_subject: &str) -> String {
    if parent_subject.is_empty() || parent_subject.starts_with("Re: ") {
        parent_subject.to_string()
    } else {
        format!("Re: {parent_subject}")
    }
}
