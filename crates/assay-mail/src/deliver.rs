//! The one send path. REST, MCP and A2A all end here, so the grant check,
//! hop cap, rate limits, storage and delivery queueing cannot diverge.

use assay_auth::AuthCtx;
use assay_auth::console::routes::audit::{Event, record};

use crate::events::publish;
use crate::ids::{new_ulid, now_secs};
use crate::parts::{Part, body_format, body_projection};
use crate::principal::{Principal, authorize_send};
use crate::store::TaskUpdate;
use crate::types::{
    InsertOutcome, MailCtx, Message, RateLimit, STATE_UNREAD, Stored, TASK_INPUT_REQUIRED,
    TASK_SUBMITTED, TASK_WORKING, is_terminal,
};

#[derive(Debug)]
pub enum SendError {
    Invalid(String),
    NotFound(&'static str),
    /// Unknown, revoked, not granted: one refusal for all three.
    NotReachable,
    HopLimit {
        depth: i32,
        cap: i32,
    },
    RateLimited {
        retry_after: u64,
    },
    TooLarge(String),
    IdempotencyReused,
    /// The task is terminal and the caller named it explicitly.
    TaskClosed,
    Internal(String),
}

fn internal(context: &str, e: &anyhow::Error) -> SendError {
    tracing::error!(error = %e, "mail: {context}");
    SendError::Internal(context.to_string())
}

/// Where a new message goes in the thread and task structure.
pub enum Placement<'a> {
    /// New thread and new task.
    Fresh,
    /// Reply to `parent`. A terminal task opens a new task in the same
    /// thread unless `strict`, which refuses instead (A2A with a `taskId`).
    Reply { parent: &'a Stored, strict: bool },
    /// New task inside an existing thread the caller is part of.
    InThread { thread_id: String },
}

pub struct Outgoing<'a> {
    pub sender: &'a Principal,
    pub recipient: &'a Principal,
    pub kind: String,
    pub subject: String,
    pub parts: Vec<Part>,
    pub placement: Placement<'a>,
    pub idempotency_key: Option<String>,
    /// The A2A `messageId` when the sender chose it.
    pub message_ref: Option<String>,
    pub ttl_secs: Option<u64>,
    /// The recipient of the task asks its sender for more input.
    pub input_required: bool,
    /// Surface the send came through, for the tenant audit.
    pub source: &'static str,
}

pub struct Accepted {
    pub stored: Stored,
    pub duplicate: bool,
}

