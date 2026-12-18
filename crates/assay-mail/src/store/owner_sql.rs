//! What the tenant owner's console reads and sets: the tenant-wide inbox,
//! delivery modes and their wake settings, per-contact wake flags, delivery
//! health and the notification read mark.

use anyhow::Context;

#[derive(Clone, Debug, PartialEq)]
pub struct DeliverySettings {
    pub did: String,
    pub tenant_id: String,
    pub mode: String,
    pub wake_command: Option<String>,
    pub wake_host: Option<String>,
    pub wake_session: Option<String>,
    pub wake_batch_secs: i64,
    pub wake_timeout_secs: i64,
    pub wake_cross_tenant: bool,
    /// Free text the owner shows beside the target, for example "OpenBot routine webhook".
    pub label: Option<String>,
    pub updated_by: String,
    pub updated_at: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Folder {
    All,
    Unread,
    Waiting,
    Failed,
    CrossTenant,
}

impl Folder {
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "all" => Self::All,
            "unread" => Self::Unread,
            "waiting" => Self::Waiting,
            "failed" => Self::Failed,
            "cross_tenant" => Self::CrossTenant,
            _ => return None,
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Unread => "unread",
            Self::Waiting => "waiting",
            Self::Failed => "failed",
            Self::CrossTenant => "cross_tenant",
        }
    }
}

#[derive(Clone, Debug)]
pub struct InboxFilter<'a> {
    pub tenant_id: &'a str,
    pub folder: Folder,
    pub recipient_did: Option<&'a str>,
    pub mode: Option<&'a str>,
    /// Lowercased `%needle%` matched against subject, body and sender.
    pub pattern: Option<String>,
    /// Keyset: only ids below this one.
    pub before: Option<&'a str>,
    pub limit: i64,
    pub now: f64,
}

