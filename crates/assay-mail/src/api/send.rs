//! `POST /messages` and `POST /messages/{id}/reply`.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use assay_auth::AuthCtx;
use assay_auth::console::routes::audit::{Event, record};
use assay_auth::state::AdminApiKeys;

use super::error::{ApiError, api_error, api_error_code, internal, rate_limited};
use super::flatten;
use crate::events::publish;
use crate::ids::{new_ulid, now_secs};
use crate::principal::{
    Principal, authorize_send, caller_principal, parse_did, resolve_did, tenant_principals,
};
use crate::types::{
    BODY_FORMATS, InsertOutcome, KINDS, MIN_TTL_SECS, MailCtx, Message, RateLimit, Stored,
};

const MAX_SUBJECT_CHARS: usize = 256;
const MAX_KEY_CHARS: usize = 128;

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
    kind: String,
    #[serde(default)]
    subject: Option<String>,
    body: String,
    #[serde(default = "default_format")]
    body_format: String,
    #[serde(default)]
    idempotency_key: Option<String>,
    /// Seconds until the message expires; capped at the configured default.
    #[serde(default)]
    ttl_secs: Option<u64>,
}

fn default_kind() -> String {
    "message".to_string()
}

fn default_format() -> String {
    "text".to_string()
}

struct Outgoing<'a> {
    sender: &'a Principal,
    recipient: &'a Principal,
    content: &'a Content,
    subject: String,
    parent: Option<&'a Stored>,
    idempotency_key: Option<String>,
}

fn validate(content: &Content, ctx: &MailCtx) -> Result<(), Box<Response>> {
    if !KINDS.contains(&content.kind.as_str()) {
        return Err(api_error(
            ApiError::BadRequest,
            &format!("kind must be one of {}", KINDS.join(", ")),
        ));
    }
    if !BODY_FORMATS.contains(&content.body_format.as_str()) {
        return Err(api_error(
            ApiError::BadRequest,
            &format!("body_format must be one of {}", BODY_FORMATS.join(", ")),
        ));
    }
    if content.body.len() > ctx.limits.max_body_bytes {
        return Err(api_error(
            ApiError::PayloadTooLarge,
            &format!("body exceeds {} bytes", ctx.limits.max_body_bytes),
        ));
    }
    if content
        .subject
        .as_deref()
        .is_some_and(|s| s.chars().count() > MAX_SUBJECT_CHARS)
    {
        return Err(api_error(
            ApiError::BadRequest,
            &format!("subject exceeds {MAX_SUBJECT_CHARS} characters"),
        ));
    }
    if content.ttl_secs.is_some_and(|t| t < MIN_TTL_SECS) {
        return Err(api_error(
            ApiError::BadRequest,
            &format!("ttl_secs must be at least {MIN_TTL_SECS}"),
        ));
    }
    let key = content.idempotency_key.as_deref();
    if key.is_some_and(|k| k.is_empty() || k.chars().count() > MAX_KEY_CHARS) {
        return Err(api_error(
            ApiError::BadRequest,
            &format!("idempotency_key must be 1-{MAX_KEY_CHARS} characters"),
        ));
    }
    Ok(())
}

fn same_payload(existing: &Message, out: &Outgoing<'_>) -> bool {
    let (content, subject) = (out.content, out.subject.as_str());
    existing.recipient_did == out.recipient.did
        && existing.in_reply_to.as_deref() == out.parent.map(|p| p.message.id.as_str())
        && existing.kind == content.kind
        && existing.subject == subject
        && existing.body == content.body
        && existing.body_format == content.body_format
}

