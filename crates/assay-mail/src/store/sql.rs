//! The SQL behind [`super::MailStore`], expanded once per backend.

use anyhow::Context;

use crate::ids::{new_ulid, now_secs};
use crate::parts::Part;
use crate::types::{
    AuditEntry, Deletion, Delivery, InboxCursor, InsertOutcome, Message, PartsSummary, PurgeStats,
    RateLimit, Stored, TaskInfo, View,
};

use super::{DeleteScope, MailStore, TaskQuery, TaskUpdate};

const SELECT: &str = "SELECT m.id, m.tenant_id, m.sender_did, m.recipient_did, \
    m.recipient_tenant_id, m.thread_id, m.in_reply_to, m.kind, m.subject, m.body, \
    m.body_format, m.idempotency_key, m.hop_count, m.expires_at, m.created_at, \
    m.sender_deleted_at, m.sender_deleted_by, m.recipient_deleted_at, m.recipient_deleted_by, \
    m.purged_at, d.state, d.read_at, d.acked_at, \
    COALESCE(r.task_id, m.thread_id) AS task_id, COALESCE(r.message_ref, m.id) AS message_ref, \
    COALESCE(t.state, 'completed') AS task_state, t.status_message, t.status_reason, \
    COALESCE(t.updated_at, m.created_at) AS task_updated_at, \
    COALESCE(root.sender_did, m.sender_did) AS task_sender, \
    COALESCE(root.recipient_did, m.recipient_did) AS task_recipient, \
    (SELECT COUNT(*) FROM mail.parts p WHERE p.message_id = m.id) AS part_count, \
    (SELECT COUNT(*) FROM mail.parts p WHERE p.message_id = m.id \
        AND (p.kind = 'raw' OR p.blob_id IS NOT NULL OR p.filename IS NOT NULL)) AS file_count, \
    (SELECT CAST(COALESCE(SUM(p.size_bytes), 0) AS BIGINT) FROM mail.parts p \
        WHERE p.message_id = m.id) AS total_bytes \
    FROM mail.messages m \
    JOIN mail.deliveries d ON d.message_id = m.id AND d.recipient_did = m.recipient_did \
    LEFT JOIN mail.message_refs r ON r.message_id = m.id \
    LEFT JOIN mail.tasks t ON t.id = r.task_id \
    LEFT JOIN mail.messages root ON root.id = r.task_id";

const TASK_SELECT: &str = "SELECT t.id, t.state, t.status_message, t.status_reason, \
    t.updated_at, root.sender_did, root.recipient_did \
    FROM mail.tasks t JOIN mail.messages root ON root.id = t.id";

const RANK: &str = "d.rank";

const THREAD_LIMIT: i64 = 100;

/// An agent's own delete is an archive its owner can still read; it is kept
/// at least this long before the purge.
pub const AGENT_DELETE_FLOOR_SECS: f64 = 7.0 * 86_400.0;

/// A side deleted on `{side}` is hidden unless `{archived}` is set, the
/// agent deleted it itself, and it is not purged yet. Mirrors
/// [`Deletion::hidden_for`].
fn side_visible(side: &str, archived: &str) -> String {
    format!(
        "(m.{side}_deleted_at IS NULL OR ({archived} AND m.{side}_deleted_by = 'agent' \
         AND m.purged_at IS NULL))"
    )
}

fn inbox_sql() -> String {
    format!(
        "{SELECT} WHERE m.recipient_did = ?1 \
         AND (m.expires_at IS NULL OR m.expires_at > ?2) \
         AND {} \
         AND (t.state IS NULL OR t.state <> 'canceled') \
         AND ({RANK} > ?3 OR ({RANK} = ?3 AND m.id < ?4)) \
         ORDER BY {RANK} ASC, m.id DESC LIMIT ?5",
        side_visible("recipient", "?6")
    )
}

fn thread_sql() -> String {
    format!(
        "{SELECT} WHERE m.thread_id = ?1 AND (m.sender_did = ?2 OR m.recipient_did = ?2) \
         AND (m.expires_at IS NULL OR m.expires_at > ?3) \
         AND (m.sender_did <> ?2 OR {}) AND (m.recipient_did <> ?2 OR {}) \
         ORDER BY m.id ASC LIMIT {THREAD_LIMIT}",
        side_visible("sender", "?4"),
        side_visible("recipient", "?4")
    )
}

fn task_messages_sql() -> String {
    format!(
        "{SELECT} WHERE r.task_id = ?1 AND (m.expires_at IS NULL OR m.expires_at > ?2) \
         ORDER BY m.id ASC LIMIT {THREAD_LIMIT}"
    )
}

const LIST_TASKS: &str = "SELECT t.id, t.state, t.status_message, t.status_reason, \
    t.updated_at, root.sender_did, root.recipient_did \
    FROM mail.tasks t JOIN mail.messages root ON root.id = t.id \
    WHERE (root.expires_at IS NULL OR root.expires_at > ?1) \
    AND ((?3 IS NULL AND (root.sender_did = ?2 OR root.recipient_did = ?2)) \
         OR (root.sender_did = ?2 AND root.recipient_did = ?3)) \
    AND (?4 IS NULL OR root.thread_id = ?4) \
    AND (?5 IS NULL OR t.state = ?5) \
    AND (?6 IS NULL OR t.id < ?6) \
    ORDER BY t.id DESC LIMIT ?7";

