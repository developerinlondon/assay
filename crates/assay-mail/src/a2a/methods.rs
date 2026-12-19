//! `SendMessage`, `GetTask`, `ListTasks`, `CancelTask`.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::rpc::{INVALID_PARAMS, RpcError};
use super::{Call, push, render};
use crate::api::send::{MAX_KEY_CHARS, bind_blobs, part_error};
use crate::deliver::{Outgoing, Placement, SendError, deliver, deny};
use crate::ids::{is_ulid, now_secs};
use crate::parts;
use crate::store::TaskQuery;
use crate::types::{MailCtx, Stored, TaskInfo, View};

const DEFAULT_PAGE: i64 = 50;
const MAX_PAGE: i64 = 100;
const COUNT_CAP: i64 = 10_000;
const SETTLED: [&str; 6] = [
    "completed",
    "rejected",
    "failed",
    "canceled",
    "input_required",
    "auth_required",
];

pub(super) fn send_error(e: SendError) -> RpcError {
    match e {
        SendError::Invalid(why) => RpcError::invalid_params(why),
        SendError::NotFound(_) | SendError::NotReachable => {
            RpcError::refused("RECIPIENT_NOT_REACHABLE", "recipient not reachable")
        }
        SendError::HopLimit { depth, cap } => RpcError::refused(
            "HOP_LIMIT_EXCEEDED",
            format!("thread is already {depth} hops deep (cap {cap})"),
        ),
        SendError::RateLimited { retry_after } => {
            RpcError::refused("RATE_LIMITED", "too many messages; retry later")
                .with_metadata(json!({ "retryAfter": retry_after.to_string() }))
        }
        SendError::TooLarge(why) => RpcError::refused("PAYLOAD_TOO_LARGE", why),
        SendError::IdempotencyReused => RpcError {
            code: INVALID_PARAMS,
            message: "messageId was already used for a different message".into(),
            reason: "IDEMPOTENCY_KEY_REUSED",
            metadata: json!({}),
        },
        SendError::TaskClosed => RpcError::unsupported("the task is in a terminal state"),
        SendError::Internal(_) => RpcError::internal(),
    }
}

fn str_param<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn history_length(v: Option<&Value>) -> Result<Option<usize>, RpcError> {
    match v.and_then(|c| c.get("historyLength")) {
        None | Some(Value::Null) => Ok(None),
        Some(n) => n.as_u64().map(|n| Some(n as usize)).ok_or_else(|| {
            RpcError::invalid_params("historyLength must be a non-negative integer")
        }),
    }
}

fn internal(context: &str, e: anyhow::Error) -> RpcError {
    tracing::error!(error = %e, "a2a: {context}");
    RpcError::internal()
}

pub(super) async fn render_task(
    ctx: &MailCtx,
    viewer: &str,
    task: &TaskInfo,
    history: Option<usize>,
    inline_raw: bool,
) -> Result<Value, RpcError> {
    let mut messages = ctx
        .store
        .task_messages(&task.id, now_secs())
        .await
        .map_err(|e| internal("load task messages", e))?;
    messages.retain(|s| !s.deletion.hidden_for(&s.message, viewer, View::Agent));
    Ok(render::task(task, &messages, history, inline_raw))
}

/// The task, if the caller and the path DID are both its parties.
pub(super) async fn visible_task(call: &Call<'_>, id: &str) -> Result<TaskInfo, RpcError> {
    if !is_ulid(id) {
        return Err(RpcError::task_not_found());
    }
    let task = call
        .ctx
        .store
        .get_task(id)
        .await
        .map_err(|e| internal("load task", e))?
        .ok_or_else(RpcError::task_not_found)?;
    let parties = [task.sender_did.as_str(), task.recipient_did.as_str()];
    if parties.contains(&call.caller.did.as_str()) && parties.contains(&call.path_did.as_str()) {
        Ok(task)
    } else {
        Err(RpcError::task_not_found())
    }
}

/// Wait for the task to settle, up to `secs`. A caller already holding its
/// share of waits, or a process at its cap, gets the task as it stands.
async fn wait_settled(ctx: &MailCtx, caller: &str, task_id: &str, secs: u64) {
    let Some(slot) = ctx.waiters.acquire(caller, task_id) else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let notified = slot.notify.notified();
        if let Ok(Some(t)) = ctx.store.get_task(task_id).await
            && SETTLED.contains(&t.state.as_str())
        {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        tokio::select! {
            _ = notified => {}
            _ = tokio::time::sleep(left.min(Duration::from_secs(2))) => {}
        }
    }
}