async fn resolve_recipient(
    ctx: &MailCtx,
    auth: &AuthCtx,
    sender: &Principal,
    body: &SendBody,
) -> Result<Principal, Box<Response>> {
    match (body.to_did.as_deref(), body.to_name.as_deref()) {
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
            Err(deny(ctx, auth, sender, "(unresolved)").await)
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

fn enforce_hop_cap(ctx: &MailCtx, out: &Outgoing<'_>) -> Result<(), Box<Response>> {
    if let Some(parent) = out.parent
        && parent.message.hop_count + 1 > ctx.limits.hop_cap
    {
        return Err(api_error_code(
            ApiError::Unprocessable,
            "hop_limit_exceeded",
            &format!(
                "reply chain is already {} hops deep (cap {})",
                parent.message.hop_count, ctx.limits.hop_cap
            ),
        ));
    }
    Ok(())
}

/// The one refusal for "no such recipient" and "not granted", audited once
/// per sender, recipient and window.
async fn deny(
    ctx: &MailCtx,
    auth: &AuthCtx,
    sender: &Principal,
    recipient_did: &str,
) -> Box<Response> {
    let sender_did = sender.did.as_str();
    tenant_audit(auth, sender, recipient_did, |e| {
        e.denied().collapse(
            &format!("mail:{sender_did}:{recipient_did}"),
            ctx.limits.rate_window_secs as f64,
        )
    })
    .await;
    tracing::warn!(
        sender = sender_did,
        recipient = recipient_did,
        "mail: send denied"
    );
    if let Err(e) = ctx
        .store
        .audit_denied(
            sender_did,
            recipient_did,
            now_secs(),
            ctx.limits.rate_window_secs,
        )
        .await
    {
        tracing::warn!(error = %e, "mail: could not audit a denied send");
    }
    api_error(ApiError::Forbidden, "recipient not reachable")
}

/// The sender's tenant feed: one row per message sent, one collapsed row
/// per refused sender and recipient pair.
async fn tenant_audit(
    auth: &AuthCtx,
    sender: &Principal,
    recipient_did: &str,
    shape: impl FnOnce(Event) -> Event,
) {
    let mut event =
        Event::new(&sender.tenant_id, "message", "mail.send", &sender.did).subject(recipient_did);
    if !sender.is_owner() {
        event = event.agent(&sender.did);
    }
    record(auth, shape(event)).await;
}

fn build_message(ctx: &MailCtx, out: &Outgoing<'_>) -> Message {
    let id = new_ulid();
    let now = now_secs();
    let default_ttl = ctx.limits.default_ttl_secs;
    let ttl = out
        .content
        .ttl_secs
        .map_or(default_ttl, |t| t.min(default_ttl));
    Message {
        thread_id: out
            .parent
            .map_or_else(|| id.clone(), |p| p.message.thread_id.clone()),
        in_reply_to: out.parent.map(|p| p.message.id.clone()),
        hop_count: out.parent.map_or(0, |p| p.message.hop_count + 1),
        id,
        tenant_id: out.sender.tenant_id.clone(),
        sender_did: out.sender.did.clone(),
        recipient_did: out.recipient.did.clone(),
        recipient_tenant_id: out.recipient.tenant_id.clone(),
        kind: out.content.kind.clone(),
        subject: out.subject.clone(),
        body: out.content.body.clone(),
        body_format: out.content.body_format.clone(),
        idempotency_key: out.idempotency_key.clone(),
        expires_at: Some(now + ttl as f64),
        created_at: now,
    }
}

fn accepted(stored: &Stored, duplicate: bool) -> Response {
    let status = if duplicate {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    let m = &stored.message;
    (
        status,
        Json(json!({
            "id": m.id,
            "thread_id": m.thread_id,
            "recipient_did": m.recipient_did,
            "state": stored.delivery.state,
            "duplicate": duplicate,
        })),
    )
        .into_response()
}

fn idempotency_conflict() -> Box<Response> {
    api_error_code(
        ApiError::Conflict,
        "idempotency_key_reused",
        "this idempotency_key was already used for a different message",
    )
}

/// Authorise, limit, store and announce one outgoing message.
async fn deliver(
    ctx: &MailCtx,
    auth: &AuthCtx,
    out: Outgoing<'_>,
) -> Result<Response, Box<Response>> {
    if out.sender.did == out.recipient.did {
        return Err(api_error(
            ApiError::BadRequest,
            "cannot send mail to yourself",
        ));
    }
    let granted = authorize_send(auth, out.sender, out.recipient)
        .await
        .map_err(|e| internal("check message_send grant", &e))?;
    if granted.is_none() {
        return Err(deny(ctx, auth, out.sender, &out.recipient.did).await);
    }
    if let Some(key) = out.idempotency_key.as_deref()
        && let Some(prior) = ctx
            .store
            .get_by_idempotency_key(&out.sender.did, key)
            .await
            .map_err(|e| internal("look up idempotency key", &e))?
    {
        return if same_payload(&prior.message, &out) {
            Ok(accepted(&prior, true))
        } else {
            Err(idempotency_conflict())
        };
    }
    enforce_hop_cap(ctx, &out)?;
    let message = build_message(ctx, &out);
    let rate = RateLimit {
        since: now_secs() - ctx.limits.rate_window_secs as f64,
        max: ctx.limits.rate_limit_per_pair,
    };
    match ctx
        .store
        .insert_message(&message, Some(rate))
        .await
        .map_err(|e| internal("store message", &e))?
    {
        InsertOutcome::RateLimited => Err(rate_limited(ctx.limits.rate_window_secs)),
        InsertOutcome::Duplicate(prior) => {
            if same_payload(&prior.message, &out) {
                Ok(accepted(&prior, true))
            } else {
                Err(idempotency_conflict())
            }
        }
        InsertOutcome::Created => {
            publish(ctx, "mail.delivered", &message).await;
            let id = message.id.clone();
            tenant_audit(auth, out.sender, &message.recipient_did, |e| {
                e.detail(json!({ "message_id": id }))
            })
            .await;
            let stored = Stored {
                message,
                delivery: crate::types::Delivery {
                    state: crate::types::STATE_UNREAD.to_string(),
                    read_at: None,
                    acked_at: None,
                },
            };
            Ok(accepted(&stored, false))
        }
    }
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
    send_as(ctx, auth, &sender, body).await
}

/// Send as `sender`, an already-authenticated principal.
pub(crate) async fn send_as(
    ctx: &MailCtx,
    auth: &AuthCtx,
    sender: &Principal,
    body: SendBody,
) -> Result<Response, Box<Response>> {
    validate(&body.content, ctx)?;
    let recipient = resolve_recipient(ctx, auth, sender, &body).await?;
    let out = Outgoing {
        sender,
        recipient: &recipient,
        content: &body.content,
        subject: body.content.subject.clone().unwrap_or_default(),
        parent: None,
        idempotency_key: body.content.idempotency_key.clone(),
    };
    deliver(ctx, auth, out).await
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
    reply_as(ctx, auth, &sender, id, content).await
}

/// Reply to message `id` as `sender`, an already-authenticated principal.
pub(crate) async fn reply_as(
    ctx: &MailCtx,
    auth: &AuthCtx,
    sender: &Principal,
    id: &str,
    content: Content,
) -> Result<Response, Box<Response>> {
    validate(&content, ctx)?;
    let parent = super::read::visible_message(ctx, sender, id).await?;
    let other = if parent.message.sender_did == sender.did {
        &parent.message.recipient_did
    } else {
        &parent.message.sender_did
    };
    let recipient = resolve_did(auth, other)
        .await
        .map_err(|e| internal("resolve reply recipient", &e))?
        .ok_or_else(|| api_error(ApiError::NotFound, "the other party no longer exists"))?;
    let subject = content
        .subject
        .clone()
        .unwrap_or_else(|| reply_subject(&parent.message.subject));
    let out = Outgoing {
        sender,
        recipient: &recipient,
        content: &content,
        subject,
        parent: Some(&parent),
        idempotency_key: content.idempotency_key.clone(),
    };
    deliver(ctx, auth, out).await
}

fn reply_subject(parent_subject: &str) -> String {
    if parent_subject.is_empty() || parent_subject.starts_with("Re: ") {
        parent_subject.to_string()
    } else {
        format!("Re: {parent_subject}")
    }
}