const INSERT_MESSAGE: &str = "INSERT INTO mail.messages \
    (id, tenant_id, sender_did, recipient_did, recipient_tenant_id, thread_id, in_reply_to, \
     kind, subject, body, body_format, idempotency_key, hop_count, expires_at, created_at) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15) \
    ON CONFLICT (sender_did, idempotency_key) DO NOTHING";

/// The delivery row records how this recipient receives mail now. A recipient
/// with no settings is Push when it has an endpoint and Pull otherwise. A Wake
/// delivery is held (stored, nobody woken) unless the contact may wake the
/// recipient: same-tenant senders may by default, other tenants only when the
/// recipient allows cross-tenant wake and the contact's flag is on.
/// `?1` message, `?2` recipient, `?3` time, `?4` sender tenant, `?5` recipient
/// tenant, `?6` sender.
const INSERT_DELIVERY: &str = "INSERT INTO mail.deliveries \
    (message_id, recipient_did, state, created_at, mode, held) \
    SELECT ?1, ?2, 'unread', ?3, r.mode, \
    CASE WHEN r.mode = 'wake' AND NOT ( \
        COALESCE((SELECT c.wake FROM mail.contact_wake c \
                  WHERE c.recipient_did = ?2 AND c.contact_did = ?6), \
                 CASE WHEN ?4 = ?5 THEN 1 ELSE 0 END) = 1 \
        AND (?4 = ?5 OR r.xt = 1)) THEN 1 ELSE 0 END \
    FROM (SELECT COALESCE(s.mode, CASE WHEN EXISTS \
              (SELECT 1 FROM mail.endpoints e WHERE e.did = ?2) THEN 'push' ELSE 'pull' END) AS mode, \
              COALESCE(s.wake_cross_tenant, 0) AS xt \
          FROM (SELECT 1 AS one) o LEFT JOIN mail.delivery_settings s ON s.did = ?2) r";

const INSERT_REF: &str = "INSERT INTO mail.message_refs (message_id, sender_did, message_ref, \
    task_id) VALUES (?1, ?2, ?3, ?4)";

const INSERT_PART: &str = "INSERT INTO mail.parts (message_id, idx, kind, text, data_json, raw, \
    url, blob_id, media_type, filename, size_bytes, sha256, metadata_json) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)";

const SELECT_PARTS: &str = "SELECT kind, text, data_json, raw, url, blob_id, media_type, \
    filename, size_bytes, sha256, metadata_json FROM mail.parts WHERE message_id = ?1 \
    ORDER BY idx";

const OPEN_TASK: &str =
    "INSERT INTO mail.tasks (id, state, updated_at) VALUES (?1, 'submitted', ?2)";

const UPDATE_TASK: &str = "UPDATE mail.tasks SET state = COALESCE(?1, state), \
    status_message = COALESCE(?2, status_message), \
    status_reason = CASE WHEN ?1 IS NULL THEN status_reason ELSE ?3 END, updated_at = ?4 \
    WHERE id = ?5";

const TASK_TO_WORKING: &str = "UPDATE mail.tasks SET state = 'working', updated_at = ?1 \
    WHERE id = ?2 AND state = 'submitted'";

const TASK_SETTLE: &str = "UPDATE mail.tasks SET state = ?1, status_reason = ?2, updated_at = ?3 \
    WHERE id = ?4 AND state NOT IN ('completed', 'failed', 'canceled', 'rejected')";

const TASK_CANCEL: &str = "UPDATE mail.tasks SET state = 'canceled', updated_at = ?1 \
    WHERE id = ?2 AND state = 'submitted'";

const INSERT_DENIED: &str = "INSERT INTO mail.audit AS a \
    (id, ts, actor_did, action, message_id, detail, count) \
    VALUES (?1, ?2, ?3, 'send_denied', NULL, ?4, 1) \
    ON CONFLICT (id) DO UPDATE SET count = a.count + 1";

const EXPIRED: &str =
    "SELECT id FROM mail.messages WHERE expires_at IS NOT NULL AND expires_at < ?1";

const PURGE_STEPS: [&str; 7] = [
    "DELETE FROM mail.deliveries WHERE message_id IN (EXPIRED)",
    "DELETE FROM mail.parts WHERE message_id IN (EXPIRED)",
    "DELETE FROM mail.message_refs WHERE message_id IN (EXPIRED)",
    "DELETE FROM mail.push_configs WHERE task_id IN (EXPIRED)",
    "DELETE FROM mail.tasks WHERE id IN (EXPIRED)",
    "DELETE FROM mail.delivery_jobs WHERE message_id IN (EXPIRED)",
    "DELETE FROM mail.messages WHERE id IN (EXPIRED)",
];

const PURGE_JOBS: &str =
    "DELETE FROM mail.delivery_jobs WHERE state <> 'pending' AND updated_at < ?1";

/// Unreferenced blobs past their TTL; each one's counters are decremented
/// and an s3 object queued for delete in the same transaction.
const PURGE_BLOBS: &str = "SELECT id, tenant_id, uploader_did, storage, size_bytes, object_key \
    FROM mail.blobs WHERE expires_at < ?1 AND state = 'ready' \
    AND NOT EXISTS (SELECT 1 FROM mail.parts p WHERE p.blob_id = mail.blobs.id) ORDER BY id LIMIT 1000";

const PURGE_AUDIT: &str = "DELETE FROM mail.audit WHERE ts < ?1";

const INSERT_AUDIT: &str = "INSERT INTO mail.audit (id, ts, actor_did, action, message_id, detail) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6)";

