//! Storage accounting (§9): usage counters by tenant and agent, split by
//! backend; settings; increase requests; alert state; drift correction.
//! Counters move only by conditional updates inside one transaction, tenant
//! row first, then agent row.

use anyhow::Context;
use serde::Serialize;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Usage {
    pub db_bytes: i64,
    pub db_files: i64,
    pub s3_bytes: i64,
    pub s3_files: i64,
    pub reserved_bytes: i64,
}

impl Usage {
    pub fn used(&self) -> i64 {
        self.db_bytes + self.s3_bytes
    }
    pub fn files(&self) -> i64 {
        self.db_files + self.s3_files
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AgentUsage {
    pub did: String,
    pub usage: Usage,
    pub cap_bytes: Option<i64>,
    pub last_upload_at: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TenantSettings {
    pub max_file_bytes: Option<i64>,
    pub quota_bytes: Option<i64>,
    pub default_agent_cap_bytes: Option<i64>,
}

pub struct SettingsWrite<'a> {
    pub tenant_id: &'a str,
    pub settings: &'a TenantSettings,
    pub agent_caps: &'a [(String, Option<i64>)],
    pub by: &'a str,
    pub now: f64,
}

/// What a write replaced: the old settings and each named agent's old cap.
pub struct SettingsBefore {
    pub settings: TenantSettings,
    pub agent_caps: Vec<(String, Option<i64>)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Reserve {
    Ok,
    Tenant { headroom: i64 },
    Agent { headroom: i64 },
}

#[derive(Clone, Copy, Debug)]
pub struct Charge<'a> {
    pub tenant_id: &'a str,
    pub did: &'a str,
    pub bytes: i64,
    pub tenant_quota: i64,
    /// Applies when the agent row carries no cap of its own.
    pub default_cap: Option<i64>,
    pub now: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StorageRequest {
    pub id: String,
    pub tenant_id: String,
    pub did: String,
    pub current_cap_bytes: Option<i64>,
    pub requested_cap_bytes: i64,
    pub reason: String,
    pub state: String,
    pub decided_by: Option<String>,
    pub decided_cap_bytes: Option<i64>,
    pub decided_at: Option<f64>,
    pub created_at: f64,
}

pub enum RequestCreate {
    Created,
    PendingExists,
    DailyLimit,
}

pub enum Approve {
    Approved(Box<StorageRequest>),
    /// The cap changed since the request; the request is now `withdrawn`.
    Stale,
    NotPending,
}

#[async_trait::async_trait]
pub trait UsageStore: Send + Sync + 'static {
    async fn tenant_settings(&self, tenant_id: &str) -> anyhow::Result<TenantSettings>;
    async fn put_settings(&self, w: &SettingsWrite<'_>) -> anyhow::Result<SettingsBefore>;
    async fn tenant_usage(&self, tenant_id: &str) -> anyhow::Result<Usage>;
    async fn agent_usage(&self, tenant_id: &str, did: &str) -> anyhow::Result<AgentUsage>;
    /// Agents by used bytes, descending; `offset` pages.
    async fn agent_usages(
        &self,
        tenant_id: &str,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<Vec<AgentUsage>>;
    /// `(files, bytes)` in `verifying`, for the tenant or one agent.
    async fn verifying_totals(
        &self,
        tenant_id: &str,
        did: Option<&str>,
    ) -> anyhow::Result<(i64, i64)>;
    async fn create_request(
        &self,
        r: &StorageRequest,
        max_per_day: i64,
    ) -> anyhow::Result<RequestCreate>;
    async fn list_requests(
        &self,
        tenant_id: &str,
        state: Option<&str>,
        limit: i64,
    ) -> anyhow::Result<Vec<StorageRequest>>;
    async fn get_request(
        &self,
        id: &str,
        tenant_id: &str,
    ) -> anyhow::Result<Option<StorageRequest>>;
    async fn approve_request(
        &self,
        id: &str,
        tenant_id: &str,
        cap: i64,
        by: &str,
        now: f64,
    ) -> anyhow::Result<Approve>;
    async fn deny_request(
        &self,
        id: &str,
        tenant_id: &str,
        by: &str,
        now: f64,
    ) -> anyhow::Result<Option<StorageRequest>>;
    async fn alert_level(&self, scope_key: &str) -> anyhow::Result<i32>;
    async fn set_alert_level(&self, scope_key: &str, level: i32, now: f64) -> anyhow::Result<()>;
    /// Tenants with any usage row or upload session.
    async fn usage_tenants(&self) -> anyhow::Result<Vec<String>>;
    /// Overwrite one tenant's counters from the rows; the number of
    /// counter values that changed.
    async fn recompute_usage(&self, tenant_id: &str) -> anyhow::Result<i64>;
}

pub(super) const USAGE_COLS: &str = "db_bytes, db_files, s3_bytes, s3_files, reserved_bytes";

const ENSURE_TENANT: &str =
    "INSERT INTO mail.tenant_file_usage (tenant_id) VALUES (?1) ON CONFLICT DO NOTHING";
const ENSURE_AGENT: &str =
    "INSERT INTO mail.agent_file_usage (tenant_id, did) VALUES (?1, ?2) ON CONFLICT DO NOTHING";

/// `?3` bytes, `?4` limit; the column to grow is substituted for COL.
const CHARGE_TENANT: &str = "UPDATE mail.tenant_file_usage SET COL \
    WHERE tenant_id = ?1 AND db_bytes + s3_bytes + reserved_bytes + ?3 <= ?4";
const CHARGE_AGENT: &str = "UPDATE mail.agent_file_usage SET COL, last_upload_at = ?5 \
    WHERE tenant_id = ?1 AND did = ?2 AND (COALESCE(cap_bytes, ?4) IS NULL \
      OR db_bytes + s3_bytes + reserved_bytes + ?3 <= COALESCE(cap_bytes, ?4))";

/// Counter moves (§9.2); `?1` tenant, `?2` did, `?3` bytes.
pub(super) const TO_RESERVED: &str = "reserved_bytes = reserved_bytes + ?3";
pub(super) const TO_DB: &str = "db_bytes = db_bytes + ?3, db_files = db_files + 1";
pub(super) const RESERVED_TO_S3: &str = "reserved_bytes = reserved_bytes - ?3, \
    s3_bytes = s3_bytes + ?3, s3_files = s3_files + 1";
pub(super) const RELEASE: &str = "reserved_bytes = reserved_bytes - ?3";
pub(super) const REMOVE_DB: &str = "db_bytes = db_bytes - ?3, db_files = db_files - 1";
pub(super) const REMOVE_S3: &str = "s3_bytes = s3_bytes - ?3, s3_files = s3_files - 1";

const REQ_COLS: &str = "id, tenant_id, did, current_cap_bytes, requested_cap_bytes, reason, \
    state, decided_by, decided_cap_bytes, decided_at, created_at";

const RECOMPUTE_TENANT: &str = "UPDATE mail.tenant_file_usage SET \
    db_bytes = (SELECT COALESCE(SUM(size_bytes), 0) FROM mail.blobs b WHERE b.tenant_id = ?1 AND b.state = 'ready' AND b.storage = 'db'), \
    db_files = (SELECT COUNT(*) FROM mail.blobs b WHERE b.tenant_id = ?1 AND b.state = 'ready' AND b.storage = 'db'), \
    s3_bytes = (SELECT COALESCE(SUM(size_bytes), 0) FROM mail.blobs b WHERE b.tenant_id = ?1 AND b.state = 'ready' AND b.storage = 's3'), \
    s3_files = (SELECT COUNT(*) FROM mail.blobs b WHERE b.tenant_id = ?1 AND b.state = 'ready' AND b.storage = 's3'), \
    reserved_bytes = (SELECT COALESCE(SUM(size_bytes), 0) FROM mail.uploads u WHERE u.tenant_id = ?1 \
        AND u.state IN ('uploading', 'completing', 'verifying')) \
    WHERE tenant_id = ?1";
const RECOMPUTE_AGENTS: &str = "UPDATE mail.agent_file_usage SET \
    db_bytes = (SELECT COALESCE(SUM(size_bytes), 0) FROM mail.blobs b WHERE b.uploader_did = mail.agent_file_usage.did AND b.state = 'ready' AND b.storage = 'db'), \
    db_files = (SELECT COUNT(*) FROM mail.blobs b WHERE b.uploader_did = mail.agent_file_usage.did AND b.state = 'ready' AND b.storage = 'db'), \
    s3_bytes = (SELECT COALESCE(SUM(size_bytes), 0) FROM mail.blobs b WHERE b.uploader_did = mail.agent_file_usage.did AND b.state = 'ready' AND b.storage = 's3'), \
    s3_files = (SELECT COUNT(*) FROM mail.blobs b WHERE b.uploader_did = mail.agent_file_usage.did AND b.state = 'ready' AND b.storage = 's3'), \
    reserved_bytes = (SELECT COALESCE(SUM(size_bytes), 0) FROM mail.uploads u WHERE u.uploader_did = mail.agent_file_usage.did \
        AND u.state IN ('uploading', 'completing', 'verifying')) \
    WHERE tenant_id = ?1";
const ENSURE_TENANT_AGENTS: &str = "INSERT INTO mail.agent_file_usage (tenant_id, did) \
    SELECT DISTINCT tenant_id, uploader_did FROM mail.blobs WHERE tenant_id = ?1 \
    UNION SELECT DISTINCT tenant_id, uploader_did FROM mail.uploads WHERE tenant_id = ?1 \
    ON CONFLICT DO NOTHING";

macro_rules! usage_store {
    ($name:ty, $db:ty, $row:ty, $sql:expr, $pg:expr) => {
        impl $name {
            fn map_usage(r: &$row) -> Usage {
                use sqlx::Row;
                Usage {
                    db_bytes: r.get("db_bytes"),
                    db_files: r.get("db_files"),
                    s3_bytes: r.get("s3_bytes"),
                    s3_files: r.get("s3_files"),
                    reserved_bytes: r.get("reserved_bytes"),
                }
            }

            fn map_request(r: &$row) -> StorageRequest {
                use sqlx::Row;
                StorageRequest {
                    id: r.get("id"),
                    tenant_id: r.get("tenant_id"),
                    did: r.get("did"),
                    current_cap_bytes: r.get("current_cap_bytes"),
                    requested_cap_bytes: r.get("requested_cap_bytes"),
                    reason: r.get("reason"),
                    state: r.get("state"),
                    decided_by: r.get("decided_by"),
                    decided_cap_bytes: r.get("decided_cap_bytes"),
                    decided_at: r.get("decided_at"),
                    created_at: r.get("created_at"),
                }
            }

            /// Shared lock against drift correction (§9.2), then the rows.
            pub(super) async fn usage_lock(
                tx: &mut sqlx::Transaction<'_, $db>,
                tenant_id: &str,
                exclusive: bool,
            ) -> anyhow::Result<()> {
                Self::usage_lock_only(tx, tenant_id, exclusive).await?;
                let sql = $sql;
                sqlx::query(&sql(ENSURE_TENANT))
                    .bind(tenant_id)
                    .execute(&mut **tx)
                    .await
                    .context("ensure tenant usage row")?;
                Ok(())
            }

            /// The advisory lock alone, for callers that must not re-create
            /// the usage row of a tenant teardown may have just removed.
            pub(super) async fn usage_lock_only(
                tx: &mut sqlx::Transaction<'_, $db>,
                tenant_id: &str,
                exclusive: bool,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                if $pg {
                    let f = if exclusive {
                        "SELECT pg_advisory_xact_lock(hashtext(?1))"
                    } else {
                        "SELECT pg_advisory_xact_lock_shared(hashtext(?1))"
                    };
                    sqlx::query(&sql(f))
                        .bind(format!("files-usage:{tenant_id}"))
                        .execute(&mut **tx)
                        .await
                        .context("files usage lock")?;
                }
                Ok(())
            }

            /// Charge `c.bytes` against the quota and the agent cap, growing
            /// `col` (reserved or DB-used). Leaves the transaction open.
            pub(super) async fn charge_in(
                tx: &mut sqlx::Transaction<'_, $db>,
                c: &Charge<'_>,
                col: &str,
            ) -> anyhow::Result<Reserve> {
                let sql = $sql;
                Self::usage_lock(tx, c.tenant_id, false).await?;
                sqlx::query(&sql(ENSURE_AGENT))
                    .bind(c.tenant_id)
                    .bind(c.did)
                    .execute(&mut **tx)
                    .await
                    .context("ensure agent usage")?;
                let t = sqlx::query(&sql(&CHARGE_TENANT.replace("COL", col)))
                    .bind(c.tenant_id)
                    .bind(c.did)
                    .bind(c.bytes)
                    .bind(c.tenant_quota)
                    .execute(&mut **tx)
                    .await
                    .context("charge tenant")?
                    .rows_affected();
                if t == 0 {
                    let u = Self::usage_in(tx, c.tenant_id).await?;
                    return Ok(Reserve::Tenant {
                        headroom: (c.tenant_quota - u.used() - u.reserved_bytes).max(0),
                    });
                }
                let a = sqlx::query(&sql(&CHARGE_AGENT.replace("COL", col)))
                    .bind(c.tenant_id)
                    .bind(c.did)
                    .bind(c.bytes)
                    .bind(c.default_cap)
                    .bind(c.now)
                    .execute(&mut **tx)
                    .await
                    .context("charge agent")?
                    .rows_affected();
                if a == 0 {
                    let row = sqlx::query(&sql(&format!(
                        "SELECT {USAGE_COLS}, cap_bytes FROM mail.agent_file_usage \
                         WHERE tenant_id = ?1 AND did = ?2"
                    )))
                    .bind(c.tenant_id)
                    .bind(c.did)
                    .fetch_one(&mut **tx)
                    .await
                    .context("agent usage")?;
                    let u = Self::map_usage(&row);
                    let cap: Option<i64> = sqlx::Row::get(&row, "cap_bytes");
                    let cap = cap.or(c.default_cap).unwrap_or(i64::MAX);
                    return Ok(Reserve::Agent {
                        headroom: (cap - u.used() - u.reserved_bytes).max(0),
                    });
                }
                Ok(Reserve::Ok)
            }

            /// Apply one counter move to both rows.
            pub(super) async fn move_in(
                tx: &mut sqlx::Transaction<'_, $db>,
                tenant_id: &str,
                did: &str,
                bytes: i64,
                set: &str,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                for table in ["tenant_file_usage", "agent_file_usage"] {
                    let filter = if table == "tenant_file_usage" {
                        "tenant_id = ?1 AND ?2 = ?2"
                    } else {
                        "tenant_id = ?1 AND did = ?2"
                    };
                    sqlx::query(&sql(&format!(
                        "UPDATE mail.{table} SET {set} WHERE {filter}"
                    )))
                    .bind(tenant_id)
                    .bind(did)
                    .bind(bytes)
                    .execute(&mut **tx)
                    .await
                    .with_context(|| format!("usage move on {table}"))?;
                }
                Ok(())
            }

            async fn usage_in(
                tx: &mut sqlx::Transaction<'_, $db>,
                tenant_id: &str,
            ) -> anyhow::Result<Usage> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!(
                    "SELECT {USAGE_COLS} FROM mail.tenant_file_usage WHERE tenant_id = ?1"
                )))
                .bind(tenant_id)
                .fetch_optional(&mut **tx)
                .await
                .context("tenant usage")?;
                Ok(row.as_ref().map(Self::map_usage).unwrap_or_default())
            }
        }

        #[async_trait::async_trait]
        impl UsageStore for $name {
            async fn tenant_settings(&self, tenant_id: &str) -> anyhow::Result<TenantSettings> {
                let sql = $sql;
                let row: Option<(Option<i64>, Option<i64>, Option<i64>)> = sqlx::query_as(&sql(
                    "SELECT max_file_bytes, quota_bytes, default_agent_cap_bytes \
                     FROM mail.tenant_file_settings WHERE tenant_id = ?1",
                ))
                .bind(tenant_id)
                .fetch_optional(&self.pool)
                .await
                .context("tenant file settings")?;
                Ok(row
                    .map(|(m, q, d)| TenantSettings {
                        max_file_bytes: m,
                        quota_bytes: q,
                        default_agent_cap_bytes: d,
                    })
                    .unwrap_or_default())
            }

            async fn put_settings(&self, w: &SettingsWrite<'_>) -> anyhow::Result<SettingsBefore> {
                let sql = $sql;
                let before = self.tenant_settings(w.tenant_id).await?;
                let mut tx = self.pool.begin().await.context("begin settings")?;
                Self::usage_lock(&mut tx, w.tenant_id, false).await?;
                sqlx::query(&sql(
                    "INSERT INTO mail.tenant_file_settings (tenant_id, max_file_bytes, quota_bytes, \
                     default_agent_cap_bytes, updated_by, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                     ON CONFLICT (tenant_id) DO UPDATE SET max_file_bytes = ?2, quota_bytes = ?3, \
                     default_agent_cap_bytes = ?4, updated_by = ?5, updated_at = ?6",
                ))
                .bind(w.tenant_id)
                .bind(w.settings.max_file_bytes)
                .bind(w.settings.quota_bytes)
                .bind(w.settings.default_agent_cap_bytes)
                .bind(w.by)
                .bind(w.now)
                .execute(&mut *tx)
                .await
                .context("write file settings")?;
                let mut old_caps = Vec::new();
                for (did, cap) in w.agent_caps {
                    sqlx::query(&sql(ENSURE_AGENT))
                        .bind(w.tenant_id)
                        .bind(did)
                        .execute(&mut *tx)
                        .await
                        .context("ensure agent usage")?;
                    let (old,): (Option<i64>,) = sqlx::query_as(&sql(
                        "SELECT cap_bytes FROM mail.agent_file_usage WHERE tenant_id = ?1 AND did = ?2",
                    ))
                    .bind(w.tenant_id)
                    .bind(did)
                    .fetch_one(&mut *tx)
                    .await
                    .context("old agent cap")?;
                    sqlx::query(&sql(
                        "UPDATE mail.agent_file_usage SET cap_bytes = ?3 WHERE tenant_id = ?1 AND did = ?2",
                    ))
                    .bind(w.tenant_id)
                    .bind(did)
                    .bind(cap)
                    .execute(&mut *tx)
                    .await
                    .context("set agent cap")?;
                    old_caps.push((did.clone(), old));
                }
                tx.commit().await.context("commit settings")?;
                Ok(SettingsBefore {
                    settings: before,
                    agent_caps: old_caps,
                })
            }

            async fn tenant_usage(&self, tenant_id: &str) -> anyhow::Result<Usage> {
                let mut tx = self.pool.begin().await.context("begin usage read")?;
                let u = Self::usage_in(&mut tx, tenant_id).await?;
                tx.commit().await.context("end usage read")?;
                Ok(u)
            }

            async fn agent_usage(&self, tenant_id: &str, did: &str) -> anyhow::Result<AgentUsage> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!(
                    "SELECT did, {USAGE_COLS}, cap_bytes, last_upload_at FROM mail.agent_file_usage \
                     WHERE tenant_id = ?1 AND did = ?2"
                )))
                .bind(tenant_id)
                .bind(did)
                .fetch_optional(&self.pool)
                .await
                .context("agent usage")?;
                Ok(row
                    .as_ref()
                    .map(Self::map_agent)
                    .unwrap_or_else(|| AgentUsage {
                        did: did.to_string(),
                        ..AgentUsage::default()
                    }))
            }

