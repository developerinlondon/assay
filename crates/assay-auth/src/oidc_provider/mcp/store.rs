//! Persistence for MCP client registrations and device-authorization codes.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;

#[derive(Clone, Debug, PartialEq)]
pub struct ClientRegistration {
    pub client_id: String,
    /// `dcr` (RFC 7591) or `cimd` (client ID metadata document).
    pub kind: String,
    pub created_at: f64,
    pub last_used_at: f64,
    pub expires_at: f64,
}

pub const KIND_DCR: &str = "dcr";
pub const KIND_CIMD: &str = "cimd";
/// A metadata-document row that never issued a token is dropped this long
/// after it was first fetched, however often it is refreshed.
pub const NEVER_USED_MAX_AGE_SECS: f64 = 90_000.0;

pub const DEVICE_PENDING: &str = "pending";
pub const DEVICE_APPROVED: &str = "approved";
pub const DEVICE_DENIED: &str = "denied";
pub const DEVICE_CONSUMED: &str = "consumed";

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceGrant {
    pub device_code_hash: String,
    /// Normalised: upper-case, no separator.
    pub user_code: String,
    pub client_id: String,
    pub scopes: Vec<String>,
    pub status: String,
    /// Agent instance DID, set on approval.
    pub subject: Option<String>,
    pub interval_secs: i64,
    pub last_poll_at: f64,
    pub created_at: f64,
    pub expires_at: f64,
}

#[async_trait]
pub trait McpStore: Send + Sync + 'static {
    async fn put_registration(&self, reg: &ClientRegistration) -> Result<()>;
    async fn get_registration(&self, client_id: &str) -> Result<Option<ClientRegistration>>;
    async fn delete_registration(&self, client_id: &str) -> Result<()>;
    /// Client ids to forget: RFC 7591 rows past `expires_at`; metadata-document
    /// rows that never issued a token, an hour past cache expiry or 25 hours
    /// after their first fetch; and
    /// metadata-document rows with no token since `cimd_idle_before`. The
    /// caller deletes the client row first, then the registration.
    async fn expired_registrations(
        &self,
        now: f64,
        cimd_idle_before: f64,
        limit: i64,
    ) -> Result<Vec<String>>;
    /// Record that the client obtained a token: move `last_used_at` (and,
    /// for RFC 7591 rows, `expires_at` to `dcr_expires_at`), at most hourly.
    /// Updates only; a missing row stays missing.
    async fn mark_registration_used(
        &self,
        client_id: &str,
        now: f64,
        dcr_expires_at: f64,
    ) -> Result<()>;
    /// Live RFC 7591 registrations (metadata-document rows excluded).
    async fn count_dcr_registrations(&self) -> Result<i64>;
    /// The oldest RFC 7591 registration that never obtained a token.
    async fn oldest_unused_dcr(&self) -> Result<Option<String>>;

    async fn create_device(&self, grant: &DeviceGrant) -> Result<()>;
    async fn get_device(&self, device_code_hash: &str) -> Result<Option<DeviceGrant>>;
    async fn get_device_by_user_code(&self, user_code: &str) -> Result<Option<DeviceGrant>>;
    /// Move a pending, unexpired grant to `status`. Returns false when the
    /// grant was not pending (already decided) or has expired.
    async fn decide_device(
        &self,
        user_code: &str,
        status: &str,
        subject: Option<&str>,
        now: f64,
    ) -> Result<bool>;
    async fn record_poll(&self, device_code_hash: &str, now: f64, interval_secs: i64)
    -> Result<()>;
    /// Atomically move an approved grant to consumed. False if another
    /// poll already consumed it.
    async fn consume_device(&self, device_code_hash: &str) -> Result<bool>;
    async fn delete_expired_devices(&self, now: f64) -> Result<u64>;
}

fn encode_scopes(v: &[String]) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string())
}

fn decode_scopes(s: &str) -> Vec<String> {
    serde_json::from_str(s).unwrap_or_default()
}

