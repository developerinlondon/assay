//! SQLite implementations of [`UserStore`] and [`SessionStore`].
//!
//! Tables live in the attached `auth` database (engine boot ATTACHes
//! `data/auth.db` AS `auth` before [`crate::schema::migrate_sqlite`]
//! creates them). Queries are schema-qualified (`auth.users`, …) so the
//! syntax matches the PG store exactly — the `auth.` prefix resolves
//! against the ATTACH alias on SQLite and against the schema on PG.

use std::sync::Arc;

use anyhow::{Context, Result};
use sqlx::{Row, SqlitePool};

use super::types::{PasskeyCred, Session, SignupInvite, User};
use super::{SessionStore, UserStore};

/// User store backed by a shared `SqlitePool`. Mirrors
/// [`super::postgres::PostgresUserStore`] in shape so callers swap one
/// for the other based on the engine's selected backend.
#[derive(Clone)]
pub struct SqliteUserStore {
    pool: SqlitePool,
}

impl SqliteUserStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Wrap into an `Arc<dyn UserStore>` for [`crate::ctx::AuthCtx`].
    pub fn into_dyn(self) -> Arc<dyn UserStore> {
        Arc::new(self)
    }
}

#[async_trait::async_trait]
impl UserStore for SqliteUserStore {
    async fn create_user(&self, user: &User) -> Result<()> {
        let mut tx = self.pool.begin().await.context("begin user insert")?;
        sqlx::query(
            "INSERT INTO auth.users
                 (id, email, email_verified, display_name, password_hash, created_at, did_slug)
             VALUES (?, LOWER(?), ?, ?, NULL, ?, ?)",
        )
        .bind(&user.id)
        .bind(&user.email)
        .bind(if user.email_verified { 1i64 } else { 0i64 })
        .bind(&user.display_name)
        .bind(user.created_at)
        .bind(user.did_slug())
        .execute(&mut *tx)
        .await
        .context("auth.users insert")?;
        sqlx::query(
            "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
             VALUES (?, ?, 'owner', ?, ?)",
        )
        .bind(&user.id)
        .bind(&user.id)
        .bind(user.created_at)
        .bind(user.created_at)
        .execute(&mut *tx)
        .await
        .context("auth.tenant_members insert founder")?;
        tx.commit().await.context("commit user insert")?;
        Ok(())
    }

