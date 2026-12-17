//! Request bodies for each delivery kind.

use serde_json::{Value, json};

use crate::a2a::render;
use crate::ids::now_secs;
use crate::types::{MailCtx, Stored, TaskInfo};

pub const EVENT_MESSAGE: &str = "message.received";
pub const EVENT_TEST: &str = "endpoint.test";
pub const EVENT_TASK: &str = "task.updated";

pub const CLOUDEVENTS_JSON: &str = "application/cloudevents+json";
pub const A2A_JSON: &str = "application/a2a+json";

fn a2a_url(ctx: &MailCtx, did: &str) -> String {
    match crate::principal::parse_did(did) {
        Some((tenant, slug)) => format!("{}/{tenant}/{slug}/a2a", ctx.base()),
        None => ctx.base().to_string(),
    }
}

/// CloudEvents 1.0 structured doorbell. Carries ids only: no subject, body
/// or parts.
pub fn doorbell(ctx: &MailCtx, job_id: &str, recipient: &str, stored: Option<&Stored>) -> Value {
    let (kind, subject, data) = match stored {
        Some(s) => (
            "rs.agentid.message.received",
            s.message.id.clone(),
            json!({
                "recipient": s.message.recipient_did,
                "sender": s.message.sender_did,
                "messageId": s.message.id,
                "taskId": s.message.task_id,
                "contextId": s.message.thread_id,
                "kind": s.message.kind,
            }),
        ),
        None => (
            "rs.agentid.endpoint.test",
            job_id.to_string(),
            json!({ "recipient": recipient }),
        ),
    };
    json!({
        "specversion": "1.0",
        "id": job_id,
        "source": a2a_url(ctx, recipient),
        "type": kind,
        "subject": subject,
        "time": render::timestamp(now_secs()),
        "datacontenttype": "application/json",
        "data": data,
    })
}

/// A2A `SendMessage` forwarding a stored message to the recipient's own
/// server. Its `messageId` is the AgentID message id, unique across
/// senders, so the recipient dedupes on one key and replies by it.
pub fn forward(job_id: &str, stored: &Stored) -> Value {
    let mut message = render::message(stored);
    message["messageId"] = json!(stored.message.id);
    json!({
        "jsonrpc": "2.0",
        "id": job_id,
        "method": "SendMessage",
        "params": {
            "message": message,
            "configuration": { "returnImmediately": true },
        },
    })
}

/// A2A `SendMessage` that only proves the endpoint answers.
pub fn forward_test(job_id: &str, recipient: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": job_id,
        "method": "SendMessage",
        "params": {
            "message": {
                "messageId": job_id,
                "role": "ROLE_USER",
                "parts": [{ "text": "AgentID endpoint test" }],
                "metadata": {
                    "agentid.rs/kind": "endpoint_test",
                    "agentid.rs/recipient": recipient,
                },
            },
            "configuration": { "returnImmediately": true },
        },
    })
}

/// Push notification: a `StreamResponse` carrying the task's status.
pub fn status_update(task: &TaskInfo, messages: &[Stored]) -> Value {
    let rendered = render::task(task, messages, Some(0), true);
    json!({
        "statusUpdate": {
            "taskId": task.id,
            "contextId": rendered["contextId"],
            "status": rendered["status"],
        },
    })
}