            async fn agent_usages(
                &self,
                tenant_id: &str,
                limit: i64,
                offset: i64,
            ) -> anyhow::Result<Vec<AgentUsage>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(&format!(
                    "SELECT did, {USAGE_COLS}, cap_bytes, last_upload_at FROM mail.agent_file_usage \
                     WHERE tenant_id = ?1 ORDER BY db_bytes + s3_bytes DESC, did LIMIT ?2 OFFSET ?3"
                )))
                .bind(tenant_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await
                .context("agent usages")?;
                Ok(rows.iter().map(Self::map_agent).collect())
            }

            async fn verifying_totals(
                &self,
                tenant_id: &str,
                did: Option<&str>,
            ) -> anyhow::Result<(i64, i64)> {
                let sql = $sql;
                let (n, b): (i64, i64) = sqlx::query_as(&sql(
                    "SELECT COUNT(*), CAST(COALESCE(SUM(size_bytes), 0) AS BIGINT) FROM mail.uploads \
                     WHERE tenant_id = ?1 AND (?2 IS NULL OR uploader_did = ?2) AND state = 'verifying'",
                ))
                .bind(tenant_id)
                .bind(did)
                .fetch_one(&self.pool)
                .await
                .context("verifying totals")?;
                Ok((n, b))
            }

            async fn create_request(
                &self,
                r: &StorageRequest,
                max_per_day: i64,
            ) -> anyhow::Result<RequestCreate> {
                let sql = $sql;
                let mut tx = self.pool.begin().await.context("begin request")?;
                Self::usage_lock(&mut tx, &r.tenant_id, false).await?;
                let (today,): (i64,) = sqlx::query_as(&sql(
                    "SELECT COUNT(*) FROM mail.storage_requests WHERE did = ?1 AND created_at > ?2",
                ))
                .bind(&r.did)
                .bind(r.created_at - 86_400.0)
                .fetch_one(&mut *tx)
                .await
                .context("count requests")?;
                if today >= max_per_day {
                    return Ok(RequestCreate::DailyLimit);
                }
                let inserted = sqlx::query(&sql(&format!(
                    "INSERT INTO mail.storage_requests ({REQ_COLS}) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', NULL, NULL, NULL, ?7) \
                     ON CONFLICT (did) WHERE state = 'pending' DO NOTHING"
                )))
                .bind(&r.id)
                .bind(&r.tenant_id)
                .bind(&r.did)
                .bind(r.current_cap_bytes)
                .bind(r.requested_cap_bytes)
                .bind(&r.reason)
                .bind(r.created_at)
                .execute(&mut *tx)
                .await
                .context("insert request")?
                .rows_affected();
                if inserted == 0 {
                    return Ok(RequestCreate::PendingExists);
                }
                tx.commit().await.context("commit request")?;
                Ok(RequestCreate::Created)
            }

            async fn list_requests(
                &self,
                tenant_id: &str,
                state: Option<&str>,
                limit: i64,
            ) -> anyhow::Result<Vec<StorageRequest>> {
                let sql = $sql;
                let rows = sqlx::query(&sql(&format!(
                    "SELECT {REQ_COLS} FROM mail.storage_requests WHERE tenant_id = ?1 \
                     AND (?2 IS NULL OR state = ?2) ORDER BY created_at DESC LIMIT ?3"
                )))
                .bind(tenant_id)
                .bind(state)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
                .context("list requests")?;
                Ok(rows.iter().map(Self::map_request).collect())
            }

            async fn get_request(
                &self,
                id: &str,
                tenant_id: &str,
            ) -> anyhow::Result<Option<StorageRequest>> {
                let sql = $sql;
                let row = sqlx::query(&sql(&format!(
                    "SELECT {REQ_COLS} FROM mail.storage_requests WHERE id = ?1 AND tenant_id = ?2"
                )))
                .bind(id)
                .bind(tenant_id)
                .fetch_optional(&self.pool)
                .await
                .context("get request")?;
                Ok(row.as_ref().map(Self::map_request))
            }

            async fn approve_request(
                &self,
                id: &str,
                tenant_id: &str,
                cap: i64,
                by: &str,
                now: f64,
            ) -> anyhow::Result<Approve> {
                let sql = $sql;
                let Some(req) = self.get_request(id, tenant_id).await? else {
                    return Ok(Approve::NotPending);
                };
                let mut tx = self.pool.begin().await.context("begin approve")?;
                Self::usage_lock(&mut tx, tenant_id, false).await?;
                let moved = sqlx::query(&sql(
                    "UPDATE mail.storage_requests SET state = 'approved', decided_by = ?3, \
                     decided_cap_bytes = ?4, decided_at = ?5 \
                     WHERE id = ?1 AND tenant_id = ?2 AND state = 'pending'",
                ))
                .bind(id)
                .bind(tenant_id)
                .bind(by)
                .bind(cap)
                .bind(now)
                .execute(&mut *tx)
                .await
                .context("approve request")?
                .rows_affected();
                if moved == 0 {
                    return Ok(Approve::NotPending);
                }
                sqlx::query(&sql(ENSURE_AGENT))
                    .bind(tenant_id)
                    .bind(&req.did)
                    .execute(&mut *tx)
                    .await
                    .context("ensure agent usage")?;
                let set = sqlx::query(&sql(
                    "UPDATE mail.agent_file_usage SET cap_bytes = ?3 WHERE tenant_id = ?1 \
                     AND did = ?2 AND cap_bytes IS NOT DISTINCT FROM ?4",
                ))
                .bind(tenant_id)
                .bind(&req.did)
                .bind(cap)
                .bind(req.current_cap_bytes)
                .execute(&mut *tx)
                .await
                .context("apply approved cap")?
                .rows_affected();
                if set == 0 {
                    drop(tx);
                    sqlx::query(&sql(
                        "UPDATE mail.storage_requests SET state = 'withdrawn', decided_by = ?3, \
                         decided_at = ?4 WHERE id = ?1 AND tenant_id = ?2 AND state = 'pending'",
                    ))
                    .bind(id)
                    .bind(tenant_id)
                    .bind(by)
                    .bind(now)
                    .execute(&self.pool)
                    .await
                    .context("withdraw stale request")?;
                    return Ok(Approve::Stale);
                }
                tx.commit().await.context("commit approve")?;
                Ok(Approve::Approved(Box::new(StorageRequest {
                    state: "approved".into(),
                    decided_by: Some(by.to_string()),
                    decided_cap_bytes: Some(cap),
                    decided_at: Some(now),
                    ..req
                })))
            }

            async fn deny_request(
                &self,
                id: &str,
                tenant_id: &str,
                by: &str,
                now: f64,
            ) -> anyhow::Result<Option<StorageRequest>> {
                let sql = $sql;
                let moved = sqlx::query(&sql(
                    "UPDATE mail.storage_requests SET state = 'denied', decided_by = ?3, decided_at = ?4 \
                     WHERE id = ?1 AND tenant_id = ?2 AND state = 'pending'",
                ))
                .bind(id)
                .bind(tenant_id)
                .bind(by)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("deny request")?
                .rows_affected();
                if moved == 0 {
                    return Ok(None);
                }
                self.get_request(id, tenant_id).await
            }

            async fn alert_level(&self, scope_key: &str) -> anyhow::Result<i32> {
                let sql = $sql;
                let row: Option<(i32,)> = sqlx::query_as(&sql(
                    "SELECT level FROM mail.file_alert_state WHERE scope_key = ?1",
                ))
                .bind(scope_key)
                .fetch_optional(&self.pool)
                .await
                .context("alert level")?;
                Ok(row.map(|r| r.0).unwrap_or(0))
            }

            async fn set_alert_level(
                &self,
                scope_key: &str,
                level: i32,
                now: f64,
            ) -> anyhow::Result<()> {
                let sql = $sql;
                sqlx::query(&sql(
                    "INSERT INTO mail.file_alert_state (scope_key, level, updated_at) VALUES (?1, ?2, ?3) \
                     ON CONFLICT (scope_key) DO UPDATE SET level = ?2, updated_at = ?3",
                ))
                .bind(scope_key)
                .bind(level)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("set alert level")?;
                Ok(())
            }

            async fn usage_tenants(&self) -> anyhow::Result<Vec<String>> {
                let sql = $sql;
                let rows: Vec<(String,)> = sqlx::query_as(&sql(
                    "SELECT tenant_id FROM mail.tenant_file_usage \
                     UNION SELECT DISTINCT tenant_id FROM mail.blobs \
                     UNION SELECT DISTINCT tenant_id FROM mail.uploads",
                ))
                .fetch_all(&self.pool)
                .await
                .context("usage tenants")?;
                Ok(rows.into_iter().map(|r| r.0).collect())
            }

            async fn recompute_usage(&self, tenant_id: &str) -> anyhow::Result<i64> {
                let sql = $sql;
                let snapshot = |rows: Vec<$row>| -> Vec<(String, Usage)> {
                    rows.iter()
                        .map(|r| (sqlx::Row::get::<String, _>(r, "did"), Self::map_usage(r)))
                        .collect()
                };
                let select = format!(
                    "SELECT '' AS did, {USAGE_COLS} FROM mail.tenant_file_usage WHERE tenant_id = ?1 \
                     UNION ALL SELECT did, {USAGE_COLS} FROM mail.agent_file_usage WHERE tenant_id = ?1"
                );
                let mut tx = self.pool.begin().await.context("begin drift")?;
                Self::usage_lock(&mut tx, tenant_id, true).await?;
                sqlx::query(&sql(ENSURE_TENANT_AGENTS))
                    .bind(tenant_id)
                    .execute(&mut *tx)
                    .await
                    .context("ensure agent rows")?;
                let before = snapshot(
                    sqlx::query(&sql(&select))
                        .bind(tenant_id)
                        .fetch_all(&mut *tx)
                        .await
                        .context("usage before")?,
                );
                for stmt in [RECOMPUTE_TENANT, RECOMPUTE_AGENTS] {
                    sqlx::query(&sql(stmt))
                        .bind(tenant_id)
                        .execute(&mut *tx)
                        .await
                        .context("recompute usage")?;
                }
                let after = snapshot(
                    sqlx::query(&sql(&select))
                        .bind(tenant_id)
                        .fetch_all(&mut *tx)
                        .await
                        .context("usage after")?,
                );
                tx.commit().await.context("commit drift")?;
                Ok(after.iter().filter(|a| !before.contains(a)).count() as i64)
            }
        }

        impl $name {
            fn map_agent(r: &$row) -> AgentUsage {
                use sqlx::Row;
                AgentUsage {
                    did: r.get("did"),
                    usage: Self::map_usage(r),
                    cap_bytes: r.get("cap_bytes"),
                    last_upload_at: r.get("last_upload_at"),
                }
            }
        }
    };
}

#[cfg(feature = "backend-sqlite")]
usage_store!(
    super::SqliteMailStore,
    sqlx::Sqlite,
    sqlx::sqlite::SqliteRow,
    |sql: &str| sql.to_string(),
    false
);

#[cfg(feature = "backend-postgres")]
usage_store!(
    super::PostgresMailStore,
    sqlx::Postgres,
    sqlx::postgres::PgRow,
    |sql: &str| sql.replace('?', "$"),
    true
);