    async fn get_user_by_id(&self, id: &str) -> Result<Option<User>> {
        let row = sqlx::query(
            "SELECT id, email, email_verified, display_name, created_at, did_slug
             FROM auth.users WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.users select by id")?;
        Ok(row.map(map_user_row_sqlite))
    }

    async fn get_user_by_email(&self, email: &str) -> Result<Option<User>> {
        let row = sqlx::query(
            "SELECT id, email, email_verified, display_name, created_at, did_slug
             FROM auth.users WHERE LOWER(email) = LOWER(?)",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await
        .context("auth.users select by email")?;
        Ok(row.map(map_user_row_sqlite))
    }

    async fn update_user(&self, user: &User) -> Result<()> {
        sqlx::query(
            "UPDATE auth.users
             SET email = LOWER(?),
                 email_verified = ?,
                 display_name = ?
             WHERE id = ?",
        )
        .bind(&user.email)
        .bind(if user.email_verified { 1i64 } else { 0i64 })
        .bind(&user.display_name)
        .bind(&user.id)
        .execute(&self.pool)
        .await
        .context("auth.users update")?;
        Ok(())
    }

    async fn set_password_hash(&self, user_id: &str, hash: &str) -> Result<()> {
        sqlx::query("UPDATE auth.users SET password_hash = ? WHERE id = ?")
            .bind(hash)
            .bind(user_id)
            .execute(&self.pool)
            .await
            .context("auth.users set password_hash")?;
        Ok(())
    }

    async fn claim_unverified_account(
        &self,
        user_id: &str,
        now: f64,
    ) -> Result<super::claim::ClaimOutcome> {
        super::claim::claim_sqlite(&self.pool, user_id, now).await
    }

    async fn auth_epoch(&self, user_id: &str) -> Result<Option<i64>> {
        super::epoch::sqlite::auth_epoch(&self.pool, user_id).await
    }

    async fn set_password_hash_at_epoch(
        &self,
        user_id: &str,
        hash: &str,
        epoch: i64,
    ) -> Result<bool> {
        super::epoch::sqlite::password(&self.pool, user_id, hash, epoch).await
    }

    async fn add_passkey_at_epoch(
        &self,
        user_id: &str,
        cred: &PasskeyCred,
        epoch: i64,
    ) -> Result<bool> {
        super::epoch::sqlite::passkey(&self.pool, user_id, cred, epoch).await
    }

    async fn get_password_hash(&self, user_id: &str) -> Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT password_hash FROM auth.users WHERE id = ?")
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.users select password_hash")?;
        Ok(row.and_then(|r| r.0))
    }

    async fn list_passkeys(&self, user_id: &str) -> Result<Vec<PasskeyCred>> {
        let rows = sqlx::query(
            "SELECT credential_id, public_key, sign_count, transports, created_at, passkey_json
             FROM auth.passkeys WHERE user_id = ?
             ORDER BY created_at",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.passkeys list")?;
        Ok(rows.into_iter().map(map_passkey_row_sqlite).collect())
    }

    async fn add_passkey(&self, user_id: &str, cred: &PasskeyCred) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth.passkeys
                 (credential_id, user_id, public_key, sign_count, transports, created_at, passkey_json)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&cred.credential_id)
        .bind(user_id)
        .bind(&cred.public_key)
        .bind(cred.sign_count as i64)
        .bind(cred.transports.join(","))
        .bind(cred.created_at)
        .bind(cred.passkey_json.as_deref())
        .execute(&self.pool)
        .await
        .context("auth.passkeys insert")?;
        Ok(())
    }

    async fn remove_passkey(&self, credential_id: &[u8]) -> Result<bool> {
        let res = sqlx::query("DELETE FROM auth.passkeys WHERE credential_id = ?")
            .bind(credential_id)
            .execute(&self.pool)
            .await
            .context("auth.passkeys delete")?;
        Ok(res.rows_affected() > 0)
    }

    async fn get_passkey(&self, credential_id: &[u8]) -> Result<Option<(String, PasskeyCred)>> {
        let row = sqlx::query(
            "SELECT credential_id, user_id, public_key, sign_count, transports, created_at, passkey_json
             FROM auth.passkeys WHERE credential_id = ?",
        )
        .bind(credential_id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.passkeys get")?;
        Ok(row.map(|r| {
            let user_id: String = r.get("user_id");
            (user_id, map_passkey_row_sqlite(r))
        }))
    }

    async fn update_passkey_counter(
        &self,
        credential_id: &[u8],
        sign_count: u32,
        passkey_json: &str,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE auth.passkeys SET sign_count = ?, passkey_json = ?,
                 last_used_at = CAST(strftime('%s', 'now') AS REAL)
             WHERE credential_id = ?",
        )
        .bind(sign_count as i64)
        .bind(passkey_json)
        .bind(credential_id)
        .execute(&self.pool)
        .await
        .context("auth.passkeys counter update")?;
        Ok(res.rows_affected() > 0)
    }

    async fn link_upstream(&self, user_id: &str, provider: &str, subject: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth.user_upstream (provider, subject, user_id)
             VALUES (?, ?, ?)
             ON CONFLICT (provider, subject) DO UPDATE SET user_id = excluded.user_id",
        )
        .bind(provider)
        .bind(subject)
        .bind(user_id)
        .execute(&self.pool)
        .await
        .context("auth.user_upstream upsert")?;
        Ok(())
    }

    async fn get_user_by_upstream(&self, provider: &str, subject: &str) -> Result<Option<User>> {
        let row = sqlx::query(
            "SELECT u.id, u.email, u.email_verified, u.display_name, u.created_at, u.did_slug
             FROM auth.users u
             JOIN auth.user_upstream l ON l.user_id = u.id
             WHERE l.provider = ? AND l.subject = ?",
        )
        .bind(provider)
        .bind(subject)
        .fetch_optional(&self.pool)
        .await
        .context("auth.user_upstream lookup")?;
        Ok(row.map(map_user_row_sqlite))
    }

    async fn list_users(&self, limit: i64, offset: i64, search: Option<&str>) -> Result<Vec<User>> {
        let lim = limit.clamp(1, 500);
        let off = offset.max(0);
        let rows = if let Some(needle) = search {
            let pat = format!("%{}%", needle.to_lowercase());
            sqlx::query(
                "SELECT id, email, email_verified, display_name, created_at, did_slug
                 FROM auth.users
                 WHERE LOWER(COALESCE(email, '')) LIKE ?
                    OR LOWER(COALESCE(display_name, '')) LIKE ?
                 ORDER BY created_at DESC
                 LIMIT ? OFFSET ?",
            )
            .bind(&pat)
            .bind(&pat)
            .bind(lim)
            .bind(off)
            .fetch_all(&self.pool)
            .await
            .context("auth.users list (search)")?
        } else {
            sqlx::query(
                "SELECT id, email, email_verified, display_name, created_at, did_slug
                 FROM auth.users
                 ORDER BY created_at DESC
                 LIMIT ? OFFSET ?",
            )
            .bind(lim)
            .bind(off)
            .fetch_all(&self.pool)
            .await
            .context("auth.users list")?
        };
        Ok(rows.into_iter().map(map_user_row_sqlite).collect())
    }

    async fn count_users(&self, search: Option<&str>) -> Result<i64> {
        let row: (i64,) = if let Some(needle) = search {
            let pat = format!("%{}%", needle.to_lowercase());
            sqlx::query_as(
                "SELECT COUNT(*) FROM auth.users
                 WHERE LOWER(COALESCE(email, '')) LIKE ?
                    OR LOWER(COALESCE(display_name, '')) LIKE ?",
            )
            .bind(&pat)
            .bind(&pat)
            .fetch_one(&self.pool)
            .await
            .context("auth.users count (search)")?
        } else {
            sqlx::query_as("SELECT COUNT(*) FROM auth.users")
                .fetch_one(&self.pool)
                .await
                .context("auth.users count")?
        };
        Ok(row.0)
    }

    async fn delete_user(&self, id: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await.context("begin user delete")?;
        for sql in [
            "DELETE FROM auth.agent_blueprints WHERE tenant_id = ?",
            "DELETE FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?",
        ] {
            let q = sqlx::query(sql).bind(id);
            let q = if sql.contains("user_id") {
                q.bind(id)
            } else {
                q
            };
            q.execute(&mut *tx)
                .await
                .context("auth.users delete tenant")?;
        }
        let res = sqlx::query("DELETE FROM auth.users WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .context("auth.users delete")?;
        tx.commit().await.context("commit user delete")?;
        Ok(res.rows_affected() > 0)
    }

    async fn get_tenant_name(&self, tenant_id: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT name FROM auth.tenants WHERE tenant_id = ?")
            .bind(tenant_id)
            .fetch_optional(&self.pool)
            .await
            .context("auth.tenants get")?;
        Ok(row.map(|r| r.get("name")))
    }

    async fn set_tenant_name(&self, tenant_id: &str, name: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth.tenants (tenant_id, name, created_at, did) VALUES (?, ?, ?, ?)
             ON CONFLICT (tenant_id) DO UPDATE SET name = excluded.name",
        )
        .bind(tenant_id)
        .bind(name)
        .bind(crate::agent_identity::now_secs())
        .bind(crate::console::orgs::org_did(tenant_id))
        .execute(&self.pool)
        .await
        .context("auth.tenants set")?;
        Ok(())
    }

    async fn list_upstream_for_user(&self, user_id: &str) -> Result<Vec<(String, String)>> {
        let rows = sqlx::query(
            "SELECT provider, subject FROM auth.user_upstream
             WHERE user_id = ? ORDER BY provider, subject",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.user_upstream list")?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.get::<String, _>("provider"),
                    r.get::<String, _>("subject"),
                )
            })
            .collect())
    }

    async fn create_signup_invite(&self, invite: &SignupInvite) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth.signup_invites
                 (code_hash, created_at, expires_at, used_by_user_id, used_at,
                  created_by_tenant, sent_to_email, revoked_at)
             VALUES (?, ?, ?, NULL, NULL, ?, ?, NULL)",
        )
        .bind(&invite.code_hash)
        .bind(invite.created_at)
        .bind(invite.expires_at)
        .bind(&invite.created_by_tenant)
        .bind(&invite.sent_to_email)
        .execute(&self.pool)
        .await
        .context("auth.signup_invites insert")?;
        Ok(())
    }

    async fn redeem_signup_invite(&self, code_hash: &str, user_id: &str, now: f64) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE auth.signup_invites
             SET used_by_user_id = ?, used_at = ?
             WHERE code_hash = ?
               AND used_at IS NULL
               AND revoked_at IS NULL
               AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(user_id)
        .bind(now)
        .bind(code_hash)
        .bind(now)
        .execute(&self.pool)
        .await
        .context("auth.signup_invites redeem")?;
        Ok(updated.rows_affected() > 0)
    }

    async fn list_signup_invites(&self) -> Result<Vec<SignupInvite>> {
        let rows = sqlx::query(&format!(
            "SELECT {INVITE_COLUMNS} FROM auth.signup_invites ORDER BY created_at DESC"
        ))
        .fetch_all(&self.pool)
        .await
        .context("auth.signup_invites list")?;
        Ok(rows.iter().map(invite_from_row).collect())
    }

    async fn create_signup_invite_within_quota(
        &self,
        invite: &SignupInvite,
        limit: i64,
    ) -> Result<bool> {
        let inserted = sqlx::query(
            "INSERT INTO auth.signup_invites
                 (code_hash, created_at, expires_at, used_by_user_id, used_at,
                  created_by_tenant, sent_to_email, revoked_at)
             SELECT ?1, ?2, ?3, NULL, NULL, ?4, ?5, NULL
             WHERE (SELECT COUNT(*) FROM auth.signup_invites
                    WHERE created_by_tenant = ?4 AND revoked_at IS NULL
                      AND (used_at IS NOT NULL OR expires_at IS NULL OR expires_at > ?2)) < ?6",
        )
        .bind(&invite.code_hash)
        .bind(invite.created_at)
        .bind(invite.expires_at)
        .bind(&invite.created_by_tenant)
        .bind(&invite.sent_to_email)
        .bind(limit)
        .execute(&self.pool)
        .await
        .context("auth.signup_invites quota insert")?;
        Ok(inserted.rows_affected() > 0)
    }

    async fn get_signup_invite(&self, code_hash: &str) -> Result<Option<SignupInvite>> {
        let row = sqlx::query(&format!(
            "SELECT {INVITE_COLUMNS} FROM auth.signup_invites WHERE code_hash = ?"
        ))
        .bind(code_hash)
        .fetch_optional(&self.pool)
        .await
        .context("auth.signup_invites get")?;
        Ok(row.as_ref().map(invite_from_row))
    }

    async fn list_signup_invites_for_tenant(&self, tenant_id: &str) -> Result<Vec<SignupInvite>> {
        let rows = sqlx::query(&format!(
            "SELECT {INVITE_COLUMNS} FROM auth.signup_invites
             WHERE created_by_tenant = ? ORDER BY created_at DESC"
        ))
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.signup_invites list for tenant")?;
        Ok(rows.iter().map(invite_from_row).collect())
    }

    async fn revoke_signup_invite(
        &self,
        tenant_id: &str,
        code_hash: &str,
        now: f64,
    ) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE auth.signup_invites SET revoked_at = ?
             WHERE code_hash = ? AND created_by_tenant = ?
               AND used_at IS NULL AND revoked_at IS NULL",
        )
        .bind(now)
        .bind(code_hash)
        .bind(tenant_id)
        .execute(&self.pool)
        .await
        .context("auth.signup_invites revoke")?;
        Ok(updated.rows_affected() > 0)
    }

    async fn mark_signup_invite_sent(
        &self,
        tenant_id: &str,
        code_hash: &str,
        email: &str,
    ) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE auth.signup_invites SET sent_to_email = ?
             WHERE code_hash = ? AND created_by_tenant = ?
               AND used_at IS NULL AND revoked_at IS NULL",
        )
        .bind(email)
        .bind(code_hash)
        .bind(tenant_id)
        .execute(&self.pool)
        .await
        .context("auth.signup_invites mark sent")?;
        Ok(updated.rows_affected() > 0)
    }
}