macro_rules! mcp_store_impl {
    ($name:ident, $pool:ty, $row:ty, $conv:path) => {
        #[derive(Clone)]
        pub struct $name {
            pool: $pool,
        }

        impl $name {
            pub fn new(pool: $pool) -> Self {
                Self { pool }
            }
            pub fn into_dyn(self) -> Arc<dyn McpStore> {
                Arc::new(self)
            }
        }

        fn map_registration(row: &$row) -> ClientRegistration {
            use sqlx::Row;
            ClientRegistration {
                client_id: row.get("client_id"),
                kind: row.get("kind"),
                created_at: row.get("created_at"),
                last_used_at: row.get("last_used_at"),
                expires_at: row.get("expires_at"),
            }
        }

        fn map_device(row: &$row) -> DeviceGrant {
            use sqlx::Row;
            DeviceGrant {
                device_code_hash: row.get("device_code_hash"),
                user_code: row.get("user_code"),
                client_id: row.get("client_id"),
                scopes: decode_scopes(&row.get::<String, _>("scopes")),
                status: row.get("status"),
                subject: row.get("subject"),
                interval_secs: row.get("interval_secs"),
                last_poll_at: row.get("last_poll_at"),
                created_at: row.get("created_at"),
                expires_at: row.get("expires_at"),
            }
        }

        #[async_trait]
        impl McpStore for $name {
            async fn put_registration(&self, r: &ClientRegistration) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.oidc_client_registrations
                         (client_id, kind, created_at, last_used_at, expires_at)
                     VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT (client_id) DO UPDATE
                         SET kind = excluded.kind,
                             expires_at = excluded.expires_at",
                ))
                .bind(&r.client_id)
                .bind(&r.kind)
                .bind(r.created_at)
                .bind(r.last_used_at)
                .bind(r.expires_at)
                .execute(&self.pool)
                .await
                .context("auth.oidc_client_registrations upsert")?;
                Ok(())
            }

            async fn get_registration(
                &self,
                client_id: &str,
            ) -> Result<Option<ClientRegistration>> {
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.oidc_client_registrations WHERE client_id = ?",
                ))
                .bind(client_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.oidc_client_registrations get")?;
                Ok(row.as_ref().map(map_registration))
            }

            async fn delete_registration(&self, client_id: &str) -> Result<()> {
                sqlx::query(&$conv(
                    "DELETE FROM auth.oidc_client_registrations WHERE client_id = ?",
                ))
                .bind(client_id)
                .execute(&self.pool)
                .await
                .context("auth.oidc_client_registrations delete")?;
                Ok(())
            }

            async fn expired_registrations(
                &self,
                now: f64,
                cimd_idle_before: f64,
                limit: i64,
            ) -> Result<Vec<String>> {
                use sqlx::Row;
                let rows = sqlx::query(&$conv(
                    "SELECT client_id FROM auth.oidc_client_registrations
                     WHERE (kind = 'dcr' AND expires_at <= ?)
                        OR (kind = 'cimd' AND last_used_at = created_at
                            AND (expires_at <= ? OR created_at <= ?))
                        OR (kind = 'cimd' AND last_used_at <= ?)
                     ORDER BY expires_at LIMIT ?",
                ))
                .bind(now)
                .bind(now - 3600.0)
                .bind(now - NEVER_USED_MAX_AGE_SECS)
                .bind(cimd_idle_before)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
                .context("auth.oidc_client_registrations expired")?;
                Ok(rows.iter().map(|r| r.get("client_id")).collect())
            }

            async fn count_dcr_registrations(&self) -> Result<i64> {
                use sqlx::Row;
                let row = sqlx::query(
                    "SELECT COUNT(*) AS n FROM auth.oidc_client_registrations WHERE kind = 'dcr'",
                )
                .fetch_one(&self.pool)
                .await
                .context("auth.oidc_client_registrations count")?;
                Ok(row.get::<i64, _>("n"))
            }

            async fn mark_registration_used(
                &self,
                client_id: &str,
                now: f64,
                dcr_expires_at: f64,
            ) -> Result<()> {
                sqlx::query(&$conv(
                    "UPDATE auth.oidc_client_registrations
                     SET last_used_at = ?,
                         expires_at = CASE WHEN kind = 'dcr' THEN ? ELSE expires_at END
                     WHERE client_id = ?
                       AND (last_used_at = created_at OR last_used_at <= ?)",
                ))
                .bind(now)
                .bind(dcr_expires_at)
                .bind(client_id)
                .bind(now - 3600.0)
                .execute(&self.pool)
                .await
                .context("auth.oidc_client_registrations mark used")?;
                Ok(())
            }

            async fn oldest_unused_dcr(&self) -> Result<Option<String>> {
                use sqlx::Row;
                let row = sqlx::query(
                    "SELECT client_id FROM auth.oidc_client_registrations
                     WHERE kind = 'dcr' AND last_used_at = created_at
                     ORDER BY created_at LIMIT 1",
                )
                .fetch_optional(&self.pool)
                .await
                .context("auth.oidc_client_registrations oldest unused")?;
                Ok(row.map(|r| r.get("client_id")))
            }

            async fn create_device(&self, g: &DeviceGrant) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.oidc_device_codes
                         (device_code_hash, user_code, client_id, scopes, status, subject,
                          interval_secs, last_poll_at, created_at, expires_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                ))
                .bind(&g.device_code_hash)
                .bind(&g.user_code)
                .bind(&g.client_id)
                .bind(encode_scopes(&g.scopes))
                .bind(&g.status)
                .bind(&g.subject)
                .bind(g.interval_secs)
                .bind(g.last_poll_at)
                .bind(g.created_at)
                .bind(g.expires_at)
                .execute(&self.pool)
                .await
                .context("auth.oidc_device_codes insert")?;
                Ok(())
            }

            async fn get_device(&self, hash: &str) -> Result<Option<DeviceGrant>> {
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.oidc_device_codes WHERE device_code_hash = ?",
                ))
                .bind(hash)
                .fetch_optional(&self.pool)
                .await
                .context("auth.oidc_device_codes get")?;
                Ok(row.as_ref().map(map_device))
            }

            async fn get_device_by_user_code(
                &self,
                user_code: &str,
            ) -> Result<Option<DeviceGrant>> {
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.oidc_device_codes WHERE user_code = ?",
                ))
                .bind(user_code)
                .fetch_optional(&self.pool)
                .await
                .context("auth.oidc_device_codes get by user code")?;
                Ok(row.as_ref().map(map_device))
            }

            async fn decide_device(
                &self,
                user_code: &str,
                status: &str,
                subject: Option<&str>,
                now: f64,
            ) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.oidc_device_codes SET status = ?, subject = ?
                     WHERE user_code = ? AND status = 'pending' AND expires_at > ?",
                ))
                .bind(status)
                .bind(subject)
                .bind(user_code)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("auth.oidc_device_codes decide")?;
                Ok(res.rows_affected() == 1)
            }

            async fn record_poll(&self, hash: &str, now: f64, interval_secs: i64) -> Result<()> {
                sqlx::query(&$conv(
                    "UPDATE auth.oidc_device_codes SET last_poll_at = ?, interval_secs = ?
                     WHERE device_code_hash = ?",
                ))
                .bind(now)
                .bind(interval_secs)
                .bind(hash)
                .execute(&self.pool)
                .await
                .context("auth.oidc_device_codes poll")?;
                Ok(())
            }

            async fn consume_device(&self, hash: &str) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.oidc_device_codes SET status = 'consumed'
                     WHERE device_code_hash = ? AND status = 'approved'",
                ))
                .bind(hash)
                .execute(&self.pool)
                .await
                .context("auth.oidc_device_codes consume")?;
                Ok(res.rows_affected() == 1)
            }

            async fn delete_expired_devices(&self, now: f64) -> Result<u64> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.oidc_device_codes WHERE expires_at <= ?",
                ))
                .bind(now)
                .execute(&self.pool)
                .await
                .context("auth.oidc_device_codes sweep")?;
                Ok(res.rows_affected())
            }
        }
    };
}

