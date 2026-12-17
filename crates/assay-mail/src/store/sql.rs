//! The SQL behind [`super::MailStore`], expanded once per backend.

use anyhow::Context;

use crate::ids::{new_ulid, now_secs};
use crate::types::{
    AuditEntry, Delivery, InboxCursor, InsertOutcome, Message, PurgeStats, RateLimit, Stored,
};

use super::MailStore;

const SELECT: &str = "SELECT m.id, m.tenant_id, m.sender_did, m.recipient_did, \
    m.recipient_tenant_id, m.thread_id, m.in_reply_to, m.kind, m.subject, m.body, \
    m.body_format, m.idempotency_key, m.hop_count, m.expires_at, m.created_at, \
    d.state, d.read_at, d.acked_at \
    FROM mail.messages m \
    JOIN mail.deliveries d ON d.message_id = m.id AND d.recipient_did = m.recipient_did";

const RANK: &str = "d.rank";

const THREAD_LIMIT: i64 = 100;

fn inbox_sql() -> String {
    format!(
        "{SELECT} WHERE m.recipient_did = ?1 \
         AND (m.expires_at IS NULL OR m.expires_at > ?2) \
         AND ({RANK} > ?3 OR ({RANK} = ?3 AND m.id < ?4)) \
         ORDER BY {RANK} ASC, m.id DESC LIMIT ?5"
    )
}

fn thread_sql() -> String {
    format!(
        "{SELECT} WHERE m.thread_id = ?1 AND (m.sender_did = ?2 OR m.recipient_did = ?2) \
         AND (m.expires_at IS NULL OR m.expires_at > ?3) \
         ORDER BY m.id ASC LIMIT {THREAD_LIMIT}"
    )
}

const INSERT_MESSAGE: &str = "INSERT INTO mail.messages \
    (id, tenant_id, sender_did, recipient_did, recipient_tenant_id, thread_id, in_reply_to, \
     kind, subject, body, body_format, idempotency_key, hop_count, expires_at, created_at) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15) \
    ON CONFLICT (sender_did, idempotency_key) DO NOTHING";

const INSERT_DELIVERY: &str = "INSERT INTO mail.deliveries \
    (message_id, recipient_did, state, created_at) VALUES (?1, ?2, 'unread', ?3)";

const INSERT_DENIED: &str = "INSERT INTO mail.audit AS a \
    (id, ts, actor_did, action, message_id, detail, count) \
    VALUES (?1, ?2, ?3, 'send_denied', NULL, ?4, 1) \
    ON CONFLICT (id) DO UPDATE SET count = a.count + 1";

const PURGE_DELIVERIES: &str = "DELETE FROM mail.deliveries WHERE message_id IN \
    (SELECT id FROM mail.messages WHERE expires_at IS NOT NULL AND expires_at < ?1)";

const PURGE_MESSAGES: &str =
    "DELETE FROM mail.messages WHERE expires_at IS NOT NULL AND expires_at < ?1";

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
    WHERE d.recipient_did = ?1 AND d.rank = 0 AND (m.expires_at IS NULL OR m.expires_at > ?2)";

const PAIR_COUNT: &str = "SELECT COUNT(*) FROM mail.messages \
    WHERE sender_did = ?1 AND recipient_did = ?2 AND created_at > ?3";

fn send_audit_action(message: &Message) -> &'static str {
    if message.in_reply_to.is_some() {
        "reply"
    } else {
        "send"
    }
}

