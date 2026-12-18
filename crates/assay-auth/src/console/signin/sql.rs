//! [`SignInStore`] over the Postgres and SQLite console stores.

use anyhow::{Context, Result};
use async_trait::async_trait;

use super::{SignInStore, UpstreamLink};

const WAYS_IN: &str = "SELECT (SELECT COUNT(*) FROM auth.passkeys WHERE user_id = ?)
     + (SELECT COUNT(*) FROM auth.user_upstream WHERE user_id = ?)
     + (SELECT COUNT(*) FROM auth.users WHERE id = ? AND password_hash IS NOT NULL)";

macro_rules! sign_in_store_impl {
    ($name:path, $conv:path, $db:ty) => {
        /// A no-op write takes the account row's lock on Postgres and the
        /// database write lock on SQLite, before anything is counted.
        async fn lock_account<'a>(
            pool: &sqlx::Pool<$db>,
            user_id: &str,
        ) -> Result<sqlx::Transaction<'a, $db>> {
            let mut tx = pool.begin().await.context("sign-in methods: begin")?;
            sqlx::query(&$conv(
                "UPDATE auth.users SET auth_epoch = auth_epoch WHERE id = ?",
            ))
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .context("sign-in methods: lock account")?;
            Ok(tx)
        }

        async fn keep_a_way_in(
            mut tx: sqlx::Transaction<'_, $db>,
            user_id: &str,
            removed: u64,
        ) -> Result<Option<u64>> {
            let left: i64 = sqlx::query_scalar(&$conv(WAYS_IN))
                .bind(user_id)
                .bind(user_id)
                .bind(user_id)
                .fetch_one(&mut *tx)
                .await
                .context("sign-in methods: count")?;
            if removed > 0 && left == 0 {
                tx.rollback().await.context("sign-in methods: rollback")?;
                return Ok(None);
            }
            tx.commit().await.context("sign-in methods: commit")?;
            Ok(Some(removed))
        }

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

            async fn unlink_upstream_keeping_a_way_in(
                &self,
                user_id: &str,
                provider: &str,
            ) -> Result<Option<u64>> {
                let mut tx = lock_account(&self.pool, user_id).await?;
                let removed = sqlx::query(&$conv(
                    "DELETE FROM auth.user_upstream WHERE user_id = ? AND provider = ?",
                ))
                .bind(user_id)
                .bind(provider)
                .execute(&mut *tx)
                .await
                .context("auth.user_upstream unlink")?
                .rows_affected();
                keep_a_way_in(tx, user_id, removed).await
            }

            async fn delete_passkey_keeping_a_way_in(
                &self,
                user_id: &str,
                credential_id: &[u8],
            ) -> Result<Option<u64>> {
                let mut tx = lock_account(&self.pool, user_id).await?;
                let removed = sqlx::query(&$conv(
                    "DELETE FROM auth.passkeys WHERE user_id = ? AND credential_id = ?",
                ))
                .bind(user_id)
                .bind(credential_id)
                .execute(&mut *tx)
                .await
                .context("auth.passkeys delete")?
                .rows_affected();
                keep_a_way_in(tx, user_id, removed).await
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
        crate::console::sql::pg::numbered,
        sqlx::Postgres
    );
}

#[cfg(feature = "backend-sqlite")]
mod sqlite {
    use super::*;

    sign_in_store_impl!(
        crate::console::SqliteConsoleStore,
        crate::console::sql::sqlite::verbatim,
        sqlx::Sqlite
    );
}
