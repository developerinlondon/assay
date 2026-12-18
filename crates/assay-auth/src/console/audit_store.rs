//! Storage for the chained tenant audit, its retention settings and the
//! export sink. Every row, from every writer, goes through
//! [`AuditChain::append_audit`], which takes the tenant's head under a lock.

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Serialize;

use super::chain::{AuditHead, Erasure, GENESIS, row_hash};
use super::store::AuditRecord;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AuditSettings {
    pub tenant_id: String,
    pub retention_days: i64,
    /// A shorter retention waiting out its delay.
    pub pending_days: Option<i64>,
    pub pending_at: Option<f64>,
    pub updated_at: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AuditSink {
    pub tenant_id: String,
    pub url: String,
    #[serde(skip)]
    pub secret_enc: String,
    pub cursor_seq: i64,
    pub created_at: f64,
    pub updated_at: f64,
    pub last_ok_at: Option<f64>,
    pub last_error_at: Option<f64>,
    pub last_error: Option<String>,
    pub last_test_at: Option<f64>,
}

/// What a prune removed and where the anchor moved.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Pruned {
    pub deleted: u64,
    pub through_seq: i64,
}

#[async_trait]
pub trait AuditChain: Send + Sync {
    /// Append `record` to its tenant's chain. With `collapse_secs`, a row
    /// with the same `dedupe_key` inside the window is bumped instead (not
    /// chained); when the window has closed, earlier collapsed counts are
    /// sealed with a chained `audit.rollup` row first. Returns the new seq,
    /// or `None` when the record collapsed.
    async fn append_audit(
        &self,
        record: &AuditRecord,
        collapse_secs: Option<f64>,
    ) -> Result<Option<i64>>;
    /// Count an append that failed, so verification can report it.
    async fn record_dropped(&self, tenant_id: &str) -> Result<()>;
    async fn audit_head(&self, tenant_id: &str) -> Result<Option<AuditHead>>;
    /// Every tenant with a chain.
    async fn audit_tenants(&self) -> Result<Vec<String>>;
    /// Chained rows with `seq > after_seq`, ascending.
    async fn audit_chain(
        &self,
        tenant_id: &str,
        after_seq: i64,
        limit: i64,
    ) -> Result<Vec<AuditRecord>>;
    /// Rows with no seq written at or after `since`.
    async fn count_unchained(&self, tenant_id: &str, since: f64) -> Result<i64>;
    /// Append `marker` (an `audit.retention.prune` row), then delete the
    /// contiguous chained prefix up to `through_seq` and unchained rows
    /// older than `cutoff`, and move the anchor to `through_seq`.
    async fn prune_audit(
        &self,
        marker: &AuditRecord,
        through_seq: i64,
        cutoff: f64,
    ) -> Result<Pruned>;
    async fn audit_settings(&self, tenant_id: &str) -> Result<Option<AuditSettings>>;
    async fn put_audit_settings(&self, settings: &AuditSettings) -> Result<()>;
    async fn all_audit_settings(&self) -> Result<Vec<AuditSettings>>;
    async fn audit_sink(&self, tenant_id: &str) -> Result<Option<AuditSink>>;
    async fn put_audit_sink(&self, sink: &AuditSink) -> Result<()>;
    async fn delete_audit_sink(&self, tenant_id: &str) -> Result<bool>;
    async fn all_audit_sinks(&self) -> Result<Vec<AuditSink>>;
    /// Record one delivery attempt: `cursor` moves only on success.
    async fn sink_progress(
        &self,
        tenant_id: &str,
        cursor: Option<i64>,
        error: Option<&str>,
        now: f64,
    ) -> Result<()>;
    /// Claim the once-a-minute test slot; `false` when it was taken.
    async fn claim_sink_test(&self, tenant_id: &str, now: f64) -> Result<bool>;
    /// `(id, seq)` of redacted rows and `(seq, detail)` of chained
    /// `account.erased` rows.
    async fn redaction_state(&self, tenant_id: &str) -> Result<Redactions>;
    /// Tenants with rows whose actor, subject or delegation contain `needle`.
    async fn tenants_mentioning(&self, needle: &str) -> Result<Vec<String>>;
    /// Redact every row of `marker.tenant_id` naming the erased user, then
    /// chain `marker` with `detail.rows` set to their ids, in one
    /// transaction. Returns the ids; nothing is chained when there are none.
    async fn erase_mentions(&self, erasure: &Erasure, marker: &AuditRecord) -> Result<Vec<String>>;
    /// Once per database: attribute each candidate of
    /// [`crate::agent_lifecycle::backfill`] to its founder, chaining a row
    /// for each. Returns how many this call attributed.
    async fn backfill_enrolled_by(&self, now: f64) -> Result<u64>;
}