#[cfg(feature = "backend-postgres")]
mod pg {
    use super::*;

    /// Rewrite `?` placeholders to Postgres `$n`.
    pub(super) fn numbered(sql: &str) -> String {
        let mut out = String::with_capacity(sql.len() + 8);
        let mut n = 0;
        for ch in sql.chars() {
            if ch == '?' {
                n += 1;
                out.push('$');
                out.push_str(&n.to_string());
            } else {
                out.push(ch);
            }
        }
        out
    }

    mcp_store_impl!(
        PostgresMcpStore,
        sqlx::PgPool,
        sqlx::postgres::PgRow,
        numbered
    );
}

#[cfg(feature = "backend-sqlite")]
mod sqlite {
    use super::*;

    pub(super) fn verbatim(sql: &str) -> String {
        sql.to_string()
    }

    mcp_store_impl!(
        SqliteMcpStore,
        sqlx::SqlitePool,
        sqlx::sqlite::SqliteRow,
        verbatim
    );
}

#[cfg(feature = "backend-postgres")]
pub use pg::PostgresMcpStore;
#[cfg(feature = "backend-sqlite")]
pub use sqlite::SqliteMcpStore;

#[cfg(all(test, feature = "backend-postgres"))]
mod tests {
    #[test]
    fn placeholders_are_numbered_for_postgres() {
        assert_eq!(
            super::pg::numbered("a = ? AND b = ? OR c = ?"),
            "a = $1 AND b = $2 OR c = $3"
        );
    }
}