macro_rules! mail_store {
    ($(#[$meta:meta])* $name:ident, $pool:ty, $row:ty, $sql:expr, $lock:expr) => {
        $(#[$meta])*
        #[derive(Clone)]
        pub struct $name {
            pool: $pool,
        }

        $(#[$meta])*
        impl $name {
            pub fn new(pool: $pool) -> Self {
                Self { pool }
            }

            fn map_row(row: &$row) -> Stored {
                use sqlx::Row;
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
                    },
                    delivery: Delivery {
                        state: row.get("state"),
                        read_at: row.get("read_at"),
                        acked_at: row.get("acked_at"),
                    },
                }
            }
        }

        $(#[$meta])*
        #[async_trait::async_trait]
        impl MailStore for $name {
            async fn insert_message(
                &self,
                m: &Message,
                rate: Option<RateLimit>,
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
                sqlx::query(&sql(INSERT_DELIVERY))
                    .bind(&m.id)
                    .bind(&m.recipient_did)
                    .bind(m.created_at)
                    .execute(&mut *tx)
                    .await
                    .context("insert mail.deliveries")?;
                sqlx::query(&sql(INSERT_AUDIT))
                    .bind(new_ulid())
                    .bind(m.created_at)
                    .bind(&m.sender_did)
                    .bind(send_audit_action(m))
                    .bind(Some(&m.id))
                    .bind(serde_json::json!({ "recipient_did": m.recipient_did }).to_string())
                    .execute(&mut *tx)
                    .await
                    .context("insert mail.audit")?;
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
                Ok(row.as_ref().map(Self::map_row))
            }

            async fn get_message(&self, id: &str) -> anyhow::Result<Option<Stored>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!("{SELECT} WHERE m.id = ?1")))
                    .bind(id)
                    .fetch_optional(&self.pool)
                    .await
                    .context("select mail.messages by id")?;
                Ok(row.as_ref().map(Self::map_row))
            }

            async fn mark_read(&self, id: &str, recipient_did: &str, now: f64) -> anyhow::Result<bool> {
                let sql = $sql;
                let done = sqlx::query(&sql(MARK_READ))
                    .bind(now)
                    .bind(id)
                    .bind(recipient_did)
                    .execute(&self.pool)
                    .await
                    .context("mark mail delivery read")?;
                Ok(done.rows_affected() > 0)
            }

            async fn ack(&self, id: &str, recipient_did: &str, now: f64) -> anyhow::Result<bool> {
                let sql = $sql;
                let done = sqlx::query(&sql(ACK))
                    .bind(now)
                    .bind(id)
                    .bind(recipient_did)
                    .execute(&self.pool)
                    .await
                    .context("ack mail delivery")?;
                Ok(done.rows_affected() > 0)
            }

            async fn inbox(
                &self,
                recipient_did: &str,
                after: Option<&InboxCursor>,
                limit: i64,
                now: f64,
            ) -> anyhow::Result<Vec<Stored>> {
                let sql = $sql;
                let (rank, id) = after.map_or((-1, ""), |c| (c.rank, c.id.as_str()));
                let rows = sqlx::query(&sql(&inbox_sql()))
                    .bind(recipient_did)
                    .bind(now)
                    .bind(rank)
                    .bind(id)
                    .bind(limit)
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
            ) -> anyhow::Result<Vec<Stored>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(&thread_sql()))
                    .bind(thread_id)
                    .bind(participant_did)
                    .bind(now)
                    .fetch_all(&self.pool)
                    .await
                    .context("select mail thread")?;
                Ok(rows.iter().map(Self::map_row).collect())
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
                sqlx::query(&sql(PURGE_DELIVERIES))
                    .bind(cutoff)
                    .execute(&mut *tx)
                    .await
                    .context("purge mail deliveries")?;
                let messages = sqlx::query(&sql(PURGE_MESSAGES))
                    .bind(cutoff)
                    .execute(&mut *tx)
                    .await
                    .context("purge mail messages")?
                    .rows_affected();
                let audit = sqlx::query(&sql(PURGE_AUDIT))
                    .bind(now - audit_retention_secs as f64)
                    .execute(&mut *tx)
                    .await
                    .context("purge mail audit")?
                    .rows_affected();
                tx.commit().await.context("commit mail purge tx")?;
                Ok(PurgeStats { messages, audit })
            }
        }
    };
}

#[cfg(feature = "backend-sqlite")]
mail_store!(
    /// SQLite backend; expects the `mail` database ATTACHed.
    SqliteMailStore,
    sqlx::SqlitePool,
    sqlx::sqlite::SqliteRow,
    |sql: &str| sql.to_string(),
    None
);

#[cfg(feature = "backend-postgres")]
mail_store!(
    /// Postgres backend; tables live in the `mail` schema.
    PostgresMailStore,
    sqlx::PgPool,
    sqlx::postgres::PgRow,
    |sql: &str| sql.replace('?', "$"),
    Some("SELECT pg_advisory_xact_lock(hashtext(?1))")
);