pub type Redactions = (Vec<(String, i64)>, Vec<(i64, serde_json::Value)>);

fn like_needle(needle: &str) -> String {
    let escaped = needle
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

const MENTIONS: &str = "(actor LIKE ? ESCAPE '\\' OR subject LIKE ? ESCAPE '\\' \
     OR delegation LIKE ? ESCAPE '\\')";

const AUDIT_COLS: &str = "id, tenant_id, created_at, last_at, kind, action, outcome, actor, \
     agent_did, key_id, subject, detail, count, dedupe_key, source, seq, prev_hash, hash, delegation, \
     actor_salt, actor_digest, subject_salt, subject_digest, delegation_salt, delegation_digest, redacted";

macro_rules! audit_chain_impl {
    ($name:ty, $pool:ty, $db:ty, $row:ty, $conv:path, $map:path, $begin:expr, $lock:expr) => {
        impl HasConn for $name {
            type Pool = $pool;
            type Conn = sqlx::Transaction<'static, $db>;
        }

        async fn head_locked(
            conn: &mut <$db as sqlx::Database>::Connection,
            tenant: &str,
            now: f64,
        ) -> Result<(i64, String)> {
            use sqlx::Row;
            sqlx::query(&$conv(
                "INSERT INTO auth.tenant_audit_head
                     (tenant_id, seq, hash, chain_start, anchor_seq, anchor_hash, dropped, updated_at)
                 VALUES (?, 0, ?, ?, 0, ?, 0, ?)
                 ON CONFLICT (tenant_id) DO NOTHING",
            ))
            .bind(tenant)
            .bind(GENESIS)
            .bind(now)
            .bind(GENESIS)
            .bind(now)
            .execute(&mut *conn)
            .await
            .context("auth.tenant_audit_head upsert")?;
            let row = sqlx::query(&$conv(&format!(
                "SELECT seq, hash FROM auth.tenant_audit_head WHERE tenant_id = ?{}",
                $lock
            )))
            .bind(tenant)
            .fetch_one(&mut *conn)
            .await
            .context("auth.tenant_audit_head lock")?;
            Ok((row.try_get("seq")?, row.try_get("hash")?))
        }

        async fn insert_chained(
            conn: &mut <$db as sqlx::Database>::Connection,
            r: &AuditRecord,
            now: f64,
        ) -> Result<i64> {
            let (seq, prev) = head_locked(conn, &r.tenant_id, now).await?;
            let seq = seq + 1;
            let mut r = r.clone();
            if r.commit.actor_digest.is_none() {
                r.commit = crate::console::chain::commit_fields(&r);
            }
            let r = &r;
            let hash = row_hash(&prev, r, seq);
            sqlx::query(&$conv(&format!(
                "INSERT INTO auth.tenant_audit ({AUDIT_COLS})
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
            )))
            .bind(&r.id)
            .bind(&r.tenant_id)
            .bind(r.created_at)
            .bind(r.last_at)
            .bind(&r.kind)
            .bind(&r.action)
            .bind(&r.outcome)
            .bind(&r.actor)
            .bind(&r.agent_did)
            .bind(&r.key_id)
            .bind(&r.subject)
            .bind(r.detail.to_string())
            .bind(r.count)
            .bind(&r.dedupe_key)
            .bind(&r.source)
            .bind(seq)
            .bind(&prev)
            .bind(&hash)
            .bind(r.delegation.as_ref().map(|d| d.to_string()))
            .bind(&r.commit.actor_salt)
            .bind(&r.commit.actor_digest)
            .bind(&r.commit.subject_salt)
            .bind(&r.commit.subject_digest)
            .bind(&r.commit.delegation_salt)
            .bind(&r.commit.delegation_digest)
            .bind(r.commit.redacted)
            .execute(&mut *conn)
            .await
            .context("auth.tenant_audit insert")?;
            sqlx::query(&$conv(
                "UPDATE auth.tenant_audit_head SET seq = ?, hash = ?, updated_at = ? WHERE tenant_id = ?",
            ))
            .bind(seq)
            .bind(&hash)
            .bind(now)
            .bind(&r.tenant_id)
            .execute(&mut *conn)
            .await
            .context("auth.tenant_audit_head advance")?;
            Ok(seq)
        }

        /// Seal collapsed counts of `key` that grew past their last seal.
        async fn seal_rollups(
            conn: &mut <$db as sqlx::Database>::Connection,
            r: &AuditRecord,
            key: &str,
        ) -> Result<()> {
            use sqlx::Row;
            let rows = sqlx::query(&$conv(
                "SELECT id, kind, count, created_at, last_at FROM auth.tenant_audit
                 WHERE tenant_id = ? AND dedupe_key = ? AND count > COALESCE(sealed_count, 1)
                 ORDER BY created_at LIMIT 16",
            ))
            .bind(&r.tenant_id)
            .bind(key)
            .fetch_all(&mut *conn)
            .await
            .context("auth.tenant_audit rollup scan")?;
            for row in rows {
                let of: String = row.try_get("id")?;
                let count: i64 = row.try_get("count")?;
                let first: f64 = row.try_get("created_at")?;
                let last: f64 = row.try_get("last_at")?;
                let rollup = AuditRecord {
                    id: crate::console::routes::new_id("aud"),
                    kind: row.try_get("kind")?,
                    action: "audit.rollup".to_string(),
                    outcome: crate::console::store::OUTCOME_OK.to_string(),
                    actor: "system".to_string(),
                    agent_did: None,
                    key_id: None,
                    subject: None,
                    detail: serde_json::json!({
                        "of": of, "count": count,
                        "first_at_us": crate::console::chain::micros(first),
                        "last_at_us": crate::console::chain::micros(last),
                    }),
                    count: 1,
                    dedupe_key: None,
                    source: "system".to_string(),
                    seq: None,
                    prev_hash: None,
                    hash: None,
                    delegation: None,
                    commit: Default::default(),
                    ..r.clone()
                };
                insert_chained(conn, &rollup, r.created_at).await?;
                sqlx::query(&$conv("UPDATE auth.tenant_audit SET sealed_count = ? WHERE id = ?"))
                    .bind(count)
                    .bind(&of)
                    .execute(&mut *conn)
                    .await
                    .context("auth.tenant_audit seal")?;
            }
            Ok(())
        }

        pub(crate) async fn append_in(
            conn: &mut <$db as sqlx::Database>::Connection,
            r: &AuditRecord,
            collapse_secs: Option<f64>,
        ) -> Result<Option<i64>> {
            if let (Some(window), Some(key)) = (collapse_secs, r.dedupe_key.as_deref()) {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.tenant_audit SET count = count + 1, last_at = ?
                     WHERE tenant_id = ? AND dedupe_key = ? AND last_at >= ?",
                ))
                .bind(r.last_at)
                .bind(&r.tenant_id)
                .bind(key)
                .bind(r.last_at - window)
                .execute(&mut *conn)
                .await
                .context("auth.tenant_audit collapse")?;
                if res.rows_affected() > 0 {
                    return Ok(None);
                }
                seal_rollups(conn, r, key).await?;
            }
            insert_chained(conn, r, r.created_at).await.map(Some)
        }

        async fn backfill_in(conn: &mut <$name as HasConn>::Conn, now: f64) -> Result<u64> {
            use crate::agent_lifecycle::backfill::{BACKFILL_MARKER, CANDIDATES, DEAD_ACCOUNT, record};
            use sqlx::Row;
            let ran = sqlx::query(&$conv("SELECT 1 FROM engine.migrations WHERE module = ?"))
                .bind(BACKFILL_MARKER)
                .fetch_optional(&mut **conn)
                .await
                .context("enrolled_by backfill marker")?;
            if ran.is_some() {
                return Ok(0);
            }
            let rows = sqlx::query(&$conv(CANDIDATES))
                .bind(DEAD_ACCOUNT[0])
                .bind(DEAD_ACCOUNT[1])
                .bind(DEAD_ACCOUNT[2])
                .fetch_all(&mut **conn)
                .await
                .context("enrolled_by backfill candidates")?;
            let mut attributed = 0;
            for row in rows {
                let (id, tenant, did): (String, String, String) =
                    (row.try_get("id")?, row.try_get("tenant_id")?, row.try_get("did")?);
                // A racing boot may have attributed it since the scan.
                let set = sqlx::query(&$conv(
                    "UPDATE auth.agent_instances SET enrolled_by = ? WHERE id = ? AND enrolled_by IS NULL",
                ))
                .bind(&tenant)
                .bind(&id)
                .execute(&mut **conn)
                .await
                .context("enrolled_by backfill")?;
                if set.rows_affected() == 1 {
                    sqlx::query(&$conv(
                        "UPDATE auth.agent_keys SET added_by = ? WHERE instance_id = ? AND added_by IS NULL",
                    ))
                    .bind(&tenant)
                    .bind(&id)
                    .execute(&mut **conn)
                    .await
                    .context("added_by backfill")?;
                    insert_chained(&mut **conn, &record(&tenant, &id, &did, now), now).await?;
                    attributed += 1;
                }
            }
            sqlx::query(&$conv(
                "INSERT INTO engine.migrations (module, version) VALUES (?, 1) ON CONFLICT DO NOTHING",
            ))
            .bind(BACKFILL_MARKER)
            .execute(&mut **conn)
            .await
            .context("record enrolled_by backfill")?;
            Ok(attributed)
        }

        async fn in_tx<T, F>(pool: &<$name as HasConn>::Pool, f: F) -> Result<T>
        where
            F: for<'c> FnOnce(
                &'c mut <$name as HasConn>::Conn,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + Send + 'c>>,
        {
            let mut tx = pool.begin_with($begin).await.context("begin audit tx")?;
            match f(&mut tx).await {
                Ok(v) => {
                    tx.commit().await.context("commit audit tx")?;
                    Ok(v)
                }
                Err(e) => {
                    let _ = tx.rollback().await;
                    Err(e)
                }
            }
        }

        fn map_head(row: &$row) -> AuditHead {
            use sqlx::Row;
            AuditHead {
                tenant_id: row.get("tenant_id"),
                seq: row.get("seq"),
                hash: row.get("hash"),
                chain_start: row.get("chain_start"),
                anchor_seq: row.get("anchor_seq"),
                anchor_hash: row.get("anchor_hash"),
                dropped: row.get("dropped"),
            }
        }

        fn map_settings(row: &$row) -> AuditSettings {
            use sqlx::Row;
            AuditSettings {
                tenant_id: row.get("tenant_id"),
                retention_days: row.get("retention_days"),
                pending_days: row.get("pending_days"),
                pending_at: row.get("pending_at"),
                updated_at: row.get("updated_at"),
            }
        }

        fn map_sink(row: &$row) -> AuditSink {
            use sqlx::Row;
            AuditSink {
                tenant_id: row.get("tenant_id"),
                url: row.get("url"),
                secret_enc: row.get("secret_enc"),
                cursor_seq: row.get("cursor_seq"),
                created_at: row.get("created_at"),
                updated_at: row.get("updated_at"),
                last_ok_at: row.get("last_ok_at"),
                last_error_at: row.get("last_error_at"),
                last_error: row.get("last_error"),
                last_test_at: row.get("last_test_at"),
            }
        }

        #[async_trait]
        impl AuditChain for $name {
            async fn append_audit(
                &self,
                r: &AuditRecord,
                collapse_secs: Option<f64>,
            ) -> Result<Option<i64>> {
                let r = r.clone();
                in_tx(&self.pool, move |c| Box::pin(async move { append_in(&mut **c, &r, collapse_secs).await }))
                    .await
            }

            async fn record_dropped(&self, tenant_id: &str) -> Result<()> {
                let now = crate::console::chain::now_secs();
                sqlx::query(&$conv(crate::store::lifecycle::RECORD_DROPPED))
                .bind(tenant_id)
                .bind(GENESIS)
                .bind(now)
                .bind(GENESIS)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("auth.tenant_audit_head dropped")?;
                Ok(())
            }

            async fn audit_head(&self, tenant_id: &str) -> Result<Option<AuditHead>> {
                let row = sqlx::query(&$conv("SELECT * FROM auth.tenant_audit_head WHERE tenant_id = ?"))
                    .bind(tenant_id)
                    .fetch_optional(&self.pool)
                    .await
                    .context("auth.tenant_audit_head get")?;
                Ok(row.as_ref().map(map_head))
            }

            async fn audit_tenants(&self) -> Result<Vec<String>> {
                use sqlx::Row;
                let rows = sqlx::query("SELECT tenant_id FROM auth.tenant_audit_head")
                    .fetch_all(&self.pool)
                    .await
                    .context("auth.tenant_audit_head list")?;
                rows.iter().map(|r| Ok(r.try_get("tenant_id")?)).collect()
            }

            async fn audit_chain(
                &self,
                tenant_id: &str,
                after_seq: i64,
                limit: i64,
            ) -> Result<Vec<AuditRecord>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.tenant_audit WHERE tenant_id = ? AND seq > ?
                     ORDER BY seq LIMIT ?",
                ))
                .bind(tenant_id)
                .bind(after_seq)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
                .context("auth.tenant_audit chain")?;
                Ok(rows.iter().map($map).collect())
            }

            async fn count_unchained(&self, tenant_id: &str, since: f64) -> Result<i64> {
                use sqlx::Row;
                let row = sqlx::query(&$conv(
                    "SELECT COUNT(*) AS n FROM auth.tenant_audit
                     WHERE tenant_id = ? AND seq IS NULL AND created_at >= ?",
                ))
                .bind(tenant_id)
                .bind(since)
                .fetch_one(&self.pool)
                .await
                .context("auth.tenant_audit unchained")?;
                Ok(row.try_get::<i64, _>("n")?)
            }

            async fn prune_audit(
                &self,
                marker: &AuditRecord,
                through_seq: i64,
                cutoff: f64,
            ) -> Result<Pruned> {
                let marker = marker.clone();
                in_tx(&self.pool, move |c| {
                    Box::pin(async move {
                        use sqlx::Row;
                        let anchor = sqlx::query(&$conv(
                            "SELECT hash FROM auth.tenant_audit WHERE tenant_id = ? AND seq = ?",
                        ))
                        .bind(&marker.tenant_id)
                        .bind(through_seq)
                        .fetch_one(&mut **c)
                        .await
                        .context("auth.tenant_audit prune anchor")?;
                        let anchor_hash: String = anchor.try_get("hash")?;
                        insert_chained(&mut **c, &marker, marker.created_at).await?;
                        let chained = sqlx::query(&$conv(
                            "DELETE FROM auth.tenant_audit WHERE tenant_id = ? AND seq IS NOT NULL AND seq <= ?",
                        ))
                        .bind(&marker.tenant_id)
                        .bind(through_seq)
                        .execute(&mut **c)
                        .await
                        .context("auth.tenant_audit prune chained")?
                        .rows_affected();
                        let loose = sqlx::query(&$conv(
                            "DELETE FROM auth.tenant_audit WHERE tenant_id = ? AND seq IS NULL AND last_at < ?",
                        ))
                        .bind(&marker.tenant_id)
                        .bind(cutoff)
                        .execute(&mut **c)
                        .await
                        .context("auth.tenant_audit prune unchained")?
                        .rows_affected();
                        sqlx::query(&$conv(
                            "UPDATE auth.tenant_audit_head SET anchor_seq = ?, anchor_hash = ? WHERE tenant_id = ?",
                        ))
                        .bind(through_seq)
                        .bind(&anchor_hash)
                        .bind(&marker.tenant_id)
                        .execute(&mut **c)
                        .await
                        .context("auth.tenant_audit_head anchor")?;
                        Ok(Pruned { deleted: chained + loose, through_seq })
                    })
                })
                .await
            }

            async fn audit_settings(&self, tenant_id: &str) -> Result<Option<AuditSettings>> {
                let row = sqlx::query(&$conv("SELECT * FROM auth.audit_settings WHERE tenant_id = ?"))
                    .bind(tenant_id)
                    .fetch_optional(&self.pool)
                    .await
                    .context("auth.audit_settings get")?;
                Ok(row.as_ref().map(map_settings))
            }

            async fn put_audit_settings(&self, s: &AuditSettings) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.audit_settings
                         (tenant_id, retention_days, pending_days, pending_at, updated_at)
                     VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT (tenant_id) DO UPDATE SET retention_days = excluded.retention_days,
                         pending_days = excluded.pending_days, pending_at = excluded.pending_at,
                         updated_at = excluded.updated_at",
                ))
                .bind(&s.tenant_id)
                .bind(s.retention_days)
                .bind(s.pending_days)
                .bind(s.pending_at)
                .bind(s.updated_at)
                .execute(&self.pool)
                .await
                .context("auth.audit_settings put")?;
                Ok(())
            }

            async fn all_audit_settings(&self) -> Result<Vec<AuditSettings>> {
                let rows = sqlx::query("SELECT * FROM auth.audit_settings")
                    .fetch_all(&self.pool)
                    .await
                    .context("auth.audit_settings list")?;
                Ok(rows.iter().map(map_settings).collect())
            }

            async fn audit_sink(&self, tenant_id: &str) -> Result<Option<AuditSink>> {
                let row = sqlx::query(&$conv("SELECT * FROM auth.audit_sinks WHERE tenant_id = ?"))
                    .bind(tenant_id)
                    .fetch_optional(&self.pool)
                    .await
                    .context("auth.audit_sinks get")?;
                Ok(row.as_ref().map(map_sink))
            }

            async fn put_audit_sink(&self, s: &AuditSink) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.audit_sinks
                         (tenant_id, url, secret_enc, cursor_seq, created_at, updated_at)
                     VALUES (?, ?, ?, ?, ?, ?)
                     ON CONFLICT (tenant_id) DO UPDATE SET url = excluded.url,
                         secret_enc = excluded.secret_enc, updated_at = excluded.updated_at,
                         last_error = NULL, last_error_at = NULL",
                ))
                .bind(&s.tenant_id)
                .bind(&s.url)
                .bind(&s.secret_enc)
                .bind(s.cursor_seq)
                .bind(s.created_at)
                .bind(s.updated_at)
                .execute(&self.pool)
                .await
                .context("auth.audit_sinks put")?;
                Ok(())
            }

            async fn delete_audit_sink(&self, tenant_id: &str) -> Result<bool> {
                let n = sqlx::query(&$conv("DELETE FROM auth.audit_sinks WHERE tenant_id = ?"))
                    .bind(tenant_id)
                    .execute(&self.pool)
                    .await
                    .context("auth.audit_sinks delete")?
                    .rows_affected();
                Ok(n > 0)
            }

            async fn all_audit_sinks(&self) -> Result<Vec<AuditSink>> {
                let rows = sqlx::query("SELECT * FROM auth.audit_sinks")
                    .fetch_all(&self.pool)
                    .await
                    .context("auth.audit_sinks list")?;
                Ok(rows.iter().map(map_sink).collect())
            }

            async fn sink_progress(
                &self,
                tenant_id: &str,
                cursor: Option<i64>,
                error: Option<&str>,
                now: f64,
            ) -> Result<()> {
                let sql = match (cursor, error) {
                    (Some(_), _) => "UPDATE auth.audit_sinks SET cursor_seq = ?, last_ok_at = ?, last_error = ?
                                     WHERE tenant_id = ?",
                    (None, _) => "UPDATE auth.audit_sinks SET cursor_seq = COALESCE(?, cursor_seq),
                                     last_error_at = ?, last_error = ? WHERE tenant_id = ?",
                };
                sqlx::query(&$conv(sql))
                    .bind(cursor)
                    .bind(now)
                    .bind(error)
                    .bind(tenant_id)
                    .execute(&self.pool)
                    .await
                    .context("auth.audit_sinks progress")?;
                Ok(())
            }

            async fn claim_sink_test(&self, tenant_id: &str, now: f64) -> Result<bool> {
                let n = sqlx::query(&$conv(
                    "UPDATE auth.audit_sinks SET last_test_at = ?
                     WHERE tenant_id = ? AND (last_test_at IS NULL OR last_test_at <= ?)",
                ))
                .bind(now)
                .bind(tenant_id)
                .bind(now - 60.0)
                .execute(&self.pool)
                .await
                .context("auth.audit_sinks test slot")?
                .rows_affected();
                Ok(n == 1)
            }

            async fn redaction_state(&self, tenant_id: &str) -> Result<Redactions> {
                use sqlx::Row;
                let redacted = sqlx::query(&$conv(
                    "SELECT id, seq FROM auth.tenant_audit
                     WHERE tenant_id = ? AND redacted = ? AND seq IS NOT NULL",
                ))
                .bind(tenant_id)
                .bind(true)
                .fetch_all(&self.pool)
                .await
                .context("auth.tenant_audit redacted")?
                .iter()
                .map(|r| Ok((r.try_get("id")?, r.try_get("seq")?)))
                .collect::<Result<Vec<(String, i64)>>>()?;
                let erasures = sqlx::query(&$conv(
                    "SELECT seq, detail FROM auth.tenant_audit
                     WHERE tenant_id = ? AND action = ? AND seq IS NOT NULL",
                ))
                .bind(tenant_id)
                .bind(crate::console::chain::ACCOUNT_ERASED)
                .fetch_all(&self.pool)
                .await
                .context("auth.tenant_audit erasures")?
                .iter()
                .map(|r| {
                    let detail: String = r.try_get("detail")?;
                    Ok((r.try_get("seq")?, serde_json::from_str(&detail).unwrap_or_default()))
                })
                .collect::<Result<Vec<(i64, serde_json::Value)>>>()?;
                Ok((redacted, erasures))
            }

            async fn tenants_mentioning(&self, needle: &str) -> Result<Vec<String>> {
                use sqlx::Row;
                let like = like_needle(needle);
                let rows = sqlx::query(&$conv(&format!(
                    "SELECT DISTINCT tenant_id FROM auth.tenant_audit WHERE {MENTIONS}"
                )))
                .bind(&like)
                .bind(&like)
                .bind(&like)
                .fetch_all(&self.pool)
                .await
                .context("auth.tenant_audit mentions")?;
                rows.iter().map(|r| Ok(r.try_get("tenant_id")?)).collect()
            }

            async fn erase_mentions(
                &self,
                erasure: &Erasure,
                marker: &AuditRecord,
            ) -> Result<Vec<String>> {
                let (erasure, marker) = (erasure.clone(), marker.clone());
                in_tx(&self.pool, move |c| {
                    Box::pin(async move {
                        let like = like_needle(&erasure.user_id);
                        let rows = sqlx::query(&$conv(&format!(
                            "SELECT * FROM auth.tenant_audit WHERE tenant_id = ? AND {MENTIONS}"
                        )))
                        .bind(&marker.tenant_id)
                        .bind(&like)
                        .bind(&like)
                        .bind(&like)
                        .fetch_all(&mut **c)
                        .await
                        .context("auth.tenant_audit erase scan")?;
                        let mut ids = Vec::new();
                        for row in rows.iter().map($map) {
                            let Some(r) = erasure.redact(&row) else { continue };
                            sqlx::query(&$conv(
                                "UPDATE auth.tenant_audit
                                 SET actor = ?, subject = ?, delegation = ?, dedupe_key = NULL,
                                     actor_salt = ?, subject_salt = ?, delegation_salt = ?,
                                     redacted = ?
                                 WHERE id = ?",
                            ))
                            .bind(&r.actor)
                            .bind(&r.subject)
                            .bind(r.delegation.as_ref().map(|d| d.to_string()))
                            .bind(&r.commit.actor_salt)
                            .bind(&r.commit.subject_salt)
                            .bind(&r.commit.delegation_salt)
                            .bind(true)
                            .bind(&r.id)
                            .execute(&mut **c)
                            .await
                            .context("auth.tenant_audit redact")?;
                            ids.push(r.id);
                        }
                        if !ids.is_empty() {
                            let mut marker = marker;
                            marker.detail = serde_json::json!({ "rows": ids });
                            insert_chained(&mut **c, &marker, marker.created_at).await?;
                        }
                        Ok(ids)
                    })
                })
                .await
            }

            async fn backfill_enrolled_by(&self, now: f64) -> Result<u64> {
                in_tx(&self.pool, move |c| Box::pin(async move { backfill_in(c, now).await })).await
            }
        }
    };
}

