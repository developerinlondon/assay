//! Mail persistence. One trait, two backends sharing a single SQL body: the
//! queries use numbered placeholders (`?1`), which SQLite reads as written and
//! Postgres reads after `?` becomes `$`.

use crate::types::{
    AuditEntry, InboxCursor, InsertOutcome, Message, PurgeStats, RateLimit, Stored,
};

mod sql;

#[cfg(feature = "backend-postgres")]
pub use sql::PostgresMailStore;
#[cfg(feature = "backend-sqlite")]
pub use sql::SqliteMailStore;

#[async_trait::async_trait]
pub trait MailStore: Send + Sync + 'static {
    /// Insert the message, its delivery row and its audit row in one
    /// transaction. A repeated `(sender_did, idempotency_key)` inserts nothing
    /// and returns the original. With `rate`, the per-pair count is taken in
    /// the same transaction (serialised per pair on Postgres).
    async fn insert_message(
        &self,
        message: &Message,
        rate: Option<RateLimit>,
    ) -> anyhow::Result<InsertOutcome>;

    async fn get_by_idempotency_key(
        &self,
        sender_did: &str,
        key: &str,
    ) -> anyhow::Result<Option<Stored>>;

    async fn get_message(&self, id: &str) -> anyhow::Result<Option<Stored>>;

    /// Move the recipient's delivery from unread to read. `true` only when
    /// this call made the transition.
    async fn mark_read(&self, id: &str, recipient_did: &str, now: f64) -> anyhow::Result<bool>;

    /// Move the recipient's delivery to acked. `true` only when this call made
    /// the transition; acking twice is not an error.
    async fn ack(&self, id: &str, recipient_did: &str, now: f64) -> anyhow::Result<bool>;

    /// Unread first, newest first within each group. Expired messages are
    /// skipped. `after` is the last row of the previous page.
    async fn inbox(
        &self,
        recipient_did: &str,
        after: Option<&InboxCursor>,
        limit: i64,
        now: f64,
    ) -> anyhow::Result<Vec<Stored>>;

    /// Unexpired messages `recipient_did` has not read yet.
    async fn unread_count(&self, recipient_did: &str, now: f64) -> anyhow::Result<i64>;

    /// Messages of `thread_id` that `participant_did` sent or received,
    /// oldest first.
    async fn thread(
        &self,
        thread_id: &str,
        participant_did: &str,
        now: f64,
    ) -> anyhow::Result<Vec<Stored>>;

    async fn audit(&self, entry: &AuditEntry<'_>) -> anyhow::Result<()>;

    /// Record a refused send, collapsed to one row per `(actor, recipient)`
    /// per `window_secs` with a running count, so a refused loop cannot grow
    /// the audit table.
    async fn audit_denied(
        &self,
        actor_did: &str,
        recipient_did: &str,
        now: f64,
        window_secs: u64,
    ) -> anyhow::Result<()>;

    /// Delete messages that expired before `now - message_grace_secs`
    /// (deliveries with them) and audit rows older than `audit_retention_secs`.
    async fn purge(
        &self,
        now: f64,
        message_grace_secs: u64,
        audit_retention_secs: u64,
    ) -> anyhow::Result<PurgeStats>;
}