/// One row of the tenant inbox. `delivery_state` is `delivered`, `waiting`,
/// `acked`, `retrying` or `failed`.
#[derive(Clone, Debug, PartialEq)]
pub struct OwnerRow {
    pub id: String,
    pub thread_id: String,
    pub sender_did: String,
    pub recipient_did: String,
    pub sender_tenant_id: String,
    pub recipient_tenant_id: String,
    pub subject: String,
    pub snippet: String,
    pub created_at: f64,
    pub read_state: String,
    pub read_at: Option<f64>,
    pub acked_at: Option<f64>,
    pub mode: Option<String>,
    pub held: bool,
    pub delivery_state: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FolderCounts {
    pub all: i64,
    pub unread: i64,
    pub waiting: i64,
    pub failed: i64,
    pub cross_tenant: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EndpointHealth {
    pub did: String,
    pub failures: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JobAttempt {
    pub event: String,
    pub state: String,
    pub attempts: i64,
    pub last_status: Option<i64>,
    pub last_error: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FailedDelivery {
    pub did: String,
    pub job_id: String,
    pub message_id: String,
    pub state: String,
    pub attempts: i64,
    pub last_status: Option<i64>,
    pub last_error: Option<String>,
    pub updated_at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContactMail {
    pub contact_did: String,
    pub last_at: f64,
    pub waiting: i64,
}

#[async_trait::async_trait]
pub trait OwnerStore: Send + Sync + 'static {
    async fn get_delivery_settings(&self, did: &str) -> anyhow::Result<Option<DeliverySettings>>;
    async fn list_delivery_settings(
        &self,
        tenant_id: &str,
    ) -> anyhow::Result<Vec<DeliverySettings>>;
    async fn put_delivery_settings(&self, settings: &DeliverySettings) -> anyhow::Result<()>;

    async fn set_contact_wake(
        &self,
        tenant_id: &str,
        recipient_did: &str,
        contact_did: &str,
        wake: bool,
        now: f64,
    ) -> anyhow::Result<()>;
    async fn contact_wake_flags(&self, recipient_did: &str) -> anyhow::Result<Vec<(String, bool)>>;
    /// Counterparts `did` exchanged mail with, newest first, with how many
    /// of their messages to `did` are held.
    async fn contact_mail(&self, did: &str) -> anyhow::Result<Vec<ContactMail>>;

    async fn owner_inbox(&self, filter: &InboxFilter<'_>) -> anyhow::Result<Vec<OwnerRow>>;
    async fn owner_row(
        &self,
        tenant_id: &str,
        message_id: &str,
        now: f64,
    ) -> anyhow::Result<Option<OwnerRow>>;
    async fn owner_counts(&self, tenant_id: &str, now: f64) -> anyhow::Result<FolderCounts>;
    async fn owner_unread_by_recipient(
        &self,
        tenant_id: &str,
    ) -> anyhow::Result<Vec<(String, i64)>>;
    /// Ids of the thread's messages the tenant sent or received, oldest first.
    async fn tenant_thread_ids(
        &self,
        tenant_id: &str,
        thread_id: &str,
        now: f64,
    ) -> anyhow::Result<Vec<String>>;

    /// Delivery jobs for the recipient's endpoint that failed or are being
    /// retried since `since`, newest first.
    async fn failed_deliveries(
        &self,
        tenant_id: &str,
        since: f64,
    ) -> anyhow::Result<Vec<FailedDelivery>>;
    async fn endpoint_health(
        &self,
        tenant_id: &str,
        since: f64,
    ) -> anyhow::Result<Vec<EndpointHealth>>;
    /// Last time each recipient read a message, for Pull agents.
    async fn last_reads(&self, tenant_id: &str) -> anyhow::Result<Vec<(String, f64)>>;
    async fn message_jobs(&self, message_id: &str) -> anyhow::Result<Vec<JobAttempt>>;
    async fn last_test(&self, endpoint_id: &str) -> anyhow::Result<Option<JobAttempt>>;

    async fn notifications_read_before(
        &self,
        tenant_id: &str,
        user_id: &str,
    ) -> anyhow::Result<f64>;
    async fn mark_notifications_read(
        &self,
        tenant_id: &str,
        user_id: &str,
        before: f64,
    ) -> anyhow::Result<()>;
}

/// Inbox rows of one tenant with each message's delivery state worked out.
/// `?1` tenant, `?2` now.
const ROWS: &str = "SELECT r.*, CASE \
    WHEN r.read_state = 'acked' THEN 'acked' \
    WHEN r.read_state = 'read' THEN 'delivered' \
    WHEN r.job_state = 'dead' THEN 'failed' \
    WHEN r.job_state = 'pending' AND r.job_attempts > 0 THEN 'retrying' \
    WHEN r.job_state = 'delivered' THEN 'delivered' \
    ELSE 'waiting' END AS delivery_state \
    FROM (SELECT m.id, m.thread_id, m.sender_did, m.recipient_did, \
        m.tenant_id AS sender_tenant, m.recipient_tenant_id, m.subject, \
        SUBSTR(m.body, 1, 200) AS snippet, m.created_at, \
        d.state AS read_state, d.read_at, d.acked_at, d.mode, d.held, \
        (SELECT j.state FROM mail.delivery_jobs j WHERE j.message_id = m.id \
            AND j.target LIKE 'endpoint:%' \
            AND j.event IN ('message.received', 'wake.requested') \
            ORDER BY j.created_at DESC LIMIT 1) AS job_state, \
        (SELECT j.attempts FROM mail.delivery_jobs j WHERE j.message_id = m.id \
            AND j.target LIKE 'endpoint:%' \
            AND j.event IN ('message.received', 'wake.requested') \
            ORDER BY j.created_at DESC LIMIT 1) AS job_attempts \
        FROM mail.messages m \
        JOIN mail.deliveries d ON d.message_id = m.id AND d.recipient_did = m.recipient_did \
        WHERE m.recipient_tenant_id = ?1 AND (m.expires_at IS NULL OR m.expires_at > ?2)) r";

const INBOX_WHERE: &str = " WHERE (?3 = 'all' \
    OR (?3 = 'unread' AND x.read_state = 'unread') \
    OR (?3 = 'waiting' AND x.delivery_state = 'waiting') \
    OR (?3 = 'failed' AND x.delivery_state IN ('failed', 'retrying')) \
    OR (?3 = 'cross_tenant' AND x.sender_tenant <> x.recipient_tenant_id)) \
    AND (?4 IS NULL OR x.recipient_did = ?4) \
    AND (?5 IS NULL OR COALESCE(x.mode, 'pull') = ?5) \
    AND (?6 IS NULL OR LOWER(x.subject) LIKE ?6 OR LOWER(x.sender_did) LIKE ?6 \
        OR EXISTS (SELECT 1 FROM mail.messages b WHERE b.id = x.id AND LOWER(b.body) LIKE ?6)) \
    AND (?7 IS NULL OR x.id < ?7) \
    ORDER BY x.id DESC LIMIT ?8";

const COUNTS: &str = "SELECT COUNT(*), \
    COALESCE(SUM(CASE WHEN x.read_state = 'unread' THEN 1 ELSE 0 END), 0), \
    COALESCE(SUM(CASE WHEN x.delivery_state = 'waiting' THEN 1 ELSE 0 END), 0), \
    COALESCE(SUM(CASE WHEN x.delivery_state IN ('failed', 'retrying') THEN 1 ELSE 0 END), 0), \
    COALESCE(SUM(CASE WHEN x.sender_tenant <> x.recipient_tenant_id THEN 1 ELSE 0 END), 0)";

const SETTINGS_COLS: &str = "did, tenant_id, mode, wake_command, wake_host, wake_session, \
    wake_batch_secs, wake_timeout_secs, wake_cross_tenant, label, updated_by, updated_at";

const JOB_COLS: &str = "event, state, attempts, last_status, last_error, created_at, updated_at";

macro_rules! owner_store {
    ($name:ty, $row:ty, $sql:expr) => {
        impl $name {
            fn map_settings(row: &$row) -> DeliverySettings {
                use sqlx::Row;
                DeliverySettings {
                    did: row.get("did"),
                    tenant_id: row.get("tenant_id"),
                    mode: row.get("mode"),
                    wake_command: row.get("wake_command"),
                    wake_host: row.get("wake_host"),
                    wake_session: row.get("wake_session"),
                    wake_batch_secs: row.get::<i32, _>("wake_batch_secs") as i64,
                    wake_timeout_secs: row.get::<i32, _>("wake_timeout_secs") as i64,
                    wake_cross_tenant: row.get::<i32, _>("wake_cross_tenant") != 0,
                    label: row.get("label"),
                    updated_by: row.get("updated_by"),
                    updated_at: row.get("updated_at"),
                }
            }

            fn map_owner_row(row: &$row) -> OwnerRow {
                use sqlx::Row;
                OwnerRow {
                    id: row.get("id"),
                    thread_id: row.get("thread_id"),
                    sender_did: row.get("sender_did"),
                    recipient_did: row.get("recipient_did"),
                    sender_tenant_id: row.get("sender_tenant"),
                    recipient_tenant_id: row.get("recipient_tenant_id"),
                    subject: row.get("subject"),
                    snippet: row.get("snippet"),
                    created_at: row.get("created_at"),
                    read_state: row.get("read_state"),
                    read_at: row.get("read_at"),
                    acked_at: row.get("acked_at"),
                    mode: row.get("mode"),
                    held: row.get::<i32, _>("held") != 0,
                    delivery_state: row.get("delivery_state"),
                }
            }

            fn map_job(row: &$row) -> JobAttempt {
                use sqlx::Row;
                JobAttempt {
                    event: row.get("event"),
                    state: row.get("state"),
                    attempts: row.get::<i32, _>("attempts") as i64,
                    last_status: row.get::<Option<i32>, _>("last_status").map(i64::from),
                    last_error: row.get("last_error"),
                    created_at: row.get("created_at"),
                    updated_at: row.get("updated_at"),
                }
            }
        }

        #[async_trait::async_trait]
        impl OwnerStore for $name {
            async fn get_delivery_settings(
                &self,
                did: &str,
            ) -> anyhow::Result<Option<DeliverySettings>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!(
                    "SELECT {SETTINGS_COLS} FROM mail.delivery_settings WHERE did = ?1"
                )))
                .bind(did)
                .fetch_optional(&self.pool)
                .await
                .context("select mail.delivery_settings")?;
                Ok(row.as_ref().map(Self::map_settings))
            }

            async fn list_delivery_settings(
                &self,
                tenant_id: &str,
            ) -> anyhow::Result<Vec<DeliverySettings>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(&format!(
                    "SELECT {SETTINGS_COLS} FROM mail.delivery_settings \
                     WHERE tenant_id = ?1 ORDER BY did"
                )))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("list mail.delivery_settings")?;
                Ok(rows.iter().map(Self::map_settings).collect())
            }

            async fn put_delivery_settings(&self, s: &DeliverySettings) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(&format!(
                    "INSERT INTO mail.delivery_settings ({SETTINGS_COLS}) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
                     ON CONFLICT (did) DO UPDATE SET mode = excluded.mode, \
                     wake_command = excluded.wake_command, wake_host = excluded.wake_host, \
                     wake_session = excluded.wake_session, \
                     wake_batch_secs = excluded.wake_batch_secs, \
                     wake_timeout_secs = excluded.wake_timeout_secs, \
                     wake_cross_tenant = excluded.wake_cross_tenant, label = excluded.label, \
                     updated_by = excluded.updated_by, updated_at = excluded.updated_at"
                )))
                .bind(&s.did)
                .bind(&s.tenant_id)
                .bind(&s.mode)
                .bind(&s.wake_command)
                .bind(&s.wake_host)
                .bind(&s.wake_session)
                .bind(s.wake_batch_secs as i32)
                .bind(s.wake_timeout_secs as i32)
                .bind(i32::from(s.wake_cross_tenant))
                .bind(&s.label)
                .bind(&s.updated_by)
                .bind(s.updated_at)
                .execute(&self.pool)
                .await
                .context("upsert mail.delivery_settings")?;
                Ok(())
            }