/// The pooled connection and pool types of one backend.
pub trait HasConn {
    type Pool;
    type Conn;
}

#[cfg(feature = "backend-postgres")]
pub(crate) mod pg {
    use super::*;
    use crate::console::sql::{PostgresConsoleStore, pg::map_audit, pg::numbered};

    audit_chain_impl!(
        PostgresConsoleStore,
        sqlx::PgPool,
        sqlx::Postgres,
        sqlx::postgres::PgRow,
        numbered,
        map_audit,
        "BEGIN",
        " FOR UPDATE"
    );
}

#[cfg(feature = "backend-sqlite")]
pub(crate) mod sqlite {
    use super::*;
    use crate::console::sql::{SqliteConsoleStore, sqlite::map_audit, sqlite::verbatim};

    audit_chain_impl!(
        SqliteConsoleStore,
        sqlx::SqlitePool,
        sqlx::Sqlite,
        sqlx::sqlite::SqliteRow,
        verbatim,
        map_audit,
        "BEGIN IMMEDIATE",
        ""
    );

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn a_cancelled_transaction_leaves_nothing_open_for_the_next_caller() {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await
                .unwrap();
            sqlx::query("CREATE TABLE t (x INTEGER)")
                .execute(&pool)
                .await
                .unwrap();
            let stuck = in_tx(&pool, |c| {
                Box::pin(async move {
                    sqlx::query("INSERT INTO t VALUES (1)")
                        .execute(&mut **c)
                        .await?;
                    std::future::pending::<()>().await;
                    Ok(())
                })
            });
            let waited = tokio::time::timeout(std::time::Duration::from_millis(50), stuck).await;
            assert!(waited.is_err(), "cancelled mid-transaction");
            let n: i64 = in_tx(&pool, |c| {
                Box::pin(async move {
                    let n = sqlx::query_scalar("SELECT COUNT(*) FROM t")
                        .fetch_one(&mut **c)
                        .await?;
                    Ok(n)
                })
            })
            .await
            .unwrap();
            assert_eq!(n, 0, "the cancelled insert was rolled back");
        }
    }
}