/// Sends and reads draw on separate windows of the same per-caller limit.
fn rate_ok(call: &Call<'_>, bucket: &str) -> Result<(), RpcError> {
    let ctx = call.ctx;
    let window = ctx.limits.rate_window_secs;
    if ctx.instance_limiter.allow(
        &format!("{bucket}:{}", call.caller.did),
        ctx.limits.rate_limit_per_instance,
        window as f64,
        now_secs(),
    ) {
        Ok(())
    } else {
        Err(send_error(SendError::RateLimited {
            retry_after: window,
        }))
    }
}

/// The parent a `taskId` reply attaches to: the task's latest message.
async fn task_parent(call: &Call<'_>, task_id: &str) -> Result<Stored, RpcError> {
    let task = visible_task(call, task_id).await?;
    if call.caller.did == call.path_did {
        return Err(RpcError::task_not_found());
    }
    call.ctx
        .store
        .task_messages(&task.id, now_secs())
        .await
        .map_err(|e| internal("load task messages", e))?
        .pop()
        .ok_or_else(RpcError::task_not_found)
}

async fn check_context(call: &Call<'_>, context_id: &str) -> Result<(), RpcError> {
    if !is_ulid(context_id) {
        return Err(RpcError::task_not_found());
    }
    let thread = call
        .ctx
        .store
        .thread(context_id, &call.caller.did, now_secs(), View::Agent)
        .await
        .map_err(|e| internal("load thread", e))?;
    let shared = thread
        .iter()
        .any(|s| s.message.sender_did == call.path_did || s.message.recipient_did == call.path_did);
    if shared {
        Ok(())
    } else {
        Err(RpcError::task_not_found())
    }
}

