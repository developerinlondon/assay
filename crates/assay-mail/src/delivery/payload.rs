//! Request bodies for each delivery kind.

use serde_json::{Value, json};

use crate::a2a::render;
use crate::ids::now_secs;
use crate::store::DeliverySettings;
use crate::types::{MailCtx, Stored, TaskInfo};

pub const EVENT_MESSAGE: &str = "message.received";
pub const EVENT_WAKE: &str = "wake.requested";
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
            "rs.neutronid.message.received",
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
            "rs.neutronid.endpoint.test",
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
/// server. Its `messageId` is the NeutronID message id, unique across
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
                "parts": [{ "text": "NeutronID endpoint test" }],
                "metadata": {
                    "neutronid.ai/kind": "endpoint_test",
                    "neutronid.ai/recipient": recipient,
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

/// CloudEvents doorbell asking a host runner to start the recipient. Ids and
/// counts only: the sender's words stay in the inbox for the agent to read.
pub fn wake(
    ctx: &MailCtx,
    job_id: &str,
    stored: &Stored,
    settings: &DeliverySettings,
    unread: i64,
) -> Value {
    let m = &stored.message;
    json!({
        "specversion": "1.0",
        "id": job_id,
        "source": a2a_url(ctx, &m.recipient_did),
        "type": "rs.neutronid.wake.requested",
        "subject": m.id,
        "time": render::timestamp(now_secs()),
        "datacontenttype": "application/json",
        "data": {
            "recipient": m.recipient_did,
            "sender": m.sender_did,
            "messageId": m.id,
            "contextId": m.thread_id,
            "unread": unread,
            "summary": format!("{unread} unread; newest message {} from {}", m.id, m.sender_did),
            "wake": {
                "command": settings.wake_command,
                "host": settings.wake_host,
                "session": settings.wake_session,
                "timeoutSecs": settings.wake_timeout_secs,
            },
        },
    })
}

/// CloudEvents HTTP binary content mode: attributes move to `ce-*` headers
/// (values percent-encoded as the binding requires), `data` becomes the
/// body and `datacontenttype` the content type.
pub fn binary_mode(event: &Value) -> (Vec<(String, String)>, Value) {
    let mut headers = Vec::new();
    let mut content_type = "application/json".to_string();
    if let Some(attrs) = event.as_object() {
        for (name, value) in attrs {
            let text = match value {
                Value::String(s) => s.clone(),
                Value::Null => continue,
                other => other.to_string(),
            };
            match name.as_str() {
                "data" => {}
                "datacontenttype" => content_type = text,
                _ => headers.push((format!("ce-{name}"), percent_encode(&text))),
            }
        }
    }
    headers.insert(0, ("content-type".to_string(), content_type));
    let mut data = event
        .get("data")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    // Receivers such as OpenBot route on a top-level string `type`; keep it
    // in the body as well as in `ce-type`.
    if let (Some(obj), Some(t)) = (data.as_object_mut(), event.get("type")) {
        obj.entry("type").or_insert_with(|| t.clone());
    }
    (headers, data)
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if (0x21..=0x7E).contains(&b) && b != b'"' && b != b'%' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
