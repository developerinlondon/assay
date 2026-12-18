//! [`OrgStore`] over the Postgres and SQLite console stores.

use anyhow::{Context, Result};
use async_trait::async_trait;

use super::{Org, OrgStore, org_did};

macro_rules! org_store_impl {
    ($name:path, $row:ty, $conv:path) => {
        fn map_org(row: &$row) -> Org {
            use sqlx::Row;
            let tenant_id: String = row.get("tenant_id");
            let did: Option<String> = row.get("did");
            Org {
                did: did.unwrap_or_else(|| org_did(&tenant_id)),
                name: row.get("name"),
                created_at: row.get("created_at"),
                tenant_id,
            }
        }

        #[async_trait]
        impl OrgStore for $name {
            async fn get_org(&self, tenant_id: &str) -> Result<Option<Org>> {
                let row = sqlx::query(&$conv(
                    "SELECT tenant_id, name, did, created_at FROM auth.tenants WHERE tenant_id = ?",
                ))
                .bind(tenant_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.tenants get")?;
                Ok(row.as_ref().map(map_org))
            }

            async fn create_org(&self, org: &Org, owner: &str) -> Result<()> {
                let mut tx = self.pool.begin().await.context("begin create org")?;
                sqlx::query(&$conv(
                    "INSERT INTO auth.tenants (tenant_id, name, created_at, did) VALUES (?, ?, ?, ?)",
                ))
                .bind(&org.tenant_id)
                .bind(&org.name)
                .bind(org.created_at)
                .bind(&org.did)
                .execute(&mut *tx)
                .await
                .context("auth.tenants insert")?;
                sqlx::query(&$conv(
                    "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
                     VALUES (?, ?, 'owner', ?, ?)",
                ))
                .bind(&org.tenant_id)
                .bind(owner)
                .bind(org.created_at)
                .bind(org.created_at)
                .execute(&mut *tx)
                .await
                .context("auth.tenant_members insert owner")?;
                tx.commit().await.context("commit create org")?;
                Ok(())
            }

            async fn rename_org(&self, tenant_id: &str, name: &str, now: f64) -> Result<()> {
                sqlx::query(&$conv(
                    "INSERT INTO auth.tenants (tenant_id, name, created_at, did) VALUES (?, ?, ?, ?)
                     ON CONFLICT (tenant_id) DO UPDATE SET name = excluded.name",
                ))
                .bind(tenant_id)
                .bind(name)
                .bind(now)
                .bind(org_did(tenant_id))
                .execute(&self.pool)
                .await
                .context("auth.tenants rename")?;
                Ok(())
            }

            async fn member_title(&self, tenant_id: &str, user_id: &str) -> Result<Option<String>> {
                let title: Option<Option<String>> = sqlx::query_scalar(&$conv(
                    "SELECT title FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?",
                ))
                .bind(tenant_id)
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.tenant_members title read")?;
                Ok(title.flatten())
            }

            async fn set_member_title(
                &self,
                tenant_id: &str,
                user_id: &str,
                title: Option<&str>,
                now: f64,
            ) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "UPDATE auth.tenant_members SET title = ?, updated_at = ?
                     WHERE tenant_id = ? AND user_id = ? AND role <> 'none'",
                ))
                .bind(title)
                .bind(now)
                .bind(tenant_id)
                .bind(user_id)
                .execute(&self.pool)
                .await
                .context("auth.tenant_members title")?;
                Ok(res.rows_affected() == 1)
            }
        }
    };
}

#[cfg(feature = "backend-postgres")]
mod pg {
    use super::*;

    fn numbered(sql: &str) -> String {
        crate::store::numbered(sql)
    }

    org_store_impl!(
        crate::console::PostgresConsoleStore,
        sqlx::postgres::PgRow,
        numbered
    );
}

#[cfg(feature = "backend-sqlite")]
mod sqlite {
    use super::*;

    fn verbatim(sql: &str) -> String {
        sql.to_string()
    }

    org_store_impl!(
        crate::console::SqliteConsoleStore,
        sqlx::sqlite::SqliteRow,
        verbatim
    );
}
