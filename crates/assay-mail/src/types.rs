//! Plain data types shared by the store and the HTTP layer.

use std::sync::Arc;

use assay_auth::oidc_provider::mcp::RateLimiter;
use assay_domain::events::EngineEventBus;
use serde::{Deserialize, Serialize};

use crate::outbound::{Guard, SecretBox};
use crate::parts::Part;
use crate::store::MailStore;

pub const KINDS: [&str; 4] = ["message", "task", "notification", "approval"];
pub const BODY_FORMATS: [&str; 3] = ["text", "markdown", "json"];

pub const STATE_UNREAD: &str = "unread";
pub const STATE_READ: &str = "read";
pub const STATE_ACKED: &str = "acked";

pub const TASK_SUBMITTED: &str = "submitted";
pub const TASK_WORKING: &str = "working";
pub const TASK_COMPLETED: &str = "completed";
pub const TASK_FAILED: &str = "failed";
pub const TASK_CANCELED: &str = "canceled";
pub const TASK_INPUT_REQUIRED: &str = "input_required";
pub const TASK_REJECTED: &str = "rejected";

/// States after which a task takes no further messages.
pub const TERMINAL_TASK_STATES: [&str; 4] =
    [TASK_COMPLETED, TASK_FAILED, TASK_CANCELED, TASK_REJECTED];

pub fn is_terminal(state: &str) -> bool {
    TERMINAL_TASK_STATES.contains(&state)
}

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
    /// Root message of this message's task (A2A `taskId`).
    pub task_id: String,
    /// The A2A `messageId` the sender used, or the id itself.
    pub message_ref: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskInfo {
    pub id: String,
    pub state: String,
    /// Latest message from the task's recipient, carried in `TaskStatus.message`.
    pub status_message: Option<String>,
    pub status_reason: Option<String>,
    pub updated_at: f64,
    /// The task's root message: its sender and recipient own the task.
    pub sender_did: String,
    pub recipient_did: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PartsSummary {
    pub count: i64,
    pub files: i64,
    pub total_bytes: i64,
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
    pub deletion: Deletion,
    pub delivery: Delivery,
    pub task: TaskInfo,
    pub summary: PartsSummary,
    /// Loaded for single-message and thread reads; empty in inbox pages.
    pub parts: Vec<Part>,
}

/// Whose view a read serves: the agent's own mailbox hides what either
/// side deleted on its side; the owner's view still shows what the agent
/// deleted itself (archived) until it is purged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Agent,
    Owner,
}

impl View {
    pub fn archived(self) -> bool {
        self == View::Owner
    }
}

pub const DELETED_BY_AGENT: &str = "agent";
pub const DELETED_BY_ADMIN: &str = "admin";

/// Per-side delete markers. A side is deleted by its agent (an archive the
/// owner still sees) or by an owner or admin.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Deletion {
    pub sender_at: Option<f64>,
    pub sender_by: Option<String>,
    pub recipient_at: Option<f64>,
    pub recipient_by: Option<String>,
    pub purged_at: Option<f64>,
}

impl Deletion {
    fn side_hidden(&self, at: Option<f64>, by: Option<&str>, view: View) -> bool {
        at.is_some()
            && !(view.archived() && by == Some(DELETED_BY_AGENT) && self.purged_at.is_none())
    }

    /// Whether `did`'s side of `m` is hidden in `view`.
    pub fn hidden_for(&self, m: &Message, did: &str, view: View) -> bool {
        (m.sender_did == did && self.side_hidden(self.sender_at, self.sender_by.as_deref(), view))
            || (m.recipient_did == did
                && self.side_hidden(self.recipient_at, self.recipient_by.as_deref(), view))
    }

    /// Deleted by the agent on `did`'s side, so the owner sees it archived.
    pub fn archived_for(&self, m: &Message, did: &str) -> bool {
        (m.sender_did == did && self.sender_by.as_deref() == Some(DELETED_BY_AGENT))
            || (m.recipient_did == did && self.recipient_by.as_deref() == Some(DELETED_BY_AGENT))
    }
}

pub enum InsertOutcome {
    Created,
    /// The sender already created `max` messages for this recipient since
    /// `since`; nothing was stored.
    RateLimited,
    /// The sender already used this idempotency key; carries the original.
    Duplicate(Box<Stored>),
    /// A part references a blob that is gone, not ready, or not the
    /// sender's; nothing was stored.
    UnknownBlob,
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
    /// Deleted messages reduced to stubs.
    pub deleted: u64,
    pub audit: u64,
    pub blobs: u64,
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
    /// Largest `body` shorthand; larger text travels as parts.
    pub max_body_bytes: usize,
    /// Largest message: the sum of its inline parts.
    pub max_message_bytes: usize,
    pub max_inline_part_bytes: usize,
    pub max_parts: usize,
    pub max_file_bytes: usize,
    pub tenant_blob_quota_bytes: i64,
    pub unreferenced_blob_ttl_secs: u64,
    /// How long a blocking A2A `SendMessage` waits for the task to settle.
    pub a2a_blocking_wait_secs: u64,
    /// Longest wait for an upload slot before answering 503.
    pub upload_slot_wait: std::time::Duration,
    /// Longest time one upload body may take to arrive.
    pub upload_read_timeout: std::time::Duration,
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
            max_message_bytes: 1024 * 1024,
            max_inline_part_bytes: 256 * 1024,
            max_parts: 16,
            max_file_bytes: 25 * 1024 * 1024,
            tenant_blob_quota_bytes: 1024 * 1024 * 1024,
            unreferenced_blob_ttl_secs: 86_400,
            a2a_blocking_wait_secs: 20,
            upload_slot_wait: std::time::Duration::from_secs(10),
            upload_read_timeout: std::time::Duration::from_secs(60),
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

/// Outbound delivery: present only when the operator configured a key.
#[derive(Clone)]
pub struct DeliveryCtx {
    pub secrets: SecretBox,
    pub guard: Guard,
    /// Delay before retry n (1-based); the last entry repeats.
    pub retry_delays: Arc<[f64]>,
    pub max_attempts: i32,
    pub poll_interval: std::time::Duration,
}

/// 10 s, 30 s, 2 min, 10 min, 30 min, 1 h, then every 2 h.
pub const RETRY_DELAYS: [f64; 7] = [10.0, 30.0, 120.0, 600.0, 1800.0, 3600.0, 7200.0];
pub const MAX_ATTEMPTS: i32 = 12;

impl DeliveryCtx {
    pub fn new(secrets: SecretBox, guard: Guard) -> Self {
        Self {
            secrets,
            guard,
            retry_delays: Arc::from(RETRY_DELAYS.as_slice()),
            max_attempts: MAX_ATTEMPTS,
            poll_interval: std::time::Duration::from_secs(1),
        }
    }