pub(super) async fn send_message(call: &Call<'_>, params: &Value) -> Result<Value, RpcError> {
    let msg = params
        .get("message")
        .filter(|m| m.is_object())
        .ok_or_else(|| RpcError::invalid_params("message is required"))?;
    let message_id = str_param(msg, "messageId")
        .filter(|id| id.chars().count() <= MAX_KEY_CHARS)
        .ok_or_else(|| RpcError::invalid_params("messageId is required (1-128 characters)"))?;
    let part_values = msg
        .get("parts")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::invalid_params("parts is required"))?;
    let config = params.get("configuration").filter(|c| c.is_object());
    let return_immediately = config
        .and_then(|c| c.get("returnImmediately"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let history = history_length(config)?;
    let push_config = config
        .and_then(|c| c.get("taskPushNotificationConfig"))
        .filter(|p| p.is_object());
    let pending_push = match push_config {
        Some(p) => Some(push::prepare(call, p)?),
        None => None,
    };
    rate_ok(call, "send")?;
    let ctx = call.ctx;
    let mut parts = parts::parse_all(part_values, &ctx.limits, &ctx.blob_origins())
        .map_err(|e| send_error(part_error(e)))?;
    let Some(target) = call.target.as_ref() else {
        return Err(send_error(
            deny(ctx, call.auth, &call.caller, &call.path_did, "a2a").await,
        ));
    };
    bind_blobs(ctx, &call.caller, &mut parts)
        .await
        .map_err(send_error)?;
    let parent = match str_param(msg, "taskId") {
        Some(task_id) => Some(task_parent(call, task_id).await?),
        None => None,
    };
    let placement = match (&parent, str_param(msg, "contextId")) {
        (Some(parent), _) => Placement::Reply {
            parent,
            strict: true,
        },
        (None, Some(context_id)) => {
            check_context(call, context_id).await?;
            Placement::InThread {
                thread_id: context_id.to_string(),
            }
        }
        (None, None) => Placement::Fresh,
    };
    let input_required = params
        .get("metadata")
        .and_then(|m| m.get("inputRequired"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let out = Outgoing {
        sender: &call.caller,
        recipient: target,
        kind: "message".to_string(),
        subject: String::new(),
        parts,
        placement,
        idempotency_key: Some(message_id.to_string()),
        message_ref: Some(message_id.to_string()),
        ttl_secs: None,
        input_required,
        source: "a2a",
    };
    let accepted = deliver(ctx, call.auth, out).await.map_err(send_error)?;
    let task_id = accepted.stored.task.id.clone();
    let mut push_secret = None;
    if let Some(pending) = pending_push
        && !accepted.duplicate
        && accepted.stored.task.sender_did == call.caller.did
    {
        let created = push::register(call, &task_id, pending).await?;
        push_secret = created.get("webhookSecret").cloned();
    }
    if !return_immediately && ctx.limits.a2a_blocking_wait_secs > 0 {
        wait_settled(
            ctx,
            &call.caller.did,
            &task_id,
            ctx.limits.a2a_blocking_wait_secs,
        )
        .await;
    }
    let task = ctx
        .store
        .get_task(&task_id)
        .await
        .map_err(|e| internal("reload task", e))?
        .ok_or_else(RpcError::internal)?;
    let mut rendered = render_task(ctx, &call.caller.did, &task, history, true).await?;
    if let Some(secret) = push_secret {
        rendered["metadata"]["neutronid.ai/pushWebhookSecret"] = secret;
    }
    Ok(json!({ "task": rendered }))
}

pub(super) async fn get_task(call: &Call<'_>, params: &Value) -> Result<Value, RpcError> {
    rate_ok(call, "read")?;
    let id = str_param(params, "id").ok_or_else(|| RpcError::invalid_params("id is required"))?;
    let task = visible_task(call, id).await?;
    render_task(
        call.ctx,
        &call.caller.did,
        &task,
        history_length(Some(params))?,
        true,
    )
    .await
}

/// Messages per task in a `ListTasks` page: none unless asked, at most this.
const LIST_HISTORY_CAP: usize = 10;

pub(super) async fn list_tasks(call: &Call<'_>, params: &Value) -> Result<Value, RpcError> {
    rate_ok(call, "read")?;
    let page_size = match params.get("pageSize").and_then(Value::as_i64) {
        Some(n) if (1..=MAX_PAGE).contains(&n) => n,
        Some(_) => return Err(RpcError::invalid_params("pageSize must be 1-100")),
        None => DEFAULT_PAGE,
    };
    let before = str_param(params, "pageToken");
    if before.is_some_and(|t| !is_ulid(t)) {
        return Err(RpcError::invalid_params("malformed pageToken"));
    }
    let state = match str_param(params, "status") {
        Some(raw) => Some(
            render::parse_task_state(raw)
                .ok_or_else(|| RpcError::invalid_params("unknown status"))?,
        ),
        None => None,
    };
    let history = Some(
        history_length(Some(params))?
            .unwrap_or(0)
            .min(LIST_HISTORY_CAP),
    );
    let mut query = TaskQuery {
        participant: &call.caller.did,
        sent_to: (call.caller.did != call.path_did).then_some(call.path_did.as_str()),
        context_id: str_param(params, "contextId"),
        state,
        before,
        limit: page_size + 1,
        now: now_secs(),
    };
    let ctx = call.ctx;
    let mut tasks = ctx
        .store
        .list_tasks(&query)
        .await
        .map_err(|e| internal("list tasks", e))?;
    let more = tasks.len() as i64 > page_size;
    tasks.truncate(page_size as usize);
    let next = if more {
        tasks.last().map(|t| t.id.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    query.before = None;
    query.limit = COUNT_CAP;
    let total = ctx
        .store
        .list_tasks(&query)
        .await
        .map_err(|e| internal("count tasks", e))?
        .len();
    let mut rendered = Vec::with_capacity(tasks.len());
    for task in &tasks {
        rendered.push(render_task(ctx, &call.caller.did, task, history, false).await?);
    }
    Ok(json!({
        "tasks": rendered,
        "nextPageToken": next,
        "pageSize": page_size,
        "totalSize": total,
    }))
}

pub(super) async fn cancel_task(call: &Call<'_>, params: &Value) -> Result<Value, RpcError> {
    let id = str_param(params, "id").ok_or_else(|| RpcError::invalid_params("id is required"))?;
    let task = visible_task(call, id).await?;
    if task.sender_did != call.caller.did {
        return Err(RpcError::not_cancelable());
    }
    let moved = call
        .ctx
        .store
        .cancel_task(&task.id, now_secs())
        .await
        .map_err(|e| internal("cancel task", e))?;
    if !moved {
        return Err(RpcError::not_cancelable());
    }
    call.ctx.task_changed(id);
    let task = visible_task(call, id).await?;
    render_task(call.ctx, &call.caller.did, &task, None, true).await
}
