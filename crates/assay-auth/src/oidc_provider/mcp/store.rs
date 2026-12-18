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

/// One owner's connection to an OAuth client: the agent it is bound to and
/// whether anything live still backs it.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Connection {
    pub tenant_id: String,
    pub client_id: String,
    pub kind: String,
    pub instance_id: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
    /// An active bound agent, an unexpired refresh token, or an approval
    /// still in flight.
    pub live: bool,
}

/// An approval reserved its row this long ago and has not bound an agent
/// yet: it still holds its slot under the per-owner cap.
pub const RESERVATION_SECS: f64 = 600.0;

fn unsupported<T>() -> Result<T> {
    Err(anyhow::anyhow!("this McpStore does not track connections"))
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
    /// Record that `user_id` opened this pending code. False when the code is
    /// not pending, has expired, or another owner already claimed it.
    async fn claim_device(&self, _user_code: &str, _user_id: &str, _now: f64) -> Result<bool> {
        unsupported()
    }
    /// Pending, unexpired codes `user_id` opened and has not decided, with
    /// the time they were opened.
    async fn claimed_devices(&self, _user_id: &str, _now: f64) -> Result<Vec<(DeviceGrant, f64)>> {
        unsupported()
    }

    /// Upsert the `(tenant, client)` row and mark it reserved, so it counts
    /// as an approval in flight; its bound agent stays. `true` when new.
    async fn reserve_connection(
        &self,
        _tenant_id: &str,
        _client_id: &str,
        _kind: &str,
        _now: f64,
    ) -> Result<bool> {
        unsupported()
    }
    async fn bind_connection(
        &self,
        _tenant_id: &str,
        _client_id: &str,
        _instance_id: &str,
        _now: f64,
    ) -> Result<()> {
        unsupported()
    }
    /// End a reservation: a row that never bound an agent is deleted, a
    /// bound one keeps its agent.
    async fn release_connection(&self, _tenant_id: &str, _client_id: &str) -> Result<()> {
        unsupported()
    }
    /// The owner's live connections of `kind`, counted from the owner's own
    /// rows only.
    async fn count_live_connections(
        &self,
        _tenant_id: &str,
        _kind: &str,
        _now: f64,
    ) -> Result<i64> {
        unsupported()
    }
    async fn list_connections(&self, _tenant_id: &str, _now: f64) -> Result<Vec<Connection>> {
        unsupported()
    }
    /// When the owner's connection to the client was made, or `None` once it
    /// is disconnected. Access tokens issued before it are dead.
    async fn connection_since(&self, _tenant_id: &str, _client_id: &str) -> Result<Option<f64>> {
        unsupported()
    }
    /// Revoke the refresh tokens the client holds for any of the owner's
    /// agents and drop the connection. `false` when nothing matched.
    async fn disconnect(&self, _tenant_id: &str, _client_id: &str) -> Result<bool> {
        unsupported()
    }
}

