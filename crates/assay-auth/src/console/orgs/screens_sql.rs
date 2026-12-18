//! [`OrgScreensStore`] over the Postgres and SQLite console stores.

use anyhow::{Context, Result};
use async_trait::async_trait;

use super::screens::{
    AgentJoin, JOIN_APPROVED, JOIN_PENDING, JOIN_REJECTED, JoinCode, OrgLink, OrgScreensStore,
    PENDING_JOIN_TTL_SECS, Redeemed, ServiceListing,
};
use crate::console::tenancy_store::Invite;

const JOIN_COLUMNS: &str = "id, tenant_id, code_id, display_name, public_key, runtime, asked_from, \
     status, instance_id, did, decided_by, decided_at, created_at";

macro_rules! org_screens_impl {
    ($name:path, $row:ty, $conv:path) => {
        fn map_link(row: &$row) -> OrgLink {
            use sqlx::Row;
            let reachable: String = row.get("reachable");
            OrgLink {
                tenant_id: row.get("tenant_id"),
                peer_id: row.get("peer_id"),
                who: row.get("who"),
                reachable: serde_json::from_str(&reachable).unwrap_or_default(),
                ask: row.get("ask"),
                created_by: row.get("created_by"),
                created_at: row.get("created_at"),
                updated_at: row.get("updated_at"),
            }
        }

        fn map_code(row: &$row) -> JoinCode {
            use sqlx::Row;
            JoinCode {
                id: row.get("id"),
                tenant_id: row.get("tenant_id"),
                code_hash: row.get("code_hash"),
                created_by: row.get("created_by"),
                created_at: row.get("created_at"),
                expires_at: row.get("expires_at"),
                max_uses: row.get("max_uses"),
                uses: row.get("uses"),
                revoked_at: row.get("revoked_at"),
            }
        }

        fn map_join(row: &$row) -> AgentJoin {
            use sqlx::Row;
            AgentJoin {
                id: row.get("id"),
                tenant_id: row.get("tenant_id"),
                code_id: row.get("code_id"),
                display_name: row.get("display_name"),
                public_key: row.get("public_key"),
                runtime: row.get("runtime"),
                asked_from: row.get("asked_from"),
                status: row.get("status"),
                instance_id: row.get("instance_id"),
                did: row.get("did"),
                decided_by: row.get("decided_by"),
                decided_at: row.get("decided_at"),
                created_at: row.get("created_at"),
            }
        }

        #[async_trait]
        impl OrgScreensStore for $name {
            async fn inbound_policy(&self, tenant_id: &str) -> Result<Option<String>> {
                let policy: Option<Option<String>> = sqlx::query_scalar(&$conv(
                    "SELECT inbound_policy FROM auth.tenants WHERE tenant_id = ?",
                ))
                .bind(tenant_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.tenants inbound policy")?;
                Ok(policy.flatten())
            }

            async fn set_inbound_policy(&self, tenant_id: &str, policy: &str) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.tenants SET inbound_policy = ? WHERE tenant_id = ?",
                ))
                .bind(policy)
                .bind(tenant_id)
                .execute(&self.pool)
                .await
                .context("auth.tenants set inbound policy")?;
                Ok(res.rows_affected() == 1)
            }

            async fn links_touching(&self, tenant_id: &str) -> Result<Vec<OrgLink>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.org_links WHERE tenant_id = ? OR peer_id = ?
                     ORDER BY created_at",
                ))
                .bind(tenant_id)
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.org_links list")?;
                Ok(rows.iter().map(map_link).collect())
            }

            async fn put_link(&self, link: &OrgLink) -> Result<()> {
                let reachable = serde_json::to_string(&link.reachable)?;
                sqlx::query(&$conv(
                    "INSERT INTO auth.org_links
                         (tenant_id, peer_id, who, reachable, ask, created_by, created_at, updated_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT (tenant_id, peer_id) DO UPDATE SET
                         who = excluded.who, reachable = excluded.reachable,
                         ask = excluded.ask, updated_at = excluded.updated_at",
                ))
                .bind(&link.tenant_id)
                .bind(&link.peer_id)
                .bind(&link.who)
                .bind(reachable)
                .bind(&link.ask)
                .bind(&link.created_by)
                .bind(link.created_at)
                .bind(link.updated_at)
                .execute(&self.pool)
                .await
                .context("auth.org_links put")?;
                Ok(())
            }

            async fn delete_link(&self, tenant_id: &str, peer_id: &str) -> Result<u64> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.org_links
                     WHERE (tenant_id = ? AND peer_id = ?) OR (tenant_id = ? AND peer_id = ?)",
                ))
                .bind(tenant_id)
                .bind(peer_id)
                .bind(peer_id)
                .bind(tenant_id)
                .execute(&self.pool)
                .await
                .context("auth.org_links delete")?;
                Ok(res.rows_affected())
            }

            async fn purge_org(&self, tenant_id: &str, now: f64) -> Result<()> {
                let mut tx = self.pool.begin().await.context("begin purge org")?;
                sqlx::query(&$conv(
                    "DELETE FROM auth.org_links WHERE tenant_id = ? OR peer_id = ?",
                ))
                .bind(tenant_id)
                .bind(tenant_id)
                .execute(&mut *tx)
                .await
                .context("auth.org_links purge")?;
                sqlx::query(&$conv(
                    "UPDATE auth.agent_join_codes SET revoked_at = ?
                     WHERE tenant_id = ? AND revoked_at IS NULL",
                ))
                .bind(now)
                .bind(tenant_id)
                .execute(&mut *tx)
                .await
                .context("auth.agent_join_codes purge")?;
                sqlx::query(&$conv(
                    "UPDATE auth.agent_joins SET status = ?, decided_by = 'engine', decided_at = ?
                     WHERE tenant_id = ? AND status = ?",
                ))
                .bind(JOIN_REJECTED)
                .bind(now)
                .bind(tenant_id)
                .bind(JOIN_PENDING)
                .execute(&mut *tx)
                .await
                .context("auth.agent_joins purge")?;
                sqlx::query(&$conv("DELETE FROM auth.tenants WHERE tenant_id = ?"))
                    .bind(tenant_id)
                    .execute(&mut *tx)
                    .await
                    .context("auth.tenants purge")?;
                tx.commit().await.context("commit purge org")
            }

            async fn list_blocks(&self, tenant_id: &str) -> Result<Vec<(String, f64)>> {
                let rows: Vec<(String, f64)> = sqlx::query_as(&$conv(
                    "SELECT blocked_tenant, created_at FROM auth.grant_request_blocks
                     WHERE tenant_id = ? ORDER BY created_at",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.grant_request_blocks list")?;
                Ok(rows)
            }

            async fn invite_by_hash(&self, code_hash: &str) -> Result<Option<Invite>> {
                use sqlx::Row;
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.tenant_invites WHERE code_hash = ?",
                ))
                .bind(code_hash)
                .fetch_optional(&self.pool)
                .await
                .context("auth.tenant_invites by hash")?;
                Ok(row.map(|row| Invite {
                    id: row.get("id"),
                    tenant_id: row.get("tenant_id"),
                    code_hash: row.get("code_hash"),
                    role: row.get("role"),
                    created_by: row.get("created_by"),
                    created_at: row.get("created_at"),
                    expires_at: row.get("expires_at"),
                    used_by: row.get("used_by"),
                    used_at: row.get("used_at"),
                    revoked_at: row.get("revoked_at"),
                    email: row.get("email"),
                }))
            }

            async fn create_join_code(&self, code: &JoinCode) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.agent_join_codes
                         (id, tenant_id, code_hash, created_by, created_at, expires_at, max_uses, uses)
                     VALUES (?, ?, ?, ?, ?, ?, ?, 0)",
                ))
                .bind(&code.id)
                .bind(&code.tenant_id)
                .bind(&code.code_hash)
                .bind(&code.created_by)
                .bind(code.created_at)
                .bind(code.expires_at)
                .bind(code.max_uses)
                .execute(&self.pool)
                .await
                .context("auth.agent_join_codes insert")?;
                Ok(())
            }

            async fn list_join_codes(&self, tenant_id: &str) -> Result<Vec<JoinCode>> {
                let rows = sqlx::query(&$conv(
                    "SELECT * FROM auth.agent_join_codes WHERE tenant_id = ? ORDER BY created_at DESC",
                ))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.agent_join_codes list")?;
                Ok(rows.iter().map(map_code).collect())
            }

            async fn revoke_join_code(&self, tenant_id: &str, id: &str, now: f64) -> Result<bool> {
                let mut tx = self.pool.begin().await.context("begin revoke join code")?;
                let res = sqlx::query(&$conv(
                    "UPDATE auth.agent_join_codes SET revoked_at = ?
                     WHERE tenant_id = ? AND id = ? AND revoked_at IS NULL",
                ))
                .bind(now)
                .bind(tenant_id)
                .bind(id)
                .execute(&mut *tx)
                .await
                .context("auth.agent_join_codes revoke")?;
                sqlx::query(&$conv(
                    "UPDATE auth.agent_joins SET status = ?, decided_by = 'engine', decided_at = ?
                     WHERE tenant_id = ? AND code_id = ? AND status = ?",
                ))
                .bind(JOIN_REJECTED)
                .bind(now)
                .bind(tenant_id)
                .bind(id)
                .bind(JOIN_PENDING)
                .execute(&mut *tx)
                .await
                .context("auth.agent_joins reject on revoke")?;
                tx.commit().await.context("commit revoke join code")?;
                Ok(res.rows_affected() == 1)
            }

            async fn join_code_by_hash(&self, code_hash: &str) -> Result<Option<JoinCode>> {
                let row = sqlx::query(&$conv(
                    "SELECT * FROM auth.agent_join_codes WHERE code_hash = ?",
                ))
                .bind(code_hash)
                .fetch_optional(&self.pool)
                .await
                .context("auth.agent_join_codes by hash")?;
                Ok(row.as_ref().map(map_code))
            }

            async fn redeem_join_code(
                &self,
                code_hash: &str,
                mut join: AgentJoin,
                max_pending: i64,
                now: f64,
            ) -> Result<Redeemed> {
                let mut tx = self.pool.begin().await.context("begin redeem join code")?;
                let spent = sqlx::query(&$conv(
                    "UPDATE auth.agent_join_codes SET uses = uses + 1
                     WHERE code_hash = ? AND revoked_at IS NULL AND expires_at > ?
                       AND uses < max_uses",
                ))
                .bind(code_hash)
                .bind(now)
                .execute(&mut *tx)
                .await
                .context("auth.agent_join_codes spend")?;
                if spent.rows_affected() != 1 {
                    return Ok(Redeemed::Invalid);
                }
                let (code_id, tenant_id): (String, String) = sqlx::query_as(&$conv(
                    "SELECT id, tenant_id FROM auth.agent_join_codes WHERE code_hash = ?",
                ))
                .bind(code_hash)
                .fetch_one(&mut *tx)
                .await
                .context("auth.agent_join_codes read")?;
                let pending: i64 = sqlx::query_scalar(&$conv(
                    "SELECT COUNT(*) FROM auth.agent_joins
                     WHERE tenant_id = ? AND status = ? AND created_at > ?",
                ))
                .bind(&tenant_id)
                .bind(JOIN_PENDING)
                .bind(now - PENDING_JOIN_TTL_SECS)
                .fetch_one(&mut *tx)
                .await
                .context("auth.agent_joins count")?;
                if pending >= max_pending {
                    return Ok(Redeemed::Full);
                }
                join.code_id = code_id;
                join.tenant_id = tenant_id;
                join.status = JOIN_PENDING.to_string();
                sqlx::query(&$conv(
                    "INSERT INTO auth.agent_joins
                         (id, tenant_id, code_id, display_name, public_key, runtime, asked_from,
                          status, created_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                ))
                .bind(&join.id)
                .bind(&join.tenant_id)
                .bind(&join.code_id)
                .bind(&join.display_name)
                .bind(&join.public_key)
                .bind(&join.runtime)
                .bind(&join.asked_from)
                .bind(&join.status)
                .bind(join.created_at)
                .execute(&mut *tx)
                .await
                .context("auth.agent_joins insert")?;
                tx.commit().await.context("commit redeem join code")?;
                Ok(Redeemed::Pending(Box::new(join)))
            }

            async fn list_joins(&self, tenant_id: &str) -> Result<Vec<AgentJoin>> {
                let rows = sqlx::query(&$conv(&format!(
                    "SELECT {JOIN_COLUMNS} FROM auth.agent_joins WHERE tenant_id = ?
                     ORDER BY created_at DESC LIMIT 100"
                )))
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.agent_joins list")?;
                Ok(rows.iter().map(map_join).collect())
            }

            async fn get_join(&self, id: &str) -> Result<Option<AgentJoin>> {
                let row = sqlx::query(&$conv(&format!(
                    "SELECT {JOIN_COLUMNS} FROM auth.agent_joins WHERE id = ?"
                )))
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.agent_joins get")?;
                Ok(row.as_ref().map(map_join))
            }

            async fn decide_join(
                &self,
                tenant_id: &str,
                id: &str,
                status: &str,
                decided_by: &str,
                now: f64,
            ) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.agent_joins SET status = ?, decided_by = ?, decided_at = ?
                     WHERE tenant_id = ? AND id = ? AND status = ? AND created_at > ?",
                ))
                .bind(status)
                .bind(decided_by)
                .bind(now)
                .bind(tenant_id)
                .bind(id)
                .bind(JOIN_PENDING)
                .bind(if status == JOIN_APPROVED {
                    now - PENDING_JOIN_TTL_SECS
                } else {
                    f64::MIN
                })
                .execute(&self.pool)
                .await
                .context("auth.agent_joins decide")?;
                Ok(res.rows_affected() == 1)
            }

            async fn settle_join(&self, id: &str, agent: Option<(&str, &str)>) -> Result<()> {
                match agent {
                    Some((instance_id, did)) => sqlx::query(&$conv(
                        "UPDATE auth.agent_joins SET instance_id = ?, did = ? WHERE id = ?",
                    ))
                    .bind(instance_id)
                    .bind(did)
                    .bind(id)
                    .execute(&self.pool)
                    .await,
                    None => sqlx::query(&$conv(
                        "UPDATE auth.agent_joins
                         SET status = ?, decided_by = NULL, decided_at = NULL WHERE id = ?",
                    ))
                    .bind(JOIN_PENDING)
                    .bind(id)
                    .execute(&self.pool)
                    .await,
                }
                .context("auth.agent_joins settle")?;
                Ok(())
            }

            async fn service_directory(&self) -> Result<Vec<ServiceListing>> {
                let rows: Vec<(String, String, String, String, String)> =
                    sqlx::query_as(&$conv(
                        "SELECT i.tenant_id, i.id, i.slug, i.did, i.display_name
                         FROM auth.agent_instances i
                         JOIN auth.agent_profiles p ON p.instance_id = i.id
                         WHERE p.kind = 'service' AND i.status = 'active'
                           AND i.removed_at IS NULL
                         ORDER BY i.display_name LIMIT 500",
                    ))
                    .fetch_all(&self.pool)
                    .await
                    .context("auth.agent_instances services")?;
                Ok(rows
                    .into_iter()
                    .map(|(tenant_id, instance_id, slug, did, display_name)| ServiceListing {
                        tenant_id,
                        instance_id,
                        slug,
                        did,
                        display_name,
                    })
                    .collect())
            }

            async fn member_of_published(&self, user_id: &str) -> Result<bool> {
                let row: Option<String> = sqlx::query_scalar(&$conv(
                    "SELECT user_id FROM auth.member_of_published WHERE user_id = ?",
                ))
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.member_of_published get")?;
                Ok(row.is_some())
            }

            async fn set_member_of_published(&self, user_id: &str, on: bool, now: f64) -> Result<()> {
                if on {
                    sqlx::query(&$conv(
                        "INSERT INTO auth.member_of_published (user_id, created_at) VALUES (?, ?)
                         ON CONFLICT (user_id) DO NOTHING",
                    ))
                    .bind(user_id)
                    .bind(now)
                    .execute(&self.pool)
                    .await
                } else {
                    sqlx::query(&$conv("DELETE FROM auth.member_of_published WHERE user_id = ?"))
                        .bind(user_id)
                        .execute(&self.pool)
                        .await
                }
                .context("auth.member_of_published set")?;
                Ok(())
            }
        }
    };
}

#[cfg(feature = "backend-postgres")]
mod pg {
    use super::*;

    org_screens_impl!(
        crate::console::PostgresConsoleStore,
        sqlx::postgres::PgRow,
        crate::store::numbered
    );
}

#[cfg(feature = "backend-sqlite")]
mod sqlite {
    use super::*;

    org_screens_impl!(
        crate::console::SqliteConsoleStore,
        sqlx::sqlite::SqliteRow,
        str::to_string
    );
}