    /// Base delay before the retry that follows attempt `attempt`.
    pub fn delay_after(&self, attempt: i32) -> f64 {
        let idx = (attempt.max(1) as usize - 1).min(self.retry_delays.len().saturating_sub(1));
        self.retry_delays.get(idx).copied().unwrap_or(0.0)
    }
}

/// Everything the mail router needs, extracted from engine state via `FromRef`.
#[derive(Clone)]
pub struct MailCtx {
    pub store: Arc<dyn MailStore>,
    pub bus: Arc<dyn EngineEventBus>,
    pub limits: MailLimits,
    /// Process-local per-instance send windows for MCP and A2A senders.
    pub instance_limiter: Arc<RateLimiter>,
    pub delivery: Option<DeliveryCtx>,
    /// Wakes the delivery worker and blocked `SendMessage` waiters.
    pub wake: Arc<tokio::sync::Notify>,
    /// Absolute base URL of this engine as clients see it, for blob and A2A links.
    pub public_base: Option<String>,
    /// Per-task wake-ups and wait caps for blocking `SendMessage`.
    pub waiters: Arc<crate::waiters::TaskWaiters>,
    /// Uploads read into memory at once.
    pub upload_gate: Arc<tokio::sync::Semaphore>,
    /// Caller DIDs with an upload in progress: one at a time per caller.
    pub uploading: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Browser origins allowed to call with a session cookie, beside the
    /// public origin itself.
    pub allowed_origins: Vec<String>,
    /// Identity lookups for the delivery worker; without it the worker
    /// cannot confirm a principal is still active and sends nothing.
    pub auth: Option<assay_auth::AuthCtx>,
    /// The files tier: limits, the object store and its workers' state.
    pub files: Arc<crate::files::FilesCtx>,
}

/// Uploads buffered at once (design section 8).
pub const UPLOAD_CONCURRENCY: usize = 4;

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
            delivery: None,
            wake: Arc::new(tokio::sync::Notify::new()),
            public_base: None,
            waiters: Arc::default(),
            upload_gate: Arc::new(tokio::sync::Semaphore::new(UPLOAD_CONCURRENCY)),
            uploading: Arc::default(),
            allowed_origins: Vec::new(),
            auth: None,
            files: Arc::default(),
        }
    }

    pub fn with_files(mut self, files: crate::files::FilesCtx) -> Self {
        self.files = Arc::new(files);
        self
    }

    pub fn with_allowed_origins(mut self, origins: &[String]) -> Self {
        self.allowed_origins = origins.to_vec();
        self
    }

    /// Whether a browser `Origin` may make cookie-authenticated calls.
    pub fn origin_allowed(&self, origin: &str) -> bool {
        let public = url::Url::parse(self.base())
            .map(|u| u.origin().ascii_serialization())
            .unwrap_or_default();
        origin == public || self.allowed_origins.iter().any(|o| o == origin)
    }

    /// Also registers the hook that drops a removed agent's mail data.
    pub fn with_auth(mut self, auth: assay_auth::AuthCtx) -> Self {
        auth.data_hooks
            .register(std::sync::Arc::new(crate::api::delete::RemovalHook(
                self.store.clone(),
            )));
        self.auth = Some(auth);
        self
    }

    /// A task changed: wake its blocked senders and the delivery worker.
    pub fn task_changed(&self, task_id: &str) {
        self.waiters.wake(task_id);
        self.wake.notify_waiters();
    }

    pub fn with_delivery(mut self, delivery: DeliveryCtx) -> Self {
        self.delivery = Some(delivery);
        self
    }

    pub fn with_public_base(mut self, base: &str) -> Self {
        self.public_base = Some(base.trim_end_matches('/').to_string());
        self
    }

    /// Origins a part URL may name to reference a blob: the configured
    /// `public_origins`, else the origin of the public base.
    pub fn blob_origins(&self) -> Vec<String> {
        if self.files.cfg.public_origins.is_empty() {
            vec![self.base().to_string()]
        } else {
            self.files.cfg.public_origins.clone()
        }
    }

    pub fn base(&self) -> &str {
        self.public_base.as_deref().unwrap_or("https://agentid.rs")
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