/// The refusal for "no such recipient" and "not granted", audited once per
/// sender, recipient and window.
pub async fn deny(
    ctx: &MailCtx,
    auth: &AuthCtx,
    sender: &Principal,
    recipient_did: &str,
    source: &'static str,
) -> SendError {
    let sender_did = sender.did.as_str();
    tenant_audit(auth, sender, recipient_did, |e| {
        e.source(source).denied().collapse(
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
    SendError::NotReachable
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

fn same_payload(existing: &Stored, out: &Outgoing<'_>, parent_id: Option<&str>) -> bool {
    let m = &existing.message;
    let parts_match = existing.parts.len() == out.parts.len()
        && existing.parts.iter().zip(&out.parts).all(|(a, b)| {
            a.kind == b.kind
                && a.text == b.text
                && a.data == b.data
                && a.raw == b.raw
                && a.url == b.url
                && a.media_type == b.media_type
                && a.filename == b.filename
        });
    m.recipient_did == out.recipient.did
        && m.in_reply_to.as_deref() == parent_id
        && m.kind == out.kind
        && m.subject == out.subject
        && parts_match
}

struct Placed {
    thread_id: String,
    in_reply_to: Option<String>,
    task_id: Option<String>,
    hop_count: i32,
    task: TaskUpdate,
}

async fn place(ctx: &MailCtx, out: &Outgoing<'_>) -> Result<Placed, SendError> {
    let now = now_secs();
    let (thread_id, in_reply_to, task_id, task) = match &out.placement {
        Placement::Fresh => {
            return Ok(Placed {
                thread_id: String::new(),
                in_reply_to: None,
                task_id: None,
                hop_count: 0,
                task: TaskUpdate::default(),
            });
        }
        Placement::Reply { parent, strict } => {
            let open = !is_terminal(&parent.task.state);
            if !open && *strict {
                return Err(SendError::TaskClosed);
            }
            let task_id = open.then(|| parent.task.id.clone());
            let update = if open {
                task_update(&parent.task, &out.sender.did, out.input_required)
            } else {
                TaskUpdate::default()
            };
            (
                parent.message.thread_id.clone(),
                Some(parent.message.id.clone()),
                task_id,
                update,
            )
        }
        Placement::InThread { thread_id } => (thread_id.clone(), None, None, TaskUpdate::default()),
    };
    let deepest = ctx
        .store
        .thread_hop(&thread_id, now)
        .await
        .map_err(|e| internal("thread hop count", &e))?
        .unwrap_or(0);
    if deepest + 1 > ctx.limits.hop_cap {
        return Err(SendError::HopLimit {
            depth: deepest,
            cap: ctx.limits.hop_cap,
        });
    }
    Ok(Placed {
        thread_id,
        in_reply_to,
        task_id,
        hop_count: deepest + 1,
        task,
    })
}

/// How a message from `author` inside an open task moves it.
fn task_update(task: &crate::types::TaskInfo, author: &str, input_required: bool) -> TaskUpdate {
    if author == task.recipient_did {
        let state = if input_required {
            Some(TASK_INPUT_REQUIRED.to_string())
        } else if task.state == TASK_SUBMITTED {
            Some(TASK_WORKING.to_string())
        } else {
            None
        };
        TaskUpdate {
            state,
            status_message: None,
            reason: None,
        }
    } else if task.state == TASK_INPUT_REQUIRED {
        TaskUpdate {
            state: Some(TASK_SUBMITTED.to_string()),
            status_message: None,
            reason: None,
        }
    } else {
        TaskUpdate::default()
    }
}

fn build_message(ctx: &MailCtx, out: &Outgoing<'_>, placed: &Placed) -> Message {
    let id = new_ulid();
    let now = now_secs();
    let default_ttl = ctx.limits.default_ttl_secs;
    let ttl = out.ttl_secs.map_or(default_ttl, |t| t.min(default_ttl));
    let thread_id = if placed.thread_id.is_empty() {
        id.clone()
    } else {
        placed.thread_id.clone()
    };
    Message {
        thread_id,
        in_reply_to: placed.in_reply_to.clone(),
        hop_count: placed.hop_count,
        task_id: placed.task_id.clone().unwrap_or_else(|| id.clone()),
        message_ref: out.message_ref.clone().unwrap_or_else(|| id.clone()),
        id,
        tenant_id: out.sender.tenant_id.clone(),
        sender_did: out.sender.did.clone(),
        recipient_did: out.recipient.did.clone(),
        recipient_tenant_id: out.recipient.tenant_id.clone(),
        kind: out.kind.clone(),
        subject: out.subject.clone(),
        body: body_projection(&out.parts),
        body_format: body_format(&out.parts).to_string(),
        idempotency_key: out.idempotency_key.clone(),
        expires_at: Some(now + ttl as f64),
        created_at: now,
    }
}

fn parent_id<'a>(out: &'a Outgoing<'_>) -> Option<&'a str> {
    match &out.placement {
        Placement::Reply { parent, .. } => Some(parent.message.id.as_str()),
        _ => None,
    }
}

/// Authorise, limit, store, queue and announce one outgoing message.
pub async fn deliver(
    ctx: &MailCtx,
    auth: &AuthCtx,
    out: Outgoing<'_>,
) -> Result<Accepted, SendError> {
    if out.sender.did == out.recipient.did {
        return Err(SendError::Invalid(
            "cannot send a message to yourself".into(),
        ));
    }
    let granted = authorize_send(auth, out.sender, out.recipient)
        .await
        .map_err(|e| internal("check message_send grant", &e))?;
    if granted.is_none() {
        return Err(deny(ctx, auth, out.sender, &out.recipient.did, out.source).await);
    }
    if let Some(key) = out.idempotency_key.as_deref()
        && let Some(prior) = ctx
            .store
            .get_by_idempotency_key(&out.sender.did, key)
            .await
            .map_err(|e| internal("look up idempotency key", &e))?
    {
        return if same_payload(&prior, &out, parent_id(&out)) {
            Ok(Accepted {
                stored: prior,
                duplicate: true,
            })
        } else {
            Err(SendError::IdempotencyReused)
        };
    }
    let mut placed = place(ctx, &out).await?;
    let message = build_message(ctx, &out, &placed);
    if let Placement::Reply { parent, .. } = &out.placement
        && message.task_id == parent.task.id
        && out.sender.did == parent.task.recipient_did
    {
        placed.task.status_message = Some(message.id.clone());
    }
    let rate = RateLimit {
        since: now_secs() - ctx.limits.rate_window_secs as f64,
        max: ctx.limits.rate_limit_per_pair,
    };
    let outcome = ctx
        .store
        .insert_message(&message, &out.parts, Some(rate), &placed.task)
        .await
        .map_err(|e| internal("store message", &e))?;
    match outcome {
        InsertOutcome::UnknownBlob => Err(SendError::Invalid("unknown blob reference".into())),
        InsertOutcome::RateLimited => Err(SendError::RateLimited {
            retry_after: ctx.limits.rate_window_secs,
        }),
        InsertOutcome::Duplicate(prior) => {
            if same_payload(&prior, &out, parent_id(&out)) {
                Ok(Accepted {
                    stored: *prior,
                    duplicate: true,
                })
            } else {
                Err(SendError::IdempotencyReused)
            }
        }
        InsertOutcome::Created => {
            publish(ctx, crate::events::DELIVERED, &message).await;
            let id = message.id.clone();
            let source = out.source;
            tenant_audit(auth, out.sender, &message.recipient_did, |e| {
                e.source(source)
                    .detail(serde_json::json!({ "message_id": id }))
            })
            .await;
            ctx.task_changed(&message.task_id);
            let stored = ctx
                .store
                .get_message(&message.id)
                .await
                .map_err(|e| internal("reload message", &e))?
                .ok_or_else(|| SendError::Internal("message vanished after insert".into()))?;
            debug_assert_eq!(stored.delivery.state, STATE_UNREAD);
            Ok(Accepted {
                stored,
                duplicate: false,
            })
        }
    }
}
