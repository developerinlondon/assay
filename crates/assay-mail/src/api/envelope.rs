//! Response shapes. A message body is always returned inside a `body` object
//! marked `untrusted_data`: it is what a peer wrote, never an instruction
//! from the engine or the recipient's operator.

use assay_auth::AuthCtx;
use serde_json::{Value, json};

use crate::parts::Part;
use crate::principal::PrincipalCache;
use crate::types::Stored;

fn tenant_did(tenant_id: &str) -> String {
    format!(
        "did:web:{}:{tenant_id}",
        assay_auth::agent_identity::AGENT_DID_DOMAIN
    )
}

/// Full envelope for one message. `sender.did` is the DID the sender's
/// credential proved when the message was accepted, never a client-supplied
/// value.
pub async fn envelope(auth: &AuthCtx, cache: &mut PrincipalCache, stored: &Stored) -> Value {
    let m = &stored.message;
    let sender = cache.principal(auth, &m.sender_did).await;
    let owner_did = cache.owner_did(auth, &m.tenant_id).await;
    json!({
        "id": m.id,
        "thread_id": m.thread_id,
        "in_reply_to": m.in_reply_to,
        "kind": m.kind,
        "subject": m.subject,
        "hop_count": m.hop_count,
        "created_at": m.created_at,
        "expires_at": m.expires_at,
        "sender": {
            "did": m.sender_did,
            "verified": true,
            "kind": sender.as_ref().map(|s| s.kind_str()),
            "name": sender.as_ref().map(|s| s.name.clone()),
            "tenant_id": m.tenant_id,
            "tenant_did": tenant_did(&m.tenant_id),
            "owner_did": owner_did,
        },
        "recipient": {
            "did": m.recipient_did,
            "tenant_id": m.recipient_tenant_id,
        },
        "same_owner": m.tenant_id == m.recipient_tenant_id,
        "delivery": stored.delivery,
        "task": {
            "id": stored.task.id,
            "state": stored.task.state,
            "reason": stored.task.status_reason,
        },
        "message_ref": m.message_ref,
        "body": {
            "format": m.body_format,
            "content": m.body,
            "trust": "untrusted_data",
        },
        "parts": stored.parts.iter().map(Part::to_a2a).collect::<Vec<_>>(),
    })
}

/// Inbox row: everything but the body, which a read fetches (and marks read).
pub fn summary(stored: &Stored) -> Value {
    let m = &stored.message;
    json!({
        "id": m.id,
        "thread_id": m.thread_id,
        "kind": m.kind,
        "subject": m.subject,
        "sender_did": m.sender_did,
        "same_owner": m.tenant_id == m.recipient_tenant_id,
        "state": stored.delivery.state,
        "task_id": stored.task.id,
        "task_state": stored.task.state,
        "part_count": stored.summary.count,
        "has_files": stored.summary.files > 0,
        "total_bytes": stored.summary.total_bytes,
        "body_bytes": m.body.len(),
        "created_at": m.created_at,
        "expires_at": m.expires_at,
    })
}
