//! Mail persistence. One trait, two backends sharing a single SQL body: the
//! queries use numbered placeholders (`?1`), which SQLite reads as written and
//! Postgres reads after `?` becomes `$`.

use crate::parts::Part;
use crate::types::{
    AuditEntry, InboxCursor, InsertOutcome, Message, PurgeStats, RateLimit, Stored, TaskInfo, View,
};

mod blob_sql;
pub mod file_sql;
pub mod files_sql;
mod outbox_sql;
pub mod owner_sql;
mod sql;
pub mod sweep_sql;
pub mod usage_sql;

pub use blob_sql::{Blob, BlobInsert, BlobOutcome, BlobStore};
pub use file_sql::FileStore;
pub use files_sql::UploadStore;
pub use outbox_sql::{
    Endpoint, Job, JobResult, MAX_PENDING_PER_TARGET, MAX_PUSH_CONFIGS_PER_TASK, OutboxStore,
    PushConfig, TEST_INTERVAL_SECS, TestQueued,
};
pub use owner_sql::{
    ContactMail, DeliverySettings, EndpointHealth, FailedDelivery, Folder, FolderCounts,
    InboxFilter, JobAttempt, OwnerRow, OwnerStore,
};
#[cfg(feature = "backend-postgres")]
pub use sql::PostgresMailStore;
#[cfg(feature = "backend-sqlite")]
pub use sql::SqliteMailStore;
pub use sweep_sql::SweepStore;
pub use usage_sql::UsageStore;

/// How an insert changes the message's task. A message whose `task_id` is
/// its own id opens a new task in `submitted`; anything else updates one.
#[derive(Clone, Debug, Default)]
pub struct TaskUpdate {
    pub state: Option<String>,
    pub status_message: Option<String>,
    pub reason: Option<String>,
}

/// With `sent_to`, the tasks `participant` opened toward that DID; without,
/// every task `participant` opened or received.
#[derive(Clone, Debug)]
pub struct TaskQuery<'a> {
    pub participant: &'a str,
    pub sent_to: Option<&'a str>,
    pub context_id: Option<&'a str>,
    pub state: Option<&'a str>,
    /// Keyset: only task ids below this one.
    pub before: Option<&'a str>,
    pub limit: i64,
    pub now: f64,
}

#[async_trait::async_trait]
pub trait MailStore:
    OutboxStore + OwnerStore + BlobStore + SweepStore + FileStore + Send + Sync + 'static
{
    /// Insert the message, its parts, delivery, ref, task change and audit
    /// row, and queue its deliveries, in one transaction. A repeated
    /// `(sender_did, idempotency_key)` inserts nothing and returns the
    /// original. With `rate`, the per-pair count is taken in the same
    /// transaction (serialised per pair on Postgres).
    async fn insert_message(
        &self,
        message: &Message,
        parts: &[Part],
        rate: Option<RateLimit>,
        task: &TaskUpdate,
    ) -> anyhow::Result<InsertOutcome>;

    async fn get_by_idempotency_key(
        &self,
        sender_did: &str,
        key: &str,
    ) -> anyhow::Result<Option<Stored>>;

    async fn get_message(&self, id: &str) -> anyhow::Result<Option<Stored>>;

    async fn get_task(&self, task_id: &str) -> anyhow::Result<Option<TaskInfo>>;

    /// Messages of one task, oldest first, with parts.
    async fn task_messages(&self, task_id: &str, now: f64) -> anyhow::Result<Vec<Stored>>;

    /// Tasks matching `query`, newest first.
    async fn list_tasks(&self, query: &TaskQuery<'_>) -> anyhow::Result<Vec<TaskInfo>>;

    /// Highest hop count in a thread; `None` when the thread has no live message.
    async fn thread_hop(&self, thread_id: &str, now: f64) -> anyhow::Result<Option<i32>>;

    /// Move the recipient's delivery from unread to read. `true` only when
    /// this call made the transition. With `task`, a `submitted` task moves
    /// to `working` in the same transaction.
    async fn mark_read(
        &self,
        id: &str,
        recipient_did: &str,
        now: f64,
        task: Option<&str>,
    ) -> anyhow::Result<bool>;

    /// Move the recipient's delivery to acked. `true` only when this call made
    /// the transition; acking twice is not an error. With `task`, a task not
    /// yet terminal moves to `outcome` with `reason`.
    async fn ack(
        &self,
        id: &str,
        recipient_did: &str,
        now: f64,
        task: Option<(&str, &str, Option<&str>)>,
    ) -> anyhow::Result<bool>;

    /// `submitted` → `canceled`. `true` only when this call made the move.
    async fn cancel_task(&self, task_id: &str, now: f64) -> anyhow::Result<bool>;

    /// Unread first, newest first within each group. Expired messages,
    /// messages of canceled tasks and deleted ones (by `view`) are skipped.
    async fn inbox(
        &self,
        recipient_did: &str,
        after: Option<&InboxCursor>,
        limit: i64,
        now: f64,
        view: View,
    ) -> anyhow::Result<Vec<Stored>>;

    /// Unexpired messages `recipient_did` has not read yet.
    async fn unread_count(&self, recipient_did: &str, now: f64) -> anyhow::Result<i64>;

    /// Messages of `thread_id` that `participant_did` sent or received,
    /// oldest first, with parts.
    async fn thread(
        &self,
        thread_id: &str,
        participant_did: &str,
        now: f64,
        view: View,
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

    /// Delete messages that expired before `now - message_grace_secs` with
    /// everything hanging off them, finished delivery jobs older than a week,
    /// orphaned blobs, and audit rows older than `audit_retention_secs`.
    async fn purge(
        &self,
        now: f64,
        message_grace_secs: u64,
        audit_retention_secs: u64,
    ) -> anyhow::Result<PurgeStats>;

    /// Delete `mailbox_did`'s side of the scoped messages as `by` (`agent`
    /// or `admin`); returns how many sides changed.
    async fn delete_messages(
        &self,
        scope: DeleteScope<'_>,
        mailbox_did: &str,
        by: &str,
        now: f64,
    ) -> anyhow::Result<u64>;

    /// The agent was removed or the account purged: drop the DID's
    /// endpoints and push configs and delete its side of every message.
    async fn agent_removed(&self, did: &str, now: f64) -> anyhow::Result<()>;
}

#[derive(Clone, Copy, Debug)]
pub enum DeleteScope<'a> {
    Message(&'a str),
    Thread(&'a str),
}