const LIVE_CONNECTION: &str = "((c.reserved_at IS NOT NULL AND c.reserved_at > ?)
    OR EXISTS (SELECT 1 FROM auth.agent_instances i
               WHERE i.id = c.instance_id AND i.tenant_id = c.tenant_id AND i.status = 'active')
    OR EXISTS (SELECT 1 FROM auth.oidc_refresh_tokens r
               JOIN auth.agent_instances i2 ON i2.did = r.user_id
               WHERE r.client_id = c.client_id AND i2.tenant_id = c.tenant_id
                 AND NOT r.revoked AND r.expires_at > ?))";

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

            async fn reserve_connection(
                &self,
                tenant_id: &str,
                client_id: &str,
                kind: &str,
                now: f64,
            ) -> Result<bool> {
                let inserted = sqlx::query(&$conv(
                    "INSERT INTO auth.mcp_connections
                         (tenant_id, client_id, kind, instance_id, reserved_at, created_at, updated_at)
                     VALUES (?, ?, ?, NULL, ?, ?, ?)
                     ON CONFLICT (tenant_id, client_id) DO NOTHING",
                ))
                .bind(tenant_id)
                .bind(client_id)
                .bind(kind)
                .bind(now)
                .bind(now)
                .bind(now)
                .execute(&self.pool)
                .await
                .context("auth.mcp_connections reserve")?
                .rows_affected()
                    == 1;
                if !inserted {
                    sqlx::query(&$conv(
                        "UPDATE auth.mcp_connections SET reserved_at = ?, updated_at = ?, kind = ?
                         WHERE tenant_id = ? AND client_id = ?",
                    ))
                    .bind(now)
                    .bind(now)
                    .bind(kind)
                    .bind(tenant_id)
                    .bind(client_id)
                    .execute(&self.pool)
                    .await
                    .context("auth.mcp_connections touch")?;
                }
                Ok(inserted)
            }

            async fn bind_connection(
                &self,
                tenant_id: &str,
                client_id: &str,
                instance_id: &str,
                now: f64,
            ) -> Result<()> {
                sqlx::query(&$conv(
                    "UPDATE auth.mcp_connections SET instance_id = ?, reserved_at = NULL, updated_at = ?
                     WHERE tenant_id = ? AND client_id = ?",
                ))
                .bind(instance_id)
                .bind(now)
                .bind(tenant_id)
                .bind(client_id)
                .execute(&self.pool)
                .await
                .context("auth.mcp_connections bind")?;
                Ok(())
            }

            async fn release_connection(&self, tenant_id: &str, client_id: &str) -> Result<()> {
                sqlx::query(&$conv(
                    "DELETE FROM auth.mcp_connections
                     WHERE tenant_id = ? AND client_id = ? AND instance_id IS NULL",
                ))
                .bind(tenant_id)
                .bind(client_id)
                .execute(&self.pool)
                .await
                .context("auth.mcp_connections release")?;
                sqlx::query(&$conv(
                    "UPDATE auth.mcp_connections SET reserved_at = NULL
                     WHERE tenant_id = ? AND client_id = ?",
                ))
                .bind(tenant_id)
                .bind(client_id)
                .execute(&self.pool)
                .await
                .context("auth.mcp_connections unreserve")?;
                Ok(())
            }

            async fn count_live_connections(
                &self,
                tenant_id: &str,
                kind: &str,
                now: f64,
            ) -> Result<i64> {
                use sqlx::Row;
                let sql = format!(
                    "SELECT COUNT(*) AS n FROM auth.mcp_connections c
                     WHERE c.tenant_id = ? AND c.kind = ? AND {LIVE_CONNECTION}"
                );
                let row = sqlx::query(&$conv(&sql))
                    .bind(tenant_id)
                    .bind(kind)
                    .bind(now - RESERVATION_SECS)
                    .bind(now)
                    .fetch_one(&self.pool)
                    .await
                    .context("auth.mcp_connections count")?;
                Ok(row.get::<i64, _>("n"))
            }

            async fn list_connections(&self, tenant_id: &str, now: f64) -> Result<Vec<Connection>> {
                use sqlx::Row;
                let sql = format!(
                    "SELECT c.*, CASE WHEN {LIVE_CONNECTION} THEN 1 ELSE 0 END AS live
                     FROM auth.mcp_connections c
                     WHERE c.tenant_id = ?
                     ORDER BY c.updated_at DESC"
                );
                let rows = sqlx::query(&$conv(&sql))
                    .bind(now - RESERVATION_SECS)
                    .bind(now)
                    .bind(tenant_id)
                    .fetch_all(&self.pool)
                    .await
                    .context("auth.mcp_connections list")?;
                Ok(rows
                    .iter()
                    .map(|r| Connection {
                        tenant_id: r.get("tenant_id"),
                        client_id: r.get("client_id"),
                        kind: r.get("kind"),
                        instance_id: r.get("instance_id"),
                        created_at: r.get("created_at"),
                        updated_at: r.get("updated_at"),
                        live: r.get::<i32, _>("live") == 1,
                    })
                    .collect())
            }

            async fn connection_since(
                &self,
                tenant_id: &str,
                client_id: &str,
            ) -> Result<Option<f64>> {
                use sqlx::Row;
                let row = sqlx::query(&$conv(
                    "SELECT created_at FROM auth.mcp_connections
                     WHERE tenant_id = ? AND client_id = ?",
                ))
                .bind(tenant_id)
                .bind(client_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.mcp_connections since")?;
                Ok(row.map(|r| r.get::<f64, _>("created_at")))
            }

            async fn disconnect(&self, tenant_id: &str, client_id: &str) -> Result<bool> {
                let revoked = sqlx::query(&$conv(
                    "UPDATE auth.oidc_refresh_tokens SET revoked = TRUE
                     WHERE client_id = ? AND NOT revoked
                       AND user_id IN (SELECT did FROM auth.agent_instances WHERE tenant_id = ?)",
                ))
                .bind(client_id)
                .bind(tenant_id)
                .execute(&self.pool)
                .await
                .context("auth.oidc_refresh_tokens disconnect")?
                .rows_affected();
                let dropped = sqlx::query(&$conv(
                    "DELETE FROM auth.mcp_connections WHERE tenant_id = ? AND client_id = ?",
                ))
                .bind(tenant_id)
                .bind(client_id)
                .execute(&self.pool)
                .await
                .context("auth.mcp_connections delete")?
                .rows_affected();
                Ok(revoked > 0 || dropped > 0)
            }

            async fn claim_device(&self, user_code: &str, user_id: &str, now: f64) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.oidc_device_codes SET claimed_by = ?, claimed_at = COALESCE(claimed_at, ?)
                     WHERE user_code = ? AND status = 'pending' AND expires_at > ?
                     AND (claimed_by IS NULL OR claimed_by = ?)",
                ))
                .bind(user_id)
                .bind(now)
                .bind(user_code)
                .bind(now)
                .bind(user_id)
                .execute(&self.pool)
                .await
                .context("auth.oidc_device_codes claim")?;
                Ok(res.rows_affected() == 1)
            }

            async fn claimed_devices(&self, user_id: &str, now: f64) -> Result<Vec<(DeviceGrant, f64)>> {
                use sqlx::Row;
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.oidc_device_codes
                     WHERE claimed_by = ? AND status = 'pending' AND expires_at > ?
                     ORDER BY claimed_at DESC",
                ))
                .bind(user_id)
                .bind(now)
                .fetch_all(&self.pool)
                .await
                .context("auth.oidc_device_codes claimed")?;
                Ok(rows
                    .iter()
                    .map(|r| (map_device(r), r.get::<Option<f64>, _>("claimed_at").unwrap_or(0.0)))
                    .collect())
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

    pub(super) fn numbered(sql: &str) -> String {
        crate::store::numbered(sql)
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