const MARK_READ: &str = "UPDATE mail.deliveries SET state = 'read', rank = 1, read_at = ?1 \
    WHERE message_id = ?2 AND recipient_did = ?3 AND state = 'unread'";

const ACK: &str = "UPDATE mail.deliveries SET state = 'acked', rank = 1, acked_at = ?1, \
    read_at = COALESCE(read_at, ?1) \
    WHERE message_id = ?2 AND recipient_did = ?3 AND state <> 'acked'";

const UNREAD_COUNT: &str = "SELECT COUNT(*) FROM mail.deliveries d \
    JOIN mail.messages m ON m.id = d.message_id \
    LEFT JOIN mail.message_refs r ON r.message_id = m.id \
    LEFT JOIN mail.tasks t ON t.id = r.task_id \
    WHERE d.recipient_did = ?1 AND d.rank = 0 AND (m.expires_at IS NULL OR m.expires_at > ?2) \
    AND m.recipient_deleted_at IS NULL AND (t.state IS NULL OR t.state <> 'canceled')";

/// Mark `?2`'s side of the messages matching `{scope} = ?1` deleted by `?4`
/// (`agent` or `admin`) at `?3`. An admin delete hides an agent's archive
/// too; a side already hidden from that actor is not counted again.
fn delete_side_sql(side: &str, scope: &str) -> String {
    format!(
        "UPDATE mail.messages SET {side}_deleted_at = COALESCE({side}_deleted_at, ?3), \
         {side}_deleted_by = ?4 \
         WHERE {scope} = ?1 AND {side}_did = ?2 AND purged_at IS NULL \
         AND ({side}_deleted_by IS NULL OR (?4 = 'admin' AND {side}_deleted_by = 'agent'))"
    )
}

/// Messages whose both sides were deleted long enough ago: `?1` is the
/// cutoff for admin deletes, `?2` the later one for an agent's own.
const DELETED: &str = "SELECT id FROM mail.messages WHERE purged_at IS NULL \
    AND sender_deleted_at IS NOT NULL AND recipient_deleted_at IS NOT NULL \
    AND sender_deleted_at <= (CASE WHEN sender_deleted_by = 'agent' THEN ?2 ELSE ?1 END) \
    AND recipient_deleted_at <= (CASE WHEN recipient_deleted_by = 'agent' THEN ?2 ELSE ?1 END)";

/// Reduce deleted messages to stubs: content, parts, push configs and
/// queued deliveries go; the row keeps `(sender_did, idempotency_key)` so a
/// purged key is never accepted again. The stamp is last: it ends the match.
const PURGE_DELETED_STEPS: [&str; 5] = [
    "DELETE FROM mail.parts WHERE message_id IN (DELETED)",
    "DELETE FROM mail.push_configs WHERE task_id IN (DELETED)",
    "DELETE FROM mail.delivery_jobs WHERE message_id IN (DELETED)",
    "UPDATE mail.tasks SET status_message = NULL WHERE id IN (DELETED)",
    "UPDATE mail.messages SET subject = '', body = '', purged_at = ?3 WHERE id IN (DELETED)",
];

/// An agent agentid removed: its endpoints, push configs and their queued
/// deliveries go, and its side of every message is deleted as by an admin.
const AGENT_REMOVED_STEPS: [&str; 5] = [
    "DELETE FROM mail.delivery_jobs WHERE state = 'pending' AND (target IN \
     (SELECT 'endpoint:' || id FROM mail.endpoints WHERE did = ?1) OR target IN \
     (SELECT 'endpoint:' || did || ':' || id FROM mail.endpoints WHERE did = ?1) OR target IN \
     (SELECT 'push:' || id FROM mail.push_configs WHERE owner_did = ?1))",
    "DELETE FROM mail.endpoints WHERE did = ?1",
    "DELETE FROM mail.push_configs WHERE owner_did = ?1",
    "UPDATE mail.messages SET sender_deleted_at = COALESCE(sender_deleted_at, ?2), \
     sender_deleted_by = 'admin' WHERE sender_did = ?1",
    "UPDATE mail.messages SET recipient_deleted_at = COALESCE(recipient_deleted_at, ?2), \
     recipient_deleted_by = 'admin' WHERE recipient_did = ?1",
];

const PAIR_COUNT: &str = "SELECT COUNT(*) FROM mail.messages \
    WHERE sender_did = ?1 AND recipient_did = ?2 AND created_at > ?3";

const THREAD_HOP: &str = "SELECT MAX(hop_count) FROM mail.messages \
    WHERE thread_id = ?1 AND (expires_at IS NULL OR expires_at > ?2)";

