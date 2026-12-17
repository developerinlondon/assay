//! Plain data types shared by the store and the HTTP layer.

use std::sync::Arc;

use assay_auth::oidc_provider::mcp::RateLimiter;
use assay_domain::events::EngineEventBus;
use serde::{Deserialize, Serialize};

use crate::store::MailStore;

pub const KINDS: [&str; 4] = ["message", "task", "notification", "approval"];
pub const BODY_FORMATS: [&str; 3] = ["text", "markdown", "json"];

pub const STATE_UNREAD: &str = "unread";
pub const STATE_READ: &str = "read";
pub const STATE_ACKED: &str = "acked";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    /// Tenant of the sender, taken from the verified caller.
    pub tenant_id: String,
    pub sender_did: String,
    pub recipient_did: String,
    pub recipient_tenant_id: String,
    pub thread_id: String,
    pub in_reply_to: Option<String>,
    pub kind: String,
    pub subject: String,
    pub body: String,
    pub body_format: String,
    pub idempotency_key: Option<String>,
    pub hop_count: i32,
    pub expires_at: Option<f64>,
    pub created_at: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Delivery {
    pub state: String,
    pub read_at: Option<f64>,
    pub acked_at: Option<f64>,
}

/// A message together with its recipient's delivery state.
#[derive(Clone, Debug, PartialEq)]
pub struct Stored {
    pub message: Message,
    pub delivery: Delivery,
}

pub enum InsertOutcome {
    Created,
    /// The sender already created `max` messages for this recipient since
    /// `since`; nothing was stored.
    RateLimited,
    /// The sender already used this idempotency key; carries the original.
    Duplicate(Box<Stored>),
}

/// Per-pair limit, checked in the same transaction as the insert so
/// concurrent sends cannot overshoot it.
#[derive(Clone, Copy, Debug)]
pub struct RateLimit {
    pub since: f64,
    pub max: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PurgeStats {
    pub messages: u64,
    pub audit: u64,
}

pub struct AuditEntry<'a> {
    pub actor_did: &'a str,
    pub action: &'a str,
    pub message_id: Option<&'a str>,
    pub detail: serde_json::Value,
}

/// Keyset position in the inbox ordering (unread first, then newest id).
#[derive(Clone, Debug, PartialEq)]
pub struct InboxCursor {
    pub rank: i32,
    pub id: String,
}

impl InboxCursor {
    pub fn encode(&self) -> String {
        format!("{}.{}", self.rank, self.id)
    }

    pub fn decode(raw: &str) -> Option<Self> {
        let (rank, id) = raw.split_once('.')?;
        let rank: i32 = rank.parse().ok().filter(|r| (0..=1).contains(r))?;
        crate::ids::is_ulid(id).then(|| Self {
            rank,
            id: id.to_string(),
        })
    }
}

/// Smallest `ttl_secs` a sender may ask for.
pub const MIN_TTL_SECS: u64 = 60;

pub fn inbox_rank(state: &str) -> i32 {
    if state == STATE_UNREAD { 0 } else { 1 }
}

/// Operator-tunable limits. The engine owns the TOML shape and maps it here.
#[derive(Clone, Debug)]
pub struct MailLimits {
    pub max_body_bytes: usize,
    pub hop_cap: i32,
    pub rate_limit_per_pair: i64,
    /// Sends and replies one MCP-connected agent instance may attempt per
    /// `rate_window_secs`, across all recipients.
    pub rate_limit_per_instance: u32,
    pub rate_window_secs: u64,
    pub default_ttl_secs: u64,
    pub max_page_size: i64,
    /// Expired messages are deleted this long after they expire.
    pub purge_grace_secs: u64,
    pub audit_retention_secs: u64,
    pub purge_interval_secs: u64,
}

impl Default for MailLimits {
    fn default() -> Self {
        Self {
            max_body_bytes: 64 * 1024,
            hop_cap: 8,
            rate_limit_per_pair: 30,
            rate_limit_per_instance: 60,
            rate_window_secs: 60,
            default_ttl_secs: 30 * 86_400,
            max_page_size: 100,
            purge_grace_secs: 7 * 86_400,
            audit_retention_secs: 90 * 86_400,
            purge_interval_secs: 3_600,
        }
    }
}

/// Everything the mail router needs, extracted from engine state via `FromRef`.
#[derive(Clone)]
pub struct MailCtx {
    pub store: Arc<dyn MailStore>,
    pub bus: Arc<dyn EngineEventBus>,
    pub limits: MailLimits,
    /// Process-local per-instance send windows for the MCP endpoint.
    pub instance_limiter: Arc<RateLimiter>,
}

impl MailCtx {
    pub fn new(
        store: Arc<dyn MailStore>,
        bus: Arc<dyn EngineEventBus>,
        limits: MailLimits,
    ) -> Self {
        Self {
            store,
            bus,
            limits,
            instance_limiter: Arc::new(RateLimiter::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trips_and_rejects_garbage() {
        let c = InboxCursor {
            rank: 1,
            id: "01J00000000000000000000000".to_string(),
        };
        assert_eq!(InboxCursor::decode(&c.encode()), Some(c));
        assert_eq!(InboxCursor::decode("7.01J00000000000000000000000"), None);
        assert_eq!(InboxCursor::decode("0.not-an-id"), None);
        assert_eq!(InboxCursor::decode("nodot"), None);
    }
}
