//! Writes that open a way into an account, made only while its `auth_epoch`
//! is still the one read when the caller was authenticated. A takeover
//! bumps the epoch first, so a write racing it either lands before the
//! takeover's revokes or finds the epoch moved and does nothing.

use super::types::{PasskeyCred, Session};

/// `?N` placeholders; Postgres swaps them for `$N` and locks the account
/// row with `FOR SHARE`, so a write waits on an open takeover.
const EPOCH: &str = "SELECT auth_epoch FROM auth.users WHERE id = ?1";
const SESSION: &str = "INSERT INTO auth.sessions
         (id, user_id, csrf_token, created_at, expires_at, ip_hash, user_agent_hash)
     SELECT ?3, ?1, ?4, ?5, ?6, ?7, ?8
     WHERE (SELECT auth_epoch FROM auth.users WHERE id = ?1 :lock) = ?2";
const PASSWORD: &str = "UPDATE auth.users SET password_hash = ?3 WHERE id = ?1 AND auth_epoch = ?2";
const PASSKEY: &str = "INSERT INTO auth.passkeys
         (credential_id, user_id, public_key, sign_count, transports, created_at, passkey_json)
     SELECT ?3, ?1, ?4, ?5, ?6, ?7, ?8
     WHERE (SELECT auth_epoch FROM auth.users WHERE id = ?1 :lock) = ?2";

/// `insert_select` with a condition appended that holds only while the
/// account bound last-but-one still has the epoch bound last. `conv` is a
/// store's placeholder style; it numbers `?` on Postgres.
pub(crate) fn guarded(insert_select: &str, conv: fn(&str) -> String) -> String {
    let postgres = conv("?") != "?";
    let sql =
        format!("{insert_select} WHERE (SELECT auth_epoch FROM auth.users WHERE id = ? :lock) = ?");
    conv(&sql.replace(":lock", if postgres { "FOR SHARE" } else { "" }))
}

fn dialect(sql: &str, postgres: bool) -> String {
    if postgres {
        sql.replace(":lock", "FOR SHARE").replace('?', "$")
    } else {
        sql.replace(":lock", "")
    }
}

macro_rules! epoch_writes {
    ($name:ident, $pool:ty, $postgres:expr, $count:ty) => {
        pub(crate) mod $name {
            use anyhow::{Context, Result};

            use super::{EPOCH, PASSKEY, PASSWORD, PasskeyCred, SESSION, Session, dialect};

            pub(crate) async fn auth_epoch(pool: &$pool, user_id: &str) -> Result<Option<i64>> {
                sqlx::query_scalar(&dialect(EPOCH, $postgres))
                    .bind(user_id)
                    .fetch_optional(pool)
                    .await
                    .context("auth.users auth_epoch")
            }

            pub(crate) async fn session(pool: &$pool, s: &Session, epoch: i64) -> Result<bool> {
                let done = sqlx::query(&dialect(SESSION, $postgres))
                    .bind(&s.user_id)
                    .bind(epoch)
                    .bind(&s.id)
                    .bind(&s.csrf_token)
                    .bind(s.created_at)
                    .bind(s.expires_at)
                    .bind(&s.ip_hash)
                    .bind(&s.user_agent_hash)
                    .execute(pool)
                    .await
                    .context("auth.sessions insert at epoch")?;
                Ok(done.rows_affected() == 1)
            }

            pub(crate) async fn password(
                pool: &$pool,
                user_id: &str,
                hash: &str,
                epoch: i64,
            ) -> Result<bool> {
                let done = sqlx::query(&dialect(PASSWORD, $postgres))
                    .bind(user_id)
                    .bind(epoch)
                    .bind(hash)
                    .execute(pool)
                    .await
                    .context("auth.users set password_hash at epoch")?;
                Ok(done.rows_affected() == 1)
            }

            pub(crate) async fn passkey(
                pool: &$pool,
                user_id: &str,
                cred: &PasskeyCred,
                epoch: i64,
            ) -> Result<bool> {
                let done = sqlx::query(&dialect(PASSKEY, $postgres))
                    .bind(user_id)
                    .bind(epoch)
                    .bind(&cred.credential_id)
                    .bind(&cred.public_key)
                    .bind(cred.sign_count as $count)
                    .bind(cred.transports.join(","))
                    .bind(cred.created_at)
                    .bind(cred.passkey_json.as_deref())
                    .execute(pool)
                    .await
                    .context("auth.passkeys insert at epoch")?;
                Ok(done.rows_affected() == 1)
            }
        }
    };
}

#[cfg(feature = "backend-postgres")]
epoch_writes!(pg, sqlx::PgPool, true, i32);
#[cfg(feature = "backend-sqlite")]
epoch_writes!(sqlite, sqlx::SqlitePool, false, i64);
