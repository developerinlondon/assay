//! [`SignInStore`] over the Postgres and SQLite console stores.

use anyhow::{Context, Result};
use async_trait::async_trait;

use super::{SignInStore, UpstreamLink};

macro_rules! sign_in_store_impl {
    ($name:path, $conv:path) => {
        #[async_trait]
        impl SignInStore for $name {
            async fn upstream_links(&self, user_id: &str) -> Result<Vec<UpstreamLink>> {
                use sqlx::Row;
                let rows = sqlx::query(&$conv(
                    "SELECT provider, subject, email, linked_at FROM auth.user_upstream
                     WHERE user_id = ? ORDER BY provider, subject",
                ))
                .bind(user_id)
                .fetch_all(&self.pool)
                .await
                .context("auth.user_upstream list")?;
                Ok(rows
                    .iter()
                    .map(|r| UpstreamLink {
                        provider: r.get("provider"),
                        subject: r.get("subject"),
                        email: r.get("email"),
                        linked_at: r.get("linked_at"),
                    })
                    .collect())
            }

            async fn link_upstream_once(&self, user_id: &str, link: &UpstreamLink) -> Result<bool> {
                let res = sqlx::query(&$conv(
                    "INSERT INTO auth.user_upstream (provider, subject, user_id, email, linked_at)
                     VALUES (?, ?, ?, ?, ?) ON CONFLICT (provider, subject) DO NOTHING",
                ))
                .bind(&link.provider)
                .bind(&link.subject)
                .bind(user_id)
                .bind(&link.email)
                .bind(link.linked_at)
                .execute(&self.pool)
                .await
                .context("auth.user_upstream link")?;
                Ok(res.rows_affected() > 0)
            }

            async fn note_upstream(&self, link: &UpstreamLink) -> Result<()> {
                sqlx::query(&$conv(
                    "UPDATE auth.user_upstream SET email = ?, linked_at = COALESCE(linked_at, ?)
                     WHERE provider = ? AND subject = ?",
                ))
                .bind(&link.email)
                .bind(link.linked_at)
                .bind(&link.provider)
                .bind(&link.subject)
                .execute(&self.pool)
                .await
                .context("auth.user_upstream note")?;
                Ok(())
            }

            async fn unlink_upstream(&self, user_id: &str, provider: &str) -> Result<u64> {
                let res = sqlx::query(&$conv(
                    "DELETE FROM auth.user_upstream WHERE user_id = ? AND provider = ?",
                ))
                .bind(user_id)
                .bind(provider)
                .execute(&self.pool)
                .await
                .context("auth.user_upstream unlink")?;
                Ok(res.rows_affected())
            }
        }
    };
}

#[cfg(feature = "backend-postgres")]
mod pg {
    use super::*;

    sign_in_store_impl!(
        crate::console::PostgresConsoleStore,
        crate::console::sql::pg::numbered
    );
}

#[cfg(feature = "backend-sqlite")]
mod sqlite {
    use super::*;

    sign_in_store_impl!(
        crate::console::SqliteConsoleStore,
        crate::console::sql::sqlite::verbatim
    );
}