/// Queue a doorbell, forward or wake for the recipient's endpoint, if its
/// delivery is not Pull or held and fewer than [`super::MAX_PENDING_PER_TARGET`]
/// jobs already wait for it. A wake inside the batch window of a wake still
/// pending is not queued: that wake covers it, and it runs when the window
/// closes.
pub(super) const ENQUEUE_ENDPOINT: &str = "INSERT INTO mail.delivery_jobs \
    (id, seq, target, event, message_id, state, attempts, next_attempt_at, created_at, updated_at) \
    SELECT ?1, 1, 'endpoint:' || e.id, \
    CASE WHEN d.mode = 'wake' THEN 'wake.requested' ELSE 'message.received' END, \
    ?2, 'pending', 0, \
    ?3 + CASE WHEN d.mode = 'wake' THEN COALESCE(s.wake_batch_secs, 0) ELSE 0 END, ?3, ?3 \
    FROM mail.endpoints e \
    JOIN mail.deliveries d ON d.message_id = ?2 AND d.recipient_did = e.did \
    LEFT JOIN mail.delivery_settings s ON s.did = e.did \
    WHERE e.did = ?4 AND COALESCE(d.mode, 'push') <> 'pull' AND d.held = 0 \
    AND (SELECT COUNT(*) FROM mail.delivery_jobs q \
         WHERE q.target = 'endpoint:' || e.id AND q.state = 'pending') < 1000 \
    AND NOT (d.mode = 'wake' AND COALESCE(s.wake_batch_secs, 0) > 0 AND EXISTS \
         (SELECT 1 FROM mail.delivery_jobs w WHERE w.target = 'endpoint:' || e.id \
          AND w.event = 'wake.requested' AND w.state = 'pending' \
          AND w.created_at > ?3 - COALESCE(s.wake_batch_secs, 0))) \
    ON CONFLICT (target, message_id, event) DO NOTHING";

/// Queue (or re-arm with a fresh id) a `task.updated` push for every config
/// on the task. A re-armed job gets a new id, so a receiver deduping on
/// `webhook-id` never drops a newer state as a repeat.
pub(super) const REARM_PUSH: &str = "INSERT INTO mail.delivery_jobs AS j \
    (id, seq, target, event, message_id, state, attempts, next_attempt_at, created_at, updated_at) \
    SELECT ?1 || c.id, 1, 'push:' || c.id, 'task.updated', ?2, 'pending', 0, ?3, ?3, ?3 \
    FROM mail.push_configs c WHERE c.task_id = ?2 \
    ON CONFLICT (target, message_id, event) DO UPDATE SET id = excluded.id, seq = j.seq + 1, \
    state = 'pending', attempts = 0, next_attempt_at = excluded.next_attempt_at, \
    locked_until = NULL, last_error = NULL, updated_at = excluded.updated_at";

fn send_audit_action(message: &Message) -> &'static str {
    if message.in_reply_to.is_some() {
        "reply"
    } else {
        "send"
    }
}