            async fn set_contact_wake(
                &self,
                tenant_id: &str,
                recipient_did: &str,
                contact_did: &str,
                wake: bool,
                now: f64,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql("INSERT INTO mail.contact_wake \
                     (recipient_did, contact_did, tenant_id, wake, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT (recipient_did, contact_did) DO UPDATE SET \
                     wake = excluded.wake, updated_at = excluded.updated_at"))
                .bind(recipient_did)
                .bind(contact_did)
                .bind(tenant_id)
                .bind(i32::from(wake))
                .bind(now)
                .execute(&self.pool)
                .await
                .context("upsert mail.contact_wake")?;
                Ok(())
            }

            async fn contact_wake_flags(
                &self,
                recipient_did: &str,
            ) -> anyhow::Result<Vec<(String, bool)>> {
                let sql = $sql;
                let rows: Vec<(String, i32)> = sqlx::query_as(&sql(
                    "SELECT contact_did, wake FROM mail.contact_wake WHERE recipient_did = ?1",
                ))
                .bind(recipient_did)
                .fetch_all(&self.pool)
                .await
                .context("select mail.contact_wake")?;
                Ok(rows.into_iter().map(|(d, w)| (d, w != 0)).collect())
            }

            async fn contact_mail(&self, did: &str) -> anyhow::Result<Vec<ContactMail>> {
                let sql = $sql;
                let rows: Vec<(String, f64, i64)> = sqlx::query_as(&sql(
                    "SELECT CASE WHEN m.recipient_did = ?1 THEN m.sender_did \
                         ELSE m.recipient_did END AS contact, \
                     MAX(m.created_at), \
                     CAST(COALESCE(SUM(CASE WHEN m.recipient_did = ?1 AND d.held = 1 \
                         AND d.state = 'unread' THEN 1 ELSE 0 END), 0) AS BIGINT) \
                     FROM mail.messages m \
                     JOIN mail.deliveries d ON d.message_id = m.id \
                         AND d.recipient_did = m.recipient_did \
                     WHERE m.recipient_did = ?1 OR m.sender_did = ?1 \
                     GROUP BY contact ORDER BY MAX(m.created_at) DESC",
                ))
                .bind(did)
                .fetch_all(&self.pool)
                .await
                .context("select contact mail")?;
                Ok(rows
                    .into_iter()
                    .map(|(contact_did, last_at, waiting)| ContactMail {
                        contact_did,
                        last_at,
                        waiting,
                    })
                    .collect())
            }

            async fn owner_inbox(&self, f: &InboxFilter<'_>) -> anyhow::Result<Vec<OwnerRow>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(&format!("SELECT x.* FROM ({ROWS}) x{INBOX_WHERE}")))
                    .bind(f.tenant_id)
                    .bind(f.now)
                    .bind(f.folder.as_str())
                    .bind(f.recipient_did)
                    .bind(f.mode)
                    .bind(&f.pattern)
                    .bind(f.before)
                    .bind(f.limit)
                    .fetch_all(&self.pool)
                    .await
                    .context("select owner inbox")?;
                Ok(rows.iter().map(Self::map_owner_row).collect())
            }

            async fn owner_row(
                &self,
                tenant_id: &str,
                message_id: &str,
                now: f64,
            ) -> anyhow::Result<Option<OwnerRow>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!("SELECT x.* FROM ({ROWS}) x WHERE x.id = ?3")))
                    .bind(tenant_id)
                    .bind(now)
                    .bind(message_id)
                    .fetch_optional(&self.pool)
                    .await
                    .context("select owner message")?;
                Ok(row.as_ref().map(Self::map_owner_row))
            }

            async fn owner_counts(
                &self,
                tenant_id: &str,
                now: f64,
            ) -> anyhow::Result<FolderCounts> {
                let sql = $sql;
                let (all, unread, waiting, failed, cross_tenant): (i64, i64, i64, i64, i64) =
                    sqlx::query_as(&sql(&format!("{COUNTS} FROM ({ROWS}) x")))
                        .bind(tenant_id)
                        .bind(now)
                        .fetch_one(&self.pool)
                        .await
                        .context("count owner inbox")?;
                Ok(FolderCounts {
                    all,
                    unread,
                    waiting,
                    failed,
                    cross_tenant,
                })
            }

            async fn owner_unread_by_recipient(
                &self,
                tenant_id: &str,
            ) -> anyhow::Result<Vec<(String, i64)>> {
                let sql = $sql;
                let rows: Vec<(String, i64)> = sqlx::query_as(&sql(
                    "SELECT m.recipient_did, COUNT(*) FROM mail.messages m \
                     JOIN mail.deliveries d ON d.message_id = m.id \
                        AND d.recipient_did = m.recipient_did \
                     WHERE m.recipient_tenant_id = ?1 AND d.state = 'unread' \
                     GROUP BY m.recipient_did",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("count unread by recipient")?;
                Ok(rows)
            }

            async fn tenant_thread_ids(
                &self,
                tenant_id: &str,
                thread_id: &str,
                now: f64,
            ) -> anyhow::Result<Vec<String>> {
                let sql = $sql;
                let rows: Vec<(String,)> =
                    sqlx::query_as(&sql("SELECT id FROM mail.messages WHERE thread_id = ?1 \
                     AND (tenant_id = ?2 OR recipient_tenant_id = ?2) \
                     AND (expires_at IS NULL OR expires_at > ?3) ORDER BY id LIMIT 100"))
                    .bind(thread_id)
                    .bind(tenant_id)
                    .bind(now)
                    .fetch_all(&self.pool)
                    .await
                    .context("select tenant thread")?;
                Ok(rows.into_iter().map(|(id,)| id).collect())
            }

            async fn failed_deliveries(
                &self,
                tenant_id: &str,
                since: f64,
            ) -> anyhow::Result<Vec<FailedDelivery>> {
                use sqlx::Row;
                let sql = $sql;
                let rows = sqlx::query(&sql(
                    "SELECT e.did, j.id, j.message_id, j.state, j.attempts, j.last_status, \
                     j.last_error, j.updated_at FROM mail.delivery_jobs j \
                     JOIN mail.endpoints e ON j.target = 'endpoint:' || e.id \
                     WHERE e.tenant_id = ?1 AND j.updated_at > ?2 \
                     AND j.event IN ('message.received', 'wake.requested') \
                     AND (j.state = 'dead' OR (j.state = 'pending' AND j.attempts > 0)) \
                     ORDER BY j.updated_at DESC LIMIT 200",
                ))
                .bind(tenant_id)
                .bind(since)
                .fetch_all(&self.pool)
                .await
                .context("select failed deliveries")?;
                Ok(rows
                    .iter()
                    .map(|r| FailedDelivery {
                        did: r.get(0),
                        job_id: r.get(1),
                        message_id: r.get(2),
                        state: r.get(3),
                        attempts: r.get::<i32, _>(4) as i64,
                        last_status: r.get::<Option<i32>, _>(5).map(i64::from),
                        last_error: r.get(6),
                        updated_at: r.get(7),
                    })
                    .collect())
            }

            async fn endpoint_health(
                &self,
                tenant_id: &str,
                since: f64,
            ) -> anyhow::Result<Vec<EndpointHealth>> {
                let sql = $sql;
                let rows: Vec<(String, i64)> =
                    sqlx::query_as(&sql("SELECT e.did, COUNT(j.id) FROM mail.endpoints e \
                     LEFT JOIN mail.delivery_jobs j ON j.target = 'endpoint:' || e.id \
                        AND j.updated_at > ?2 \
                        AND j.event IN ('message.received', 'wake.requested') \
                        AND (j.state = 'dead' OR (j.state = 'pending' AND j.attempts > 0)) \
                     WHERE e.tenant_id = ?1 GROUP BY e.did"))
                    .bind(tenant_id)
                    .bind(since)
                    .fetch_all(&self.pool)
                    .await
                    .context("select endpoint health")?;
                Ok(rows
                    .into_iter()
                    .map(|(did, failures)| EndpointHealth { did, failures })
                    .collect())
            }

            async fn last_reads(&self, tenant_id: &str) -> anyhow::Result<Vec<(String, f64)>> {
                let sql = $sql;
                let rows: Vec<(String, f64)> = sqlx::query_as(&sql(
                    "SELECT d.recipient_did, MAX(d.read_at) FROM mail.deliveries d \
                     JOIN mail.messages m ON m.id = d.message_id \
                     WHERE m.recipient_tenant_id = ?1 AND d.read_at IS NOT NULL \
                     GROUP BY d.recipient_did",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("select last reads")?;
                Ok(rows)
            }

            async fn message_jobs(&self, message_id: &str) -> anyhow::Result<Vec<JobAttempt>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(&format!(
                    "SELECT {JOB_COLS} FROM mail.delivery_jobs WHERE message_id = ?1 \
                     AND target LIKE 'endpoint:%' ORDER BY created_at"
                )))
                .bind(message_id)
                .fetch_all(&self.pool)
                .await
                .context("select message jobs")?;
                Ok(rows.iter().map(Self::map_job).collect())
            }

            async fn last_test(&self, endpoint_id: &str) -> anyhow::Result<Option<JobAttempt>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!(
                    "SELECT {JOB_COLS} FROM mail.delivery_jobs WHERE target = ?1 \
                     AND event = 'endpoint.test' ORDER BY created_at DESC LIMIT 1"
                )))
                .bind(format!("endpoint:{endpoint_id}"))
                .fetch_optional(&self.pool)
                .await
                .context("select last endpoint test")?;
                Ok(row.as_ref().map(Self::map_job))
            }

            async fn notifications_read_before(
                &self,
                tenant_id: &str,
                user_id: &str,
            ) -> anyhow::Result<f64> {
                let sql = $sql;
                let row: Option<(f64,)> =
                    sqlx::query_as(&sql("SELECT read_before FROM mail.notification_reads \
                     WHERE tenant_id = ?1 AND user_id = ?2"))
                    .bind(tenant_id)
                    .bind(user_id)
                    .fetch_optional(&self.pool)
                    .await
                    .context("select notification read mark")?;
                Ok(row.map_or(0.0, |(t,)| t))
            }

            async fn mark_notifications_read(
                &self,
                tenant_id: &str,
                user_id: &str,
                before: f64,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(
                    "INSERT INTO mail.notification_reads (tenant_id, user_id, read_before) \
                     VALUES (?1, ?2, ?3) ON CONFLICT (tenant_id, user_id) DO UPDATE SET \
                     read_before = CASE WHEN excluded.read_before > \
                        mail.notification_reads.read_before THEN excluded.read_before \
                        ELSE mail.notification_reads.read_before END",
                ))
                .bind(tenant_id)
                .bind(user_id)
                .bind(before)
                .execute(&self.pool)
                .await
                .context("upsert notification read mark")?;
                Ok(())
            }
        }
    };
}

#[cfg(feature = "backend-sqlite")]
owner_store!(
    super::SqliteMailStore,
    sqlx::sqlite::SqliteRow,
    |sql: &str| sql.to_string()
);

#[cfg(feature = "backend-postgres")]
owner_store!(
    super::PostgresMailStore,
    sqlx::postgres::PgRow,
    |sql: &str| sql.replace('?', "$")
);