const INVITE_COLUMNS: &str = "code_hash, created_at, expires_at, used_by_user_id, used_at, \
     created_by_tenant, sent_to_email, revoked_at";

fn invite_from_row(r: &sqlx::sqlite::SqliteRow) -> SignupInvite {
    SignupInvite {
        code_hash: r.get("code_hash"),
        created_at: r.get("created_at"),
        expires_at: r.get("expires_at"),
        used_by_user_id: r.get("used_by_user_id"),
        used_at: r.get("used_at"),
        created_by_tenant: r.get("created_by_tenant"),
        sent_to_email: r.get("sent_to_email"),
        revoked_at: r.get("revoked_at"),
    }
}

/// Session store backed by `auth.sessions`. Independent struct from
/// [`SqliteUserStore`] because they're independently mockable in
/// tests and the engine may swap one without the other.
#[derive(Clone)]
pub struct SqliteSessionStore {
    pool: SqlitePool,
}

impl SqliteSessionStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub fn into_dyn(self) -> Arc<dyn SessionStore> {
        Arc::new(self)
    }
}

#[async_trait::async_trait]
impl SessionStore for SqliteSessionStore {
    async fn create(&self, session: &Session) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth.sessions
                 (id, user_id, csrf_token, created_at, expires_at, ip_hash, user_agent_hash)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&session.id)
        .bind(&session.user_id)
        .bind(&session.csrf_token)
        .bind(session.created_at)
        .bind(session.expires_at)
        .bind(&session.ip_hash)
        .bind(&session.user_agent_hash)
        .execute(&self.pool)
        .await
        .context("auth.sessions insert")?;
        Ok(())
    }

    async fn create_if_epoch(&self, session: &Session, epoch: i64) -> Result<bool> {
        super::epoch::sqlite::session(&self.pool, session, epoch).await
    }

    async fn get(&self, id: &str) -> Result<Option<Session>> {
        let row = sqlx::query(
            "SELECT id, user_id, csrf_token, created_at, expires_at, ip_hash, user_agent_hash
             FROM auth.sessions WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.sessions select")?;
        Ok(row.map(map_session_row_sqlite))
    }

    async fn delete(&self, id: &str) -> Result<bool> {
        let res = sqlx::query("DELETE FROM auth.sessions WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .context("auth.sessions delete")?;
        Ok(res.rows_affected() > 0)
    }

    async fn list_for_user(&self, user_id: &str) -> Result<Vec<Session>> {
        let rows = sqlx::query(
            "SELECT id, user_id, csrf_token, created_at, expires_at, ip_hash, user_agent_hash
             FROM auth.sessions WHERE user_id = ? ORDER BY created_at DESC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.sessions list_for_user")?;
        Ok(rows.into_iter().map(map_session_row_sqlite).collect())
    }

    async fn delete_for_user(&self, user_id: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM auth.sessions WHERE user_id = ?")
            .bind(user_id)
            .execute(&self.pool)
            .await
            .context("auth.sessions delete_for_user")?;
        Ok(res.rows_affected())
    }

    async fn purge_expired(&self, now: f64) -> Result<u64> {
        let res = sqlx::query("DELETE FROM auth.sessions WHERE expires_at <= ?")
            .bind(now)
            .execute(&self.pool)
            .await
            .context("auth.sessions purge_expired")?;
        Ok(res.rows_affected())
    }

    async fn list_all(
        &self,
        limit: i64,
        offset: i64,
        user_filter: Option<&str>,
    ) -> Result<Vec<Session>> {
        let lim = limit.clamp(1, 500);
        let off = offset.max(0);
        let rows = if let Some(uid) = user_filter {
            sqlx::query(
                "SELECT id, user_id, csrf_token, created_at, expires_at, ip_hash, user_agent_hash
                 FROM auth.sessions WHERE user_id = ?
                 ORDER BY created_at DESC
                 LIMIT ? OFFSET ?",
            )
            .bind(uid)
            .bind(lim)
            .bind(off)
            .fetch_all(&self.pool)
            .await
            .context("auth.sessions list_all (user filter)")?
        } else {
            sqlx::query(
                "SELECT id, user_id, csrf_token, created_at, expires_at, ip_hash, user_agent_hash
                 FROM auth.sessions
                 ORDER BY created_at DESC
                 LIMIT ? OFFSET ?",
            )
            .bind(lim)
            .bind(off)
            .fetch_all(&self.pool)
            .await
            .context("auth.sessions list_all")?
        };
        Ok(rows.into_iter().map(map_session_row_sqlite).collect())
    }

    async fn count_all(&self, user_filter: Option<&str>) -> Result<i64> {
        let row: (i64,) = if let Some(uid) = user_filter {
            sqlx::query_as("SELECT COUNT(*) FROM auth.sessions WHERE user_id = ?")
                .bind(uid)
                .fetch_one(&self.pool)
                .await
                .context("auth.sessions count_all (user filter)")?
        } else {
            sqlx::query_as("SELECT COUNT(*) FROM auth.sessions")
                .fetch_one(&self.pool)
                .await
                .context("auth.sessions count_all")?
        };
        Ok(row.0)
    }
}

fn map_user_row_sqlite(row: sqlx::sqlite::SqliteRow) -> User {
    let email_verified: i64 = row.get("email_verified");
    User {
        id: row.get("id"),
        email: row.get("email"),
        email_verified: email_verified != 0,
        display_name: row.get("display_name"),
        created_at: row.get("created_at"),
        did_slug: row.get("did_slug"),
    }
}

fn map_session_row_sqlite(row: sqlx::sqlite::SqliteRow) -> Session {
    Session {
        id: row.get("id"),
        user_id: row.get("user_id"),
        csrf_token: row.get("csrf_token"),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
        ip_hash: row.get("ip_hash"),
        user_agent_hash: row.get("user_agent_hash"),
    }
}

fn map_passkey_row_sqlite(row: sqlx::sqlite::SqliteRow) -> PasskeyCred {
    let transports: String = row.get("transports");
    let sign_count: i64 = row.get("sign_count");
    PasskeyCred {
        credential_id: row.get("credential_id"),
        public_key: row.get("public_key"),
        sign_count: sign_count.max(0) as u32,
        transports: if transports.is_empty() {
            Vec::new()
        } else {
            transports.split(',').map(|s| s.to_string()).collect()
        },
        created_at: row.get("created_at"),
        passkey_json: row.get("passkey_json"),
    }
}

#[derive(Clone)]
pub struct SqliteAgentIdentityStore {
    pool: SqlitePool,
}

impl SqliteAgentIdentityStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub fn into_dyn(self) -> Arc<dyn super::AgentIdentityStore> {
        Arc::new(self)
    }

    pub(super) fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

fn json_text<T: serde::Serialize>(value: &T, fallback: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| fallback.to_string())
}

fn parse_strings(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn parse_policy(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::json!({}))
}

#[async_trait::async_trait]
impl super::AgentIdentityStore for SqliteAgentIdentityStore {
    async fn create_blueprint(&self, b: &super::Blueprint) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth.agent_blueprints
                 (id, tenant_id, display_name, harness, default_skills, transport, grants, policy, skills_manifest, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&b.id)
        .bind(&b.tenant_id)
        .bind(&b.display_name)
        .bind(&b.harness)
        .bind(json_text(&b.default_skills, "[]"))
        .bind(&b.transport)
        .bind(json_text(&b.grants, "[]"))
        .bind(json_text(&b.policy, "{}"))
        .bind(json_text(&b.skills_manifest, "[]"))
        .bind(b.created_at)
        .bind(b.updated_at)
        .execute(&self.pool)
        .await
        .context("auth.agent_blueprints insert")?;
        Ok(())
    }

    async fn get_blueprint(&self, tenant_id: &str, id: &str) -> Result<Option<super::Blueprint>> {
        let row = sqlx::query(
            "SELECT id, tenant_id, display_name, harness, default_skills, transport, grants, policy, skills_manifest, created_at, updated_at
             FROM auth.agent_blueprints WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.agent_blueprints select")?;
        Ok(row.map(map_blueprint_row_sqlite))
    }

    async fn list_blueprints(&self, tenant_id: &str) -> Result<Vec<super::Blueprint>> {
        let rows = sqlx::query(
            "SELECT id, tenant_id, display_name, harness, default_skills, transport, grants, policy, skills_manifest, created_at, updated_at
             FROM auth.agent_blueprints WHERE tenant_id = ? ORDER BY created_at",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.agent_blueprints list")?;
        Ok(rows.into_iter().map(map_blueprint_row_sqlite).collect())
    }

    async fn create_instance(&self, inst: &super::AgentInstance) -> Result<()> {
        super::sqlite_lifecycle::insert_instance(&self.pool, inst, None)
            .await
            .map(drop)
    }

    async fn create_instance_at_epoch(
        &self,
        inst: &super::AgentInstance,
        epoch: i64,
    ) -> Result<bool> {
        super::sqlite_lifecycle::insert_instance(&self.pool, inst, Some(epoch)).await
    }

    async fn get_instance(
        &self,
        tenant_id: &str,
        id: &str,
    ) -> Result<Option<super::AgentInstance>> {
        let row = sqlx::query(
            "SELECT id, blueprint_id, tenant_id, slug, display_name, did, public_key, status, card_signature, card_statement, custody, enrolled_by, created_at
             FROM auth.agent_instances WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.agent_instances select")?;
        Ok(row.map(map_instance_row_sqlite))
    }

    async fn get_instance_by_did(&self, did: &str) -> Result<Option<super::AgentInstance>> {
        let row = sqlx::query(
            "SELECT id, blueprint_id, tenant_id, slug, display_name, did, public_key, status, card_signature, card_statement, custody, enrolled_by, created_at
             FROM auth.agent_instances WHERE did = ?",
        )
        .bind(did)
        .fetch_optional(&self.pool)
        .await
        .context("auth.agent_instances select by did")?;
        Ok(row.map(map_instance_row_sqlite))
    }

    async fn update_instance(
        &self,
        tenant_id: &str,
        id: &str,
        public_key: Option<&str>,
        status: Option<&str>,
        adder: Option<(&str, i64)>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.context("begin instance update")?;
        let user = adder.map(|(user, _)| user);
        let res = sqlx::query(
            "UPDATE auth.agent_instances
             SET public_key = COALESCE(?, public_key), status = COALESCE(?, status),
                 card_signature = CASE WHEN ? IS NULL THEN card_signature ELSE NULL END,
                 card_statement = CASE WHEN ? IS NULL THEN card_statement ELSE NULL END,
                 enrolled_by = CASE WHEN ? IS NULL THEN enrolled_by ELSE ? END
             WHERE tenant_id = ? AND id = ? AND status <> 'removed' AND (? IS NULL OR custody = 'client')
               AND (? IS NULL OR (SELECT auth_epoch FROM auth.users WHERE id = ?) = ?)",
        )
        .bind(public_key)
        .bind(status)
        .bind(public_key)
        .bind(public_key)
        .bind(public_key)
        .bind(user)
        .bind(tenant_id)
        .bind(id)
        .bind(public_key)
        .bind(user)
        .bind(user)
        .bind(adder.map(|(_, epoch)| epoch))
        .execute(&mut *tx)
        .await
        .context("auth.agent_instances update")?;
        if res.rows_affected() == 0 {
            return Ok(false);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        if let Some(key) = public_key {
            super::sqlite_lifecycle::replace_all_keys(&mut tx, tenant_id, id, key, user, now)
                .await?;
        }
        super::sqlite_lifecycle::void_codes_in(&mut tx, id, now).await?;
        tx.commit().await.context("commit instance update")?;
        Ok(true)
    }

    async fn get_instance_by_slug(
        &self,
        tenant_id: &str,
        slug: &str,
    ) -> Result<Option<super::AgentInstance>> {
        let row = sqlx::query(
            "SELECT id, blueprint_id, tenant_id, slug, display_name, did, public_key, status, card_signature, card_statement, custody, enrolled_by, created_at
             FROM auth.agent_instances WHERE tenant_id = ? AND slug = ?",
        )
        .bind(tenant_id)
        .bind(slug)
        .fetch_optional(&self.pool)
        .await
        .context("auth.agent_instances select by slug")?;
        Ok(row.map(map_instance_row_sqlite))
    }

    async fn list_instances(
        &self,
        tenant_id: &str,
        blueprint_id: Option<&str>,
    ) -> Result<Vec<super::AgentInstance>> {
        let rows = if let Some(bid) = blueprint_id {
            sqlx::query(
                "SELECT id, blueprint_id, tenant_id, slug, display_name, did, public_key, status, card_signature, card_statement, custody, enrolled_by, created_at
                 FROM auth.agent_instances
                 WHERE tenant_id = ? AND blueprint_id = ? AND status <> 'removed' ORDER BY created_at",
            )
            .bind(tenant_id)
            .bind(bid)
            .fetch_all(&self.pool)
            .await
        } else {
            sqlx::query(
                "SELECT id, blueprint_id, tenant_id, slug, display_name, did, public_key, status, card_signature, card_statement, custody, enrolled_by, created_at
                 FROM auth.agent_instances
                 WHERE tenant_id = ? AND status <> 'removed' ORDER BY created_at",
            )
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await
        }
        .context("auth.agent_instances list")?;
        Ok(rows.into_iter().map(map_instance_row_sqlite).collect())
    }

    async fn set_card_signature(
        &self,
        tenant_id: &str,
        id: &str,
        signature: &str,
        statement: &str,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE auth.agent_instances
             SET card_signature = ?, card_statement = ?
             WHERE tenant_id = ? AND id = ?",
        )
        .bind(signature)
        .bind(statement)
        .bind(tenant_id)
        .bind(id)
        .execute(&self.pool)
        .await
        .context("auth.agent_instances set card signature")?;
        Ok(res.rows_affected() > 0)
    }

    async fn create_subscription(&self, subscription: &super::Subscription) -> Result<()> {
        let s = subscription;
        sqlx::query(
            "INSERT INTO auth.subscriptions
             (id, subscriber_tenant_id, service_tenant_id, service_slug, service_did, plan, limits, status, billing_ref, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&s.id)
        .bind(&s.subscriber_tenant_id)
        .bind(&s.service_tenant_id)
        .bind(&s.service_slug)
        .bind(&s.service_did)
        .bind(&s.plan)
        .bind(json_text(&s.limits, "{}"))
        .bind(&s.status)
        .bind(&s.billing_ref)
        .bind(s.created_at)
        .bind(s.updated_at)
        .execute(&self.pool)
        .await
        .context("auth.subscriptions insert")?;
        Ok(())
    }

    async fn get_subscription(
        &self,
        subscriber_tenant_id: &str,
        id: &str,
    ) -> Result<Option<super::Subscription>> {
        let row = sqlx::query(
            "SELECT id, subscriber_tenant_id, service_tenant_id, service_slug, service_did, plan, limits, status, billing_ref, created_at, updated_at
             FROM auth.subscriptions WHERE subscriber_tenant_id = ? AND id = ?",
        )
        .bind(subscriber_tenant_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.subscriptions get")?;
        Ok(row.map(map_subscription_row_sqlite))
    }

    async fn list_subscriptions(
        &self,
        subscriber_tenant_id: &str,
    ) -> Result<Vec<super::Subscription>> {
        let rows = sqlx::query(
            "SELECT id, subscriber_tenant_id, service_tenant_id, service_slug, service_did, plan, limits, status, billing_ref, created_at, updated_at
             FROM auth.subscriptions WHERE subscriber_tenant_id = ? ORDER BY created_at",
        )
        .bind(subscriber_tenant_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.subscriptions list")?;
        Ok(rows.into_iter().map(map_subscription_row_sqlite).collect())
    }

    async fn list_subscriptions_for_service(
        &self,
        service_did: &str,
        subscriber_tenant_id: Option<&str>,
    ) -> Result<Vec<super::Subscription>> {
        let rows = sqlx::query(
            "SELECT id, subscriber_tenant_id, service_tenant_id, service_slug, service_did, plan, limits, status, billing_ref, created_at, updated_at
             FROM auth.subscriptions
             WHERE service_did = ? AND (? IS NULL OR subscriber_tenant_id = ?)
             ORDER BY created_at",
        )
        .bind(service_did)
        .bind(subscriber_tenant_id)
        .bind(subscriber_tenant_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.subscriptions list for service")?;
        Ok(rows.into_iter().map(map_subscription_row_sqlite).collect())
    }

    async fn set_subscription_status(
        &self,
        subscriber_tenant_id: &str,
        id: &str,
        status: &str,
        updated_at: f64,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE auth.subscriptions
             SET status = ?, updated_at = ?
             WHERE subscriber_tenant_id = ? AND id = ?",
        )
        .bind(status)
        .bind(updated_at)
        .bind(subscriber_tenant_id)
        .bind(id)
        .execute(&self.pool)
        .await
        .context("auth.subscriptions set status")?;
        Ok(res.rows_affected() > 0)
    }
}

fn map_blueprint_row_sqlite(row: sqlx::sqlite::SqliteRow) -> super::Blueprint {
    let skills: String = row.get("default_skills");
    let grants: String = row.get("grants");
    let policy: String = row.get("policy");
    let manifest: String = row.get("skills_manifest");
    super::Blueprint {
        id: row.get("id"),
        tenant_id: row.get("tenant_id"),
        display_name: row.get("display_name"),
        harness: row.get("harness"),
        default_skills: parse_strings(&skills),
        transport: row.get("transport"),
        grants: parse_strings(&grants),
        policy: parse_policy(&policy),
        skills_manifest: serde_json::from_str(&manifest).unwrap_or_default(),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

fn map_instance_row_sqlite(row: sqlx::sqlite::SqliteRow) -> super::AgentInstance {
    super::AgentInstance {
        id: row.get("id"),
        blueprint_id: row.get("blueprint_id"),
        tenant_id: row.get("tenant_id"),
        slug: row.get("slug"),
        display_name: row.get("display_name"),
        did: row.get("did"),
        public_key: row.get("public_key"),
        status: row.get("status"),
        card_signature: row.get("card_signature"),
        card_statement: row.get("card_statement"),
        custody: row.get("custody"),
        enrolled_by: row.get("enrolled_by"),
        created_at: row.get("created_at"),
    }
}

fn map_subscription_row_sqlite(row: sqlx::sqlite::SqliteRow) -> super::Subscription {
    let limits: String = row.get("limits");
    super::Subscription {
        id: row.get("id"),
        subscriber_tenant_id: row.get("subscriber_tenant_id"),
        service_tenant_id: row.get("service_tenant_id"),
        service_slug: row.get("service_slug"),
        service_did: row.get("service_did"),
        plan: row.get("plan"),
        limits: parse_policy(&limits),
        status: row.get("status"),
        billing_ref: row.get("billing_ref"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}
