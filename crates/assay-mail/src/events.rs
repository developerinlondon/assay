//! Engine-event hook. Each state change publishes into the engine events
//! outbox (namespace `mail`) so a later phase can stream or push it. The
//! message is already durable by the time this runs, so a failed publish is
//! logged and not surfaced to the caller.

use assay_domain::events::{NewEvent, Subsystem};
use serde_json::json;

use crate::types::{MailCtx, Message};

pub const EVENT_NAMESPACE: &str = "mail";
pub const DELIVERED: &str = "messages.delivered";
pub const READ: &str = "messages.read";
pub const ACKED: &str = "messages.acked";

pub async fn publish(ctx: &MailCtx, kind: &str, message: &Message) {
    let event = NewEvent {
        namespace: EVENT_NAMESPACE,
        subsystem: Subsystem::System,
        kind,
        payload: json!({
            "message_id": message.id,
            "thread_id": message.thread_id,
            "recipient_did": message.recipient_did,
            "sender_did": message.sender_did,
            "kind": message.kind,
        }),
    };
    if let Err(e) = ctx.bus.publish_committed(event).await {
        tracing::warn!(error = %e, event = kind, message_id = %message.id, "mail: event publish failed");
    }
}