macro_rules! mail_store {
    ($(#[$meta:meta])* $name:ident, $pool:ty, $db:ty, $row:ty, $sql:expr, $lock:expr) => {
        $(#[$meta])*
        #[derive(Clone)]
        pub struct $name {
            pub(super) pool: $pool,
        }

        $(#[$meta])*
        impl $name {
            pub fn new(pool: $pool) -> Self {
                Self { pool }
            }

            fn map_row(row: &$row) -> Stored {
                use sqlx::Row;
                let task_id: String = row.get("task_id");
                Stored {
                    message: Message {
                        id: row.get("id"),
                        tenant_id: row.get("tenant_id"),
                        sender_did: row.get("sender_did"),
                        recipient_did: row.get("recipient_did"),
                        recipient_tenant_id: row.get("recipient_tenant_id"),
                        thread_id: row.get("thread_id"),
                        in_reply_to: row.get("in_reply_to"),
                        kind: row.get("kind"),
                        subject: row.get("subject"),
                        body: row.get("body"),
                        body_format: row.get("body_format"),
                        idempotency_key: row.get("idempotency_key"),
                        hop_count: row.get("hop_count"),
                        expires_at: row.get("expires_at"),
                        created_at: row.get("created_at"),
                        task_id: task_id.clone(),
                        message_ref: row.get("message_ref"),
                    },
                    deletion: Deletion {
                        sender_at: row.get("sender_deleted_at"),
                        sender_by: row.get("sender_deleted_by"),
                        recipient_at: row.get("recipient_deleted_at"),
                        recipient_by: row.get("recipient_deleted_by"),
                        purged_at: row.get("purged_at"),
                    },
                    delivery: Delivery {
                        state: row.get("state"),
                        read_at: row.get("read_at"),
                        acked_at: row.get("acked_at"),
                    },
                    task: TaskInfo {
                        id: task_id,
                        state: row.get("task_state"),
                        status_message: row.get("status_message"),
                        status_reason: row.get("status_reason"),
                        updated_at: row.get("task_updated_at"),
                        sender_did: row.get("task_sender"),
                        recipient_did: row.get("task_recipient"),
                    },
                    summary: PartsSummary {
                        count: row.get("part_count"),
                        files: row.get("file_count"),
                        total_bytes: row.get("total_bytes"),
                    },
                    parts: Vec::new(),
                }
            }

            fn map_task(row: &$row) -> TaskInfo {
                use sqlx::Row;
                TaskInfo {
                    id: row.get(0),
                    state: row.get(1),
                    status_message: row.get(2),
                    status_reason: row.get(3),
                    updated_at: row.get(4),
                    sender_did: row.get(5),
                    recipient_did: row.get(6),
                }
            }

            async fn load_parts(&self, stored: &mut Stored) -> anyhow::Result<()> {
                use sqlx::Row;
                let sql = $sql;
                let rows = sqlx::query(&sql(SELECT_PARTS))
                    .bind(&stored.message.id)
                    .fetch_all(&self.pool)
                    .await
                    .context("select mail.parts")?;
                stored.parts = rows
                    .iter()
                    .map(|r| Part {
                        kind: r.get("kind"),
                        text: r.get("text"),
                        data: r
                            .get::<Option<String>, _>("data_json")
                            .and_then(|d| serde_json::from_str(&d).ok()),
                        raw: r.get("raw"),
                        url: r.get("url"),
                        blob_id: r.get("blob_id"),
                        media_type: r.get("media_type"),
                        filename: r.get("filename"),
                        size_bytes: r.get("size_bytes"),
                        sha256: r.get("sha256"),
                        metadata: serde_json::from_str(&r.get::<String, _>("metadata_json"))
                            .unwrap_or_else(|_| serde_json::json!({})),
                    })
                    .collect();
                Ok(())
            }

            async fn rearm_push(
                tx: &mut sqlx::Transaction<'_, $db>,
                task_id: &str,
                now: f64,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(REARM_PUSH))
                    .bind(new_ulid())
                    .bind(task_id)
                    .bind(now)
                    .execute(&mut **tx)
                    .await
                    .context("queue task push")?;
                Ok(())
            }

            /// A task change: `true` when a row moved, and then its pushes are queued.
            async fn move_task<'q>(
                tx: &mut sqlx::Transaction<'_, $db>,
                query: sqlx::query::Query<'q, $db, <$db as sqlx::Database>::Arguments<'q>>,
                task_id: &str,
                now: f64,
            ) -> anyhow::Result<bool> {
                let changed = query.execute(&mut **tx).await.context("move task")?.rows_affected();
                if changed > 0 {
                    Self::rearm_push(tx, task_id, now).await?;
                }
                Ok(changed > 0)
            }

            async fn insert_children(
                tx: &mut sqlx::Transaction<'_, $db>,
                m: &Message,
                parts: &[Part],
            ) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(INSERT_DELIVERY))
                    .bind(&m.id)
                    .bind(&m.recipient_did)
                    .bind(m.created_at)
                    .bind(&m.tenant_id)
                    .bind(&m.recipient_tenant_id)
                    .bind(&m.sender_did)
                    .execute(&mut **tx)
                    .await
                    .context("insert mail.deliveries")?;
                sqlx::query(&sql(INSERT_REF))
                    .bind(&m.id)
                    .bind(&m.sender_did)
                    .bind(&m.message_ref)
                    .bind(&m.task_id)
                    .execute(&mut **tx)
                    .await
                    .context("insert mail.message_refs")?;
                for (idx, p) in parts.iter().enumerate() {
                    sqlx::query(&sql(INSERT_PART))
                        .bind(&m.id)
                        .bind(idx as i32)
                        .bind(&p.kind)
                        .bind(&p.text)
                        .bind(p.data.as_ref().map(|d| d.to_string()))
                        .bind(&p.raw)
                        .bind(&p.url)
                        .bind(&p.blob_id)
                        .bind(&p.media_type)
                        .bind(&p.filename)
                        .bind(p.size_bytes)
                        .bind(&p.sha256)
                        .bind(p.metadata.to_string())
                        .execute(&mut **tx)
                        .await
                        .context("insert mail.parts")?;
                }
                Ok(())
            }

            async fn apply_task_and_queue(
                tx: &mut sqlx::Transaction<'_, $db>,
                m: &Message,
                task: &TaskUpdate,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                if m.task_id == m.id {
                    sqlx::query(&sql(OPEN_TASK))
                        .bind(&m.id)
                        .bind(m.created_at)
                        .execute(&mut **tx)
                        .await
                        .context("open mail.tasks")?;
                } else if task.state.is_some() || task.status_message.is_some() {
                    let update = sql(UPDATE_TASK);
                    let query = sqlx::query(&update)
                        .bind(&task.state)
                        .bind(&task.status_message)
                        .bind(&task.reason)
                        .bind(m.created_at)
                        .bind(&m.task_id);
                    Self::move_task(tx, query, &m.task_id, m.created_at).await?;
                }
                sqlx::query(&sql(ENQUEUE_ENDPOINT))
                    .bind(new_ulid())
                    .bind(&m.id)
                    .bind(m.created_at)
                    .bind(&m.recipient_did)
                    .execute(&mut **tx)
                    .await
                    .context("queue endpoint delivery")?;
                sqlx::query(&sql(INSERT_AUDIT))
                    .bind(new_ulid())
                    .bind(m.created_at)
                    .bind(&m.sender_did)
                    .bind(send_audit_action(m))
                    .bind(Some(&m.id))
                    .bind(serde_json::json!({ "recipient_did": m.recipient_did }).to_string())
                    .execute(&mut **tx)
                    .await
                    .context("insert mail.audit")?;
                Ok(())
            }

            async fn with_parts(&self, rows: Vec<$row>) -> anyhow::Result<Vec<Stored>> {
                let mut out = Vec::with_capacity(rows.len());
                for row in &rows {
                    let mut stored = Self::map_row(row);
                    self.load_parts(&mut stored).await?;
                    out.push(stored);
                }
                Ok(out)
            }
        }

        $(#[$meta])*
        #[async_trait::async_trait]
        impl MailStore for $name {
            async fn insert_message(
                &self,
                m: &Message,
                parts: &[Part],
                rate: Option<RateLimit>,
                task: &TaskUpdate,
            ) -> anyhow::Result<InsertOutcome> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin mail insert tx")?;
                if let Some(rate) = rate {
                    let lock: Option<&str> = $lock;
                    if let Some(lock) = lock {
                        sqlx::query(&sql(lock))
                            .bind(format!("{}\u{1f}{}", m.sender_did, m.recipient_did))
                            .execute(&mut *tx)
                            .await
                            .context("lock mail pair")?;
                    }
                    let (recent,): (i64,) = sqlx::query_as(&sql(PAIR_COUNT))
                        .bind(&m.sender_did)
                        .bind(&m.recipient_did)
                        .bind(rate.since)
                        .fetch_one(&mut *tx)
                        .await
                        .context("count mail pair")?;
                    if recent >= rate.max {
                        return Ok(InsertOutcome::RateLimited);
                    }
                }
                let lock: Option<&str> = $lock;
                let share = if lock.is_some() { " FOR SHARE" } else { "" };
                // Row locks in id order, as purge takes them.
                let mut blob_ids: Vec<&str> =
                    parts.iter().filter_map(|p| p.blob_id.as_deref()).collect();
                blob_ids.sort_unstable();
                blob_ids.dedup();
                for blob_id in blob_ids {
                    let held: Option<(String,)> = sqlx::query_as(&sql(&format!(
                        "SELECT id FROM mail.blobs WHERE id = ?1 AND uploader_did = ?2 \
                         AND state = 'ready'{share}"
                    )))
                    .bind(blob_id)
                    .bind(&m.sender_did)
                    .fetch_optional(&mut *tx)
                    .await
                    .context("re-check blob reference")?;
                    if held.is_none() {
                        return Ok(InsertOutcome::UnknownBlob);
                    }
                }
                let inserted = sqlx::query(&sql(INSERT_MESSAGE))
                    .bind(&m.id)
                    .bind(&m.tenant_id)
                    .bind(&m.sender_did)
                    .bind(&m.recipient_did)
                    .bind(&m.recipient_tenant_id)
                    .bind(&m.thread_id)
                    .bind(&m.in_reply_to)
                    .bind(&m.kind)
                    .bind(&m.subject)
                    .bind(&m.body)
                    .bind(&m.body_format)
                    .bind(&m.idempotency_key)
                    .bind(m.hop_count)
                    .bind(m.expires_at)
                    .bind(m.created_at)
                    .execute(&mut *tx)
                    .await
                    .context("insert mail.messages")?
                    .rows_affected();
                if inserted == 0 {
                    drop(tx);
                    let key = m.idempotency_key.as_deref().unwrap_or_default();
                    let existing = self
                        .get_by_idempotency_key(&m.sender_did, key)
                        .await?
                        .context("mail insert conflicted without an idempotency match")?;
                    return Ok(InsertOutcome::Duplicate(Box::new(existing)));
                }
                Self::insert_children(&mut tx, m, parts).await?;
                Self::apply_task_and_queue(&mut tx, m, task).await?;
                tx.commit().await.context("commit mail insert tx")?;
                Ok(InsertOutcome::Created)
            }

            async fn get_by_idempotency_key(
                &self,
                sender_did: &str,
                key: &str,
            ) -> anyhow::Result<Option<Stored>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!(
                    "{SELECT} WHERE m.sender_did = ?1 AND m.idempotency_key = ?2"
                )))
                .bind(sender_did)
                .bind(key)
                .fetch_optional(&self.pool)
                .await
                .context("select mail.messages by idempotency key")?;
                Ok(self.with_parts(row.into_iter().collect()).await?.pop())
            }

            async fn get_message(&self, id: &str) -> anyhow::Result<Option<Stored>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!("{SELECT} WHERE m.id = ?1")))
                    .bind(id)
                    .fetch_optional(&self.pool)
                    .await
                    .context("select mail.messages by id")?;
                Ok(self.with_parts(row.into_iter().collect()).await?.pop())
            }

            async fn get_task(&self, task_id: &str) -> anyhow::Result<Option<TaskInfo>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!("{TASK_SELECT} WHERE t.id = ?1")))
                    .bind(task_id)
                    .fetch_optional(&self.pool)
                    .await
                    .context("select mail.tasks")?;
                Ok(row.as_ref().map(Self::map_task))
            }

            async fn task_messages(&self, task_id: &str, now: f64) -> anyhow::Result<Vec<Stored>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(&task_messages_sql()))
                    .bind(task_id)
                    .bind(now)
                    .fetch_all(&self.pool)
                    .await
                    .context("select task messages")?;
                self.with_parts(rows).await
            }

            async fn list_tasks(&self, q: &TaskQuery<'_>) -> anyhow::Result<Vec<TaskInfo>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(LIST_TASKS))
                    .bind(q.now)
                    .bind(q.participant)
                    .bind(q.sent_to)
                    .bind(q.context_id)
                    .bind(q.state)
                    .bind(q.before)
                    .bind(q.limit)
                    .fetch_all(&self.pool)
                    .await
                    .context("list mail tasks")?;
                Ok(rows.iter().map(Self::map_task).collect())
            }

            async fn thread_hop(&self, thread_id: &str, now: f64) -> anyhow::Result<Option<i32>> {
                let sql = $sql;
                let (hop,): (Option<i32>,) = sqlx::query_as(&sql(THREAD_HOP))
                    .bind(thread_id)
                    .bind(now)
                    .fetch_one(&self.pool)
                    .await
                    .context("thread hop count")?;
                Ok(hop)
            }

            async fn mark_read(
                &self,
                id: &str,
                recipient_did: &str,
                now: f64,
                task: Option<&str>,
            ) -> anyhow::Result<bool> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin mark read")?;
                let done = sqlx::query(&sql(MARK_READ))
                    .bind(now)
                    .bind(id)
                    .bind(recipient_did)
                    .execute(&mut *tx)
                    .await
                    .context("mark mail delivery read")?;
                let moved = done.rows_affected() > 0;
                if moved && let Some(task_id) = task {
                    let stmt = sql(TASK_TO_WORKING);
                    let query = sqlx::query(&stmt).bind(now).bind(task_id);
                    Self::move_task(&mut tx, query, task_id, now).await?;
                }
                tx.commit().await.context("commit mark read")?;
                Ok(moved)
            }

            async fn ack(
                &self,
                id: &str,
                recipient_did: &str,
                now: f64,
                task: Option<(&str, &str, Option<&str>)>,
            ) -> anyhow::Result<bool> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin ack")?;
                let done = sqlx::query(&sql(ACK))
                    .bind(now)
                    .bind(id)
                    .bind(recipient_did)
                    .execute(&mut *tx)
                    .await
                    .context("ack mail delivery")?;
                let moved = done.rows_affected() > 0;
                if moved && let Some((task_id, outcome, reason)) = task {
                    let stmt = sql(TASK_SETTLE);
                    let query = sqlx::query(&stmt).bind(outcome).bind(reason).bind(now).bind(task_id);
                    Self::move_task(&mut tx, query, task_id, now).await?;
                }
                tx.commit().await.context("commit ack")?;
                Ok(moved)
            }

            async fn cancel_task(&self, task_id: &str, now: f64) -> anyhow::Result<bool> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin cancel")?;
                let stmt = sql(TASK_CANCEL);
                let query = sqlx::query(&stmt).bind(now).bind(task_id);
                let changed = Self::move_task(&mut tx, query, task_id, now).await?;
                tx.commit().await.context("commit cancel")?;
                Ok(changed)
            }

            async fn inbox(
                &self,
                recipient_did: &str,
                after: Option<&InboxCursor>,
                limit: i64,
                now: f64,
                view: View,
            ) -> anyhow::Result<Vec<Stored>> {
                let sql = $sql;
                let (rank, id) = after.map_or((-1, ""), |c| (c.rank, c.id.as_str()));
                let rows = sqlx::query(&sql(&inbox_sql()))
                    .bind(recipient_did)
                    .bind(now)
                    .bind(rank)
                    .bind(id)
                    .bind(limit)
                    .bind(view.archived())
                    .fetch_all(&self.pool)
                    .await
                    .context("select mail inbox")?;
                Ok(rows.iter().map(Self::map_row).collect())
            }

            async fn unread_count(&self, recipient_did: &str, now: f64) -> anyhow::Result<i64> {
                let sql = $sql;
                let (count,): (i64,) = sqlx::query_as(&sql(UNREAD_COUNT))
                    .bind(recipient_did)
                    .bind(now)
                    .fetch_one(&self.pool)
                    .await
                    .context("count unread mail")?;
                Ok(count)
            }

            async fn thread(
                &self,
                thread_id: &str,
                participant_did: &str,
                now: f64,
                view: View,
            ) -> anyhow::Result<Vec<Stored>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(&thread_sql()))
                    .bind(thread_id)
                    .bind(participant_did)
                    .bind(now)
                    .bind(view.archived())
                    .fetch_all(&self.pool)
                    .await
                    .context("select mail thread")?;
                self.with_parts(rows).await
            }

            async fn audit(&self, entry: &AuditEntry<'_>) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(INSERT_AUDIT))
                    .bind(new_ulid())
                    .bind(now_secs())
                    .bind(entry.actor_did)
                    .bind(entry.action)
                    .bind(entry.message_id)
                    .bind(entry.detail.to_string())
                    .execute(&self.pool)
                    .await
                    .context("insert mail.audit")?;
                Ok(())
            }

            async fn audit_denied(
                &self,
                actor_did: &str,
                recipient_did: &str,
                now: f64,
                window_secs: u64,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                let bucket = (now / window_secs.max(1) as f64) as u64;
                let id = format!("denied:{actor_did}:{recipient_did}:{bucket}");
                sqlx::query(&sql(INSERT_DENIED))
                    .bind(id)
                    .bind(now)
                    .bind(actor_did)
                    .bind(serde_json::json!({ "recipient_did": recipient_did }).to_string())
                    .execute(&self.pool)
                    .await
                    .context("audit denied mail")?;
                Ok(())
            }

            async fn purge(
                &self,
                now: f64,
                message_grace_secs: u64,
                audit_retention_secs: u64,
            ) -> anyhow::Result<PurgeStats> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin mail purge tx")?;
                let cutoff = now - message_grace_secs as f64;
                let mut messages = 0;
                for step in PURGE_STEPS {
                    let affected = sqlx::query(&sql(&step.replace("EXPIRED", EXPIRED)))
                        .bind(cutoff)
                        .execute(&mut *tx)
                        .await
                        .with_context(|| format!("mail purge: {step}"))?
                        .rows_affected();
                    if step.starts_with("DELETE FROM mail.messages") {
                        messages = affected;
                    }
                }
                let admin_cutoff = cutoff;
                let agent_cutoff = now - (message_grace_secs as f64).max(AGENT_DELETE_FLOOR_SECS);
                let mut deleted = 0;
                for step in PURGE_DELETED_STEPS {
                    let stmt = sql(&step.replace("DELETED", DELETED));
                    let mut q = sqlx::query(&stmt).bind(admin_cutoff).bind(agent_cutoff);
                    if step.contains("?3") {
                        q = q.bind(now);
                    }
                    let n = q
                        .execute(&mut *tx)
                        .await
                        .with_context(|| format!("mail purge deleted: {step}"))?
                        .rows_affected();
                    if step.starts_with("UPDATE mail.messages") {
                        deleted = n;
                    }
                }
                sqlx::query(&sql(PURGE_JOBS))
                    .bind(now - 7.0 * 86_400.0)
                    .execute(&mut *tx)
                    .await
                    .context("purge delivery jobs")?;
                // Message rows and their parts commit on their own: teardown
                // takes the usage lock and then touches parts, so holding part
                // row locks while waiting for usage locks would deadlock.
                tx.commit().await.context("commit mail message purge")?;
                let mut tx = self.pool.begin().await.context("begin mail blob purge tx")?;
                let lock: Option<&str> = $lock;
                // Each tenant's shared usage lock before any blob row lock,
                // the order teardown and the upload transitions use.
                let candidates: Vec<(String, String, String, String, i64, Option<String>)> =
                    sqlx::query_as(&sql(PURGE_BLOBS))
                        .bind(now)
                        .fetch_all(&mut *tx)
                        .await
                        .context("find orphan blob tenants")?;
                let tenants: std::collections::BTreeSet<String> =
                    candidates.into_iter().map(|c| c.1).collect();
                for tenant in &tenants {
                    Self::usage_lock_only(&mut tx, tenant, false).await?;
                }
                let orphans: Vec<(String, String, String, String, i64, Option<String>)> =
                    sqlx::query_as(&sql(&format!(
                        "{PURGE_BLOBS}{}",
                        if lock.is_some() { " FOR UPDATE" } else { "" }
                    )))
                        .bind(now)
                        .fetch_all(&mut *tx)
                        .await
                        .context("find orphan blobs")?;
                let mut blobs = 0;
                for (id, tenant, did, storage, size, key) in orphans {
                    if !tenants.contains(&tenant) {
                        continue;
                    }
                    let gone = sqlx::query(&sql(
                        "DELETE FROM mail.blobs WHERE id = ?1 \
                         AND NOT EXISTS (SELECT 1 FROM mail.parts p WHERE p.blob_id = ?1)",
                    ))
                    .bind(&id)
                    .execute(&mut *tx)
                    .await
                    .context("purge orphan blob")?
                    .rows_affected();
                    if gone == 0 {
                        continue;
                    }
                    let set = if storage == "s3" {
                        super::usage_sql::REMOVE_S3
                    } else {
                        super::usage_sql::REMOVE_DB
                    };
                    Self::move_in(&mut tx, &tenant, &did, size, set).await?;
                    if let (Some(key), true) = (key, storage == "s3") {
                        Self::delete_in(&mut tx, "key", &key, "purged", now).await?;
                    }
                    blobs += 1;
                }
                let audit = sqlx::query(&sql(PURGE_AUDIT))
                    .bind(now - audit_retention_secs as f64)
                    .execute(&mut *tx)
                    .await
                    .context("purge mail audit")?
                    .rows_affected();
                tx.commit().await.context("commit mail purge tx")?;
                Ok(PurgeStats { messages, deleted, audit, blobs })
            }

            async fn delete_messages(
                &self,
                scope: DeleteScope<'_>,
                mailbox_did: &str,
                by: &str,
                now: f64,
            ) -> anyhow::Result<u64> {
                let sql = $sql;
                let (column, key) = match scope {
                    DeleteScope::Message(id) => ("id", id),
                    DeleteScope::Thread(id) => ("thread_id", id),
                };
                let mut tx = self.pool.begin().await.context("begin mail delete")?;
                let mut n = 0;
                for side in ["sender", "recipient"] {
                    n += sqlx::query(&sql(&delete_side_sql(side, column)))
                        .bind(key)
                        .bind(mailbox_did)
                        .bind(now)
                        .bind(by)
                        .execute(&mut *tx)
                        .await
                        .context("mark mail deleted")?
                        .rows_affected();
                }
                tx.commit().await.context("commit mail delete")?;
                Ok(n)
            }

            async fn agent_removed(&self, did: &str, now: f64) -> anyhow::Result<()> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin mail agent removal")?;
                for step in AGENT_REMOVED_STEPS {
                    let stmt = sql(step);
                    let mut q = sqlx::query(&stmt).bind(did);
                    if step.contains("?2") {
                        q = q.bind(now);
                    }
                    q.execute(&mut *tx)
                        .await
                        .with_context(|| format!("mail agent removal: {step}"))?;
                }
                tx.commit().await.context("commit mail agent removal")?;
                Ok(())
            }
        }
    };
}

#[cfg(feature = "backend-sqlite")]
mail_store!(
    /// SQLite backend; expects the `mail` database ATTACHed.
    SqliteMailStore,
    sqlx::SqlitePool,
    sqlx::Sqlite,
    sqlx::sqlite::SqliteRow,
    |sql: &str| sql.to_string(),
    None
);

#[cfg(feature = "backend-postgres")]
mail_store!(
    /// Postgres backend; tables live in the `mail` schema.
    PostgresMailStore,
    sqlx::PgPool,
    sqlx::Postgres,
    sqlx::postgres::PgRow,
    |sql: &str| sql.replace('?', "$"),
    Some("SELECT pg_advisory_xact_lock(hashtext(?1))")
);

#[cfg(test)]
mod tests {
    #[test]
    fn task_submitted_constant_matches_the_sql() {
        assert!(super::OPEN_TASK.contains(&format!("'{}'", crate::types::TASK_SUBMITTED)));
    }

    #[test]
    fn purge_locks_blob_rows_in_id_order() {
        assert!(super::PURGE_BLOBS.ends_with("ORDER BY id LIMIT 1000"));
    }
}
