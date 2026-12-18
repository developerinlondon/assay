//! Postgres implementations of [`UserStore`] and [`SessionStore`].
//!
//! Tables live in the `auth` schema (created/migrated by
//! [`crate::schema::migrate_postgres`]). Queries are schema-qualified
//! (`auth.users`, …) so the connection's `search_path` is irrelevant —
//! matches the rest of the codebase's "explicit > implicit" stance.

use std::sync::Arc;

use anyhow::{Context, Result};
use sqlx::{PgPool, Row};

use super::types::{PasskeyCred, Session, SignupInvite, User};
use super::{SessionStore, UserStore};

/// User store backed by a shared `PgPool`. Cheap to clone (the
/// underlying pool is `Arc`d already).
#[derive(Clone)]
pub struct PostgresUserStore {
    pool: PgPool,
}

impl PostgresUserStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Wrap into an `Arc<dyn UserStore>` for [`crate::ctx::AuthCtx`].
    pub fn into_dyn(self) -> Arc<dyn UserStore> {
        Arc::new(self)
    }
}

#[async_trait::async_trait]
impl UserStore for PostgresUserStore {
    async fn create_user(&self, user: &User) -> Result<()> {
        let mut tx = self.pool.begin().await.context("begin user insert")?;
        sqlx::query(
            "INSERT INTO auth.users
                 (id, email, email_verified, display_name, password_hash, created_at, did_slug)
             VALUES ($1, LOWER($2), $3, $4, NULL, $5, $6)",
        )
        .bind(&user.id)
        .bind(&user.email)
        .bind(user.email_verified)
        .bind(&user.display_name)
        .bind(user.created_at)
        .bind(user.did_slug())
        .execute(&mut *tx)
        .await
        .context("auth.users insert")?;
        sqlx::query(
            "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
             VALUES ($1, $2, 'owner', $3, $4)",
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
             FROM auth.users WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.users select by id")?;
        Ok(row.map(map_user_row_pg))
    }

    async fn get_user_by_email(&self, email: &str) -> Result<Option<User>> {
        let row = sqlx::query(
            "SELECT id, email, email_verified, display_name, created_at, did_slug
             FROM auth.users WHERE LOWER(email) = LOWER($1)",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await
        .context("auth.users select by email")?;
        Ok(row.map(map_user_row_pg))
    }

    async fn update_user(&self, user: &User) -> Result<()> {
        sqlx::query(
            "UPDATE auth.users
             SET email = LOWER($2),
                 email_verified = $3,
                 display_name = $4
             WHERE id = $1",
        )
        .bind(&user.id)
        .bind(&user.email)
        .bind(user.email_verified)
        .bind(&user.display_name)
        .execute(&self.pool)
        .await
        .context("auth.users update")?;
        Ok(())
    }

    async fn set_password_hash(&self, user_id: &str, hash: &str) -> Result<()> {
        sqlx::query("UPDATE auth.users SET password_hash = $2 WHERE id = $1")
            .bind(user_id)
            .bind(hash)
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
        super::claim::claim_pg(&self.pool, user_id, now).await
    }

    async fn auth_epoch(&self, user_id: &str) -> Result<Option<i64>> {
        super::epoch::pg::auth_epoch(&self.pool, user_id).await
    }

    async fn set_password_hash_at_epoch(
        &self,
        user_id: &str,
        hash: &str,
        epoch: i64,
    ) -> Result<bool> {
        super::epoch::pg::password(&self.pool, user_id, hash, epoch).await
    }

    async fn add_passkey_at_epoch(
        &self,
        user_id: &str,
        cred: &PasskeyCred,
        epoch: i64,
    ) -> Result<bool> {
        super::epoch::pg::passkey(&self.pool, user_id, cred, epoch).await
    }

    async fn get_password_hash(&self, user_id: &str) -> Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT password_hash FROM auth.users WHERE id = $1")
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await
                .context("auth.users select password_hash")?;
        Ok(row.and_then(|r| r.0))
    }

    async fn list_passkeys(&self, user_id: &str) -> Result<Vec<PasskeyCred>> {
        let rows = sqlx::query(
            "SELECT credential_id, public_key, sign_count, transports, created_at, passkey_json
             FROM auth.passkeys WHERE user_id = $1
             ORDER BY created_at",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.passkeys list")?;
        Ok(rows.into_iter().map(map_passkey_row_pg).collect())
    }

    async fn add_passkey(&self, user_id: &str, cred: &PasskeyCred) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth.passkeys
                 (credential_id, user_id, public_key, sign_count, transports, created_at, passkey_json)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(&cred.credential_id)
        .bind(user_id)
        .bind(&cred.public_key)
        .bind(cred.sign_count as i32)
        .bind(cred.transports.join(","))
        .bind(cred.created_at)
        .bind(cred.passkey_json.as_deref())
        .execute(&self.pool)
        .await
        .context("auth.passkeys insert")?;
        Ok(())
    }

    async fn remove_passkey(&self, credential_id: &[u8]) -> Result<bool> {
        let res = sqlx::query("DELETE FROM auth.passkeys WHERE credential_id = $1")
            .bind(credential_id)
            .execute(&self.pool)
            .await
            .context("auth.passkeys delete")?;
        Ok(res.rows_affected() > 0)
    }

    async fn get_passkey(&self, credential_id: &[u8]) -> Result<Option<(String, PasskeyCred)>> {
        let row = sqlx::query(
            "SELECT credential_id, user_id, public_key, sign_count, transports, created_at, passkey_json
             FROM auth.passkeys WHERE credential_id = $1",
        )
        .bind(credential_id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.passkeys get")?;
        Ok(row.map(|r| {
            let user_id: String = r.get("user_id");
            (user_id, map_passkey_row_pg(r))
        }))
    }

    async fn update_passkey_counter(
        &self,
        credential_id: &[u8],
        sign_count: u32,
        passkey_json: &str,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE auth.passkeys SET sign_count = $1, passkey_json = $2,
                 last_used_at = EXTRACT(EPOCH FROM now())
             WHERE credential_id = $3",
        )
        .bind(sign_count as i32)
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
             VALUES ($1, $2, $3)
             ON CONFLICT (provider, subject) DO UPDATE SET user_id = EXCLUDED.user_id",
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
             WHERE l.provider = $1 AND l.subject = $2",
        )
        .bind(provider)
        .bind(subject)
        .fetch_optional(&self.pool)
        .await
        .context("auth.user_upstream lookup")?;
        Ok(row.map(map_user_row_pg))
    }

    async fn list_users(&self, limit: i64, offset: i64, search: Option<&str>) -> Result<Vec<User>> {
        // Cap limit at 500 — the admin dashboard pages 50 at a time so
        // anything bigger is either a misconfigured client or a probe.
        let lim = limit.clamp(1, 500);
        let off = offset.max(0);
        let rows = if let Some(needle) = search {
            let pat = format!("%{}%", needle.to_lowercase());
            sqlx::query(
                "SELECT id, email, email_verified, display_name, created_at, did_slug
                 FROM auth.users
                 WHERE LOWER(COALESCE(email, '')) LIKE $1
                    OR LOWER(COALESCE(display_name, '')) LIKE $1
                 ORDER BY created_at DESC
                 LIMIT $2 OFFSET $3",
            )
            .bind(pat)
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
                 LIMIT $1 OFFSET $2",
            )
            .bind(lim)
            .bind(off)
            .fetch_all(&self.pool)
            .await
            .context("auth.users list")?
        };
        Ok(rows.into_iter().map(map_user_row_pg).collect())
    }

    async fn count_users(&self, search: Option<&str>) -> Result<i64> {
        let row: (i64,) = if let Some(needle) = search {
            let pat = format!("%{}%", needle.to_lowercase());
            sqlx::query_as(
                "SELECT COUNT(*) FROM auth.users
                 WHERE LOWER(COALESCE(email, '')) LIKE $1
                    OR LOWER(COALESCE(display_name, '')) LIKE $1",
            )
            .bind(pat)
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
            "DELETE FROM auth.agent_blueprints WHERE tenant_id = $1",
            "DELETE FROM auth.tenant_members WHERE tenant_id = $1 AND user_id = $2",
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
        let res = sqlx::query("DELETE FROM auth.users WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .context("auth.users delete")?;
        tx.commit().await.context("commit user delete")?;
        Ok(res.rows_affected() > 0)
    }

    async fn get_tenant_name(&self, tenant_id: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT name FROM auth.tenants WHERE tenant_id = $1")
            .bind(tenant_id)
            .fetch_optional(&self.pool)
            .await
            .context("auth.tenants get")?;
        Ok(row.map(|r| r.get("name")))
    }

    async fn set_tenant_name(&self, tenant_id: &str, name: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth.tenants (tenant_id, name, created_at, did) VALUES ($1, $2, $3, $4)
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
             WHERE user_id = $1 ORDER BY provider, subject",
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
             VALUES ($1, $2, $3, NULL, NULL, $4, $5, NULL)",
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
             SET used_by_user_id = $1, used_at = $2
             WHERE code_hash = $3
               AND used_at IS NULL
               AND revoked_at IS NULL
               AND (expires_at IS NULL OR expires_at > $4)",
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
        let mut tx = self
            .pool
            .begin()
            .await
            .context("auth.signup_invites quota begin")?;
        let tenant = invite.created_by_tenant.as_deref().unwrap_or_default();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .context("auth.signup_invites quota lock")?;
        let inserted = sqlx::query(
            "INSERT INTO auth.signup_invites
                 (code_hash, created_at, expires_at, used_by_user_id, used_at,
                  created_by_tenant, sent_to_email, revoked_at)
             SELECT $1, $2, $3, NULL, NULL, $4, $5, NULL
             WHERE (SELECT COUNT(*) FROM auth.signup_invites
                    WHERE created_by_tenant = $4 AND revoked_at IS NULL
                      AND (used_at IS NOT NULL OR expires_at IS NULL OR expires_at > $2)) < $6",
        )
        .bind(&invite.code_hash)
        .bind(invite.created_at)
        .bind(invite.expires_at)
        .bind(&invite.created_by_tenant)
        .bind(&invite.sent_to_email)
        .bind(limit)
        .execute(&mut *tx)
        .await
        .context("auth.signup_invites quota insert")?;
        tx.commit()
            .await
            .context("auth.signup_invites quota commit")?;
        Ok(inserted.rows_affected() > 0)
    }

    async fn get_signup_invite(&self, code_hash: &str) -> Result<Option<SignupInvite>> {
        let row = sqlx::query(&format!(
            "SELECT {INVITE_COLUMNS} FROM auth.signup_invites WHERE code_hash = $1"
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
             WHERE created_by_tenant = $1 ORDER BY created_at DESC"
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
            "UPDATE auth.signup_invites SET revoked_at = $1
             WHERE code_hash = $2 AND created_by_tenant = $3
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
            "UPDATE auth.signup_invites SET sent_to_email = $1
             WHERE code_hash = $2 AND created_by_tenant = $3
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

fn invite_from_row(r: &sqlx::postgres::PgRow) -> SignupInvite {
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
/// [`PostgresUserStore`] because they're independently mockable in
/// tests and the engine may swap one without the other.
#[derive(Clone)]
pub struct PostgresSessionStore {
    pool: PgPool,
}

impl PostgresSessionStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn into_dyn(self) -> Arc<dyn SessionStore> {
        Arc::new(self)
    }
}

#[async_trait::async_trait]
impl SessionStore for PostgresSessionStore {
    async fn create(&self, session: &Session) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth.sessions
                 (id, user_id, csrf_token, created_at, expires_at, ip_hash, user_agent_hash)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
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
        super::epoch::pg::session(&self.pool, session, epoch).await
    }

    async fn get(&self, id: &str) -> Result<Option<Session>> {
        let row = sqlx::query(
            "SELECT id, user_id, csrf_token, created_at, expires_at, ip_hash, user_agent_hash
             FROM auth.sessions WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.sessions select")?;
        Ok(row.map(map_session_row_pg))
    }

    async fn delete(&self, id: &str) -> Result<bool> {
        let res = sqlx::query("DELETE FROM auth.sessions WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .context("auth.sessions delete")?;
        Ok(res.rows_affected() > 0)
    }

    async fn list_for_user(&self, user_id: &str) -> Result<Vec<Session>> {
        let rows = sqlx::query(
            "SELECT id, user_id, csrf_token, created_at, expires_at, ip_hash, user_agent_hash
             FROM auth.sessions WHERE user_id = $1 ORDER BY created_at DESC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.sessions list_for_user")?;
        Ok(rows.into_iter().map(map_session_row_pg).collect())
    }

    async fn delete_for_user(&self, user_id: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM auth.sessions WHERE user_id = $1")
            .bind(user_id)
            .execute(&self.pool)
            .await
            .context("auth.sessions delete_for_user")?;
        Ok(res.rows_affected())
    }

    async fn purge_expired(&self, now: f64) -> Result<u64> {
        let res = sqlx::query("DELETE FROM auth.sessions WHERE expires_at <= $1")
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
                 FROM auth.sessions WHERE user_id = $1
                 ORDER BY created_at DESC
                 LIMIT $2 OFFSET $3",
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
                 LIMIT $1 OFFSET $2",
            )
            .bind(lim)
            .bind(off)
            .fetch_all(&self.pool)
            .await
            .context("auth.sessions list_all")?
        };
        Ok(rows.into_iter().map(map_session_row_pg).collect())
    }

    async fn count_all(&self, user_filter: Option<&str>) -> Result<i64> {
        let row: (i64,) = if let Some(uid) = user_filter {
            sqlx::query_as("SELECT COUNT(*) FROM auth.sessions WHERE user_id = $1")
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

fn map_user_row_pg(row: sqlx::postgres::PgRow) -> User {
    User {
        id: row.get("id"),
        email: row.get("email"),
        email_verified: row.get("email_verified"),
        display_name: row.get("display_name"),
        created_at: row.get("created_at"),
        did_slug: row.get("did_slug"),
    }
}

fn map_session_row_pg(row: sqlx::postgres::PgRow) -> Session {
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

fn map_passkey_row_pg(row: sqlx::postgres::PgRow) -> PasskeyCred {
    let transports: String = row.get("transports");
    let sign_count: i32 = row.get("sign_count");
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
pub struct PostgresAgentIdentityStore {
    pool: PgPool,
}

impl PostgresAgentIdentityStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn into_dyn(self) -> Arc<dyn super::AgentIdentityStore> {
        Arc::new(self)
    }

    pub(super) fn pool(&self) -> &PgPool {
        &self.pool
    }
}

fn strings_value(values: &[String]) -> serde_json::Value {
    serde_json::to_value(values).unwrap_or_else(|_| serde_json::json!([]))
}

#[async_trait::async_trait]
impl super::AgentIdentityStore for PostgresAgentIdentityStore {
    async fn create_blueprint(&self, b: &super::Blueprint) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth.agent_blueprints
                 (id, tenant_id, display_name, harness, default_skills, transport, grants, policy, skills_manifest, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(&b.id)
        .bind(&b.tenant_id)
        .bind(&b.display_name)
        .bind(&b.harness)
        .bind(strings_value(&b.default_skills))
        .bind(&b.transport)
        .bind(strings_value(&b.grants))
        .bind(&b.policy)
        .bind(
            serde_json::to_value(&b.skills_manifest)
                .unwrap_or_else(|_| serde_json::json!([])),
        )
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
             FROM auth.agent_blueprints WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.agent_blueprints select")?;
        Ok(row.map(map_blueprint_row_pg))
    }

    async fn list_blueprints(&self, tenant_id: &str) -> Result<Vec<super::Blueprint>> {
        let rows = sqlx::query(
            "SELECT id, tenant_id, display_name, harness, default_skills, transport, grants, policy, skills_manifest, created_at, updated_at
             FROM auth.agent_blueprints WHERE tenant_id = $1 ORDER BY created_at",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.agent_blueprints list")?;
        Ok(rows.into_iter().map(map_blueprint_row_pg).collect())
    }

    async fn create_instance(&self, inst: &super::AgentInstance) -> Result<()> {
        super::postgres_lifecycle::insert_instance(&self.pool, inst, None)
            .await
            .map(drop)
    }

    async fn create_instance_at_epoch(
        &self,
        inst: &super::AgentInstance,
        epoch: i64,
    ) -> Result<bool> {
        super::postgres_lifecycle::insert_instance(&self.pool, inst, Some(epoch)).await
    }

    async fn get_instance(
        &self,
        tenant_id: &str,
        id: &str,
    ) -> Result<Option<super::AgentInstance>> {
        let row = sqlx::query(
            "SELECT id, blueprint_id, tenant_id, slug, display_name, did, public_key, status, card_signature, card_statement, custody, enrolled_by, created_at
             FROM auth.agent_instances WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.agent_instances select")?;
        Ok(row.map(map_instance_row_pg))
    }

    async fn get_instance_by_did(&self, did: &str) -> Result<Option<super::AgentInstance>> {
        let row = sqlx::query(
            "SELECT id, blueprint_id, tenant_id, slug, display_name, did, public_key, status, card_signature, card_statement, custody, enrolled_by, created_at
             FROM auth.agent_instances WHERE did = $1",
        )
        .bind(did)
        .fetch_optional(&self.pool)
        .await
        .context("auth.agent_instances select by did")?;
        Ok(row.map(map_instance_row_pg))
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
        let res = sqlx::query(
            "UPDATE auth.agent_instances
             SET public_key = COALESCE($1, public_key), status = COALESCE($2, status),
                 card_signature = CASE WHEN $1::text IS NULL THEN card_signature ELSE NULL END,
                 card_statement = CASE WHEN $1::text IS NULL THEN card_statement ELSE NULL END,
                 enrolled_by = CASE WHEN $1::text IS NULL THEN enrolled_by ELSE $5 END
             WHERE tenant_id = $3 AND id = $4 AND status <> 'removed' AND ($1::text IS NULL OR custody = 'client')
               AND ($5::text IS NULL
                    OR (SELECT auth_epoch FROM auth.users WHERE id = $5 FOR SHARE) = $6)",
        )
        .bind(public_key)
        .bind(status)
        .bind(tenant_id)
        .bind(id)
        .bind(adder.map(|(user, _)| user))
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
            super::postgres_lifecycle::replace_all_keys(
                &mut tx,
                tenant_id,
                id,
                key,
                adder.map(|(user, _)| user),
                now,
            )
            .await?;
        }
        super::postgres_lifecycle::void_codes_in(&mut tx, id, now).await?;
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
             FROM auth.agent_instances WHERE tenant_id = $1 AND slug = $2",
        )
        .bind(tenant_id)
        .bind(slug)
        .fetch_optional(&self.pool)
        .await
        .context("auth.agent_instances select by slug")?;
        Ok(row.map(map_instance_row_pg))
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
                 WHERE tenant_id = $1 AND blueprint_id = $2 AND status <> 'removed' ORDER BY created_at",
            )
            .bind(tenant_id)
            .bind(bid)
            .fetch_all(&self.pool)
            .await
        } else {
            sqlx::query(
                "SELECT id, blueprint_id, tenant_id, slug, display_name, did, public_key, status, card_signature, card_statement, custody, enrolled_by, created_at
                 FROM auth.agent_instances
                 WHERE tenant_id = $1 AND status <> 'removed' ORDER BY created_at",
            )
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await
        }
        .context("auth.agent_instances list")?;
        Ok(rows.into_iter().map(map_instance_row_pg).collect())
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
             SET card_signature = $1, card_statement = $2
             WHERE tenant_id = $3 AND id = $4",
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
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(&s.id)
        .bind(&s.subscriber_tenant_id)
        .bind(&s.service_tenant_id)
        .bind(&s.service_slug)
        .bind(&s.service_did)
        .bind(&s.plan)
        .bind(&s.limits)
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
             FROM auth.subscriptions WHERE subscriber_tenant_id = $1 AND id = $2",
        )
        .bind(subscriber_tenant_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("auth.subscriptions get")?;
        Ok(row.map(map_subscription_row_pg))
    }

    async fn list_subscriptions(
        &self,
        subscriber_tenant_id: &str,
    ) -> Result<Vec<super::Subscription>> {
        let rows = sqlx::query(
            "SELECT id, subscriber_tenant_id, service_tenant_id, service_slug, service_did, plan, limits, status, billing_ref, created_at, updated_at
             FROM auth.subscriptions WHERE subscriber_tenant_id = $1 ORDER BY created_at",
        )
        .bind(subscriber_tenant_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.subscriptions list")?;
        Ok(rows.into_iter().map(map_subscription_row_pg).collect())
    }

    async fn list_subscriptions_for_service(
        &self,
        service_did: &str,
        subscriber_tenant_id: Option<&str>,
    ) -> Result<Vec<super::Subscription>> {
        let rows = sqlx::query(
            "SELECT id, subscriber_tenant_id, service_tenant_id, service_slug, service_did, plan, limits, status, billing_ref, created_at, updated_at
             FROM auth.subscriptions
             WHERE service_did = $1 AND ($2::text IS NULL OR subscriber_tenant_id = $2)
             ORDER BY created_at",
        )
        .bind(service_did)
        .bind(subscriber_tenant_id)
        .fetch_all(&self.pool)
        .await
        .context("auth.subscriptions list for service")?;
        Ok(rows.into_iter().map(map_subscription_row_pg).collect())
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
             SET status = $1, updated_at = $2
             WHERE subscriber_tenant_id = $3 AND id = $4",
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

fn parse_strings_value(raw: serde_json::Value) -> Vec<String> {
    serde_json::from_value(raw).unwrap_or_default()
}

fn map_blueprint_row_pg(row: sqlx::postgres::PgRow) -> super::Blueprint {
    super::Blueprint {
        id: row.get("id"),
        tenant_id: row.get("tenant_id"),
        display_name: row.get("display_name"),
        harness: row.get("harness"),
        default_skills: parse_strings_value(row.get("default_skills")),
        transport: row.get("transport"),
        grants: parse_strings_value(row.get("grants")),
        policy: row.get("policy"),
        skills_manifest: serde_json::from_value(row.get("skills_manifest")).unwrap_or_default(),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

fn map_instance_row_pg(row: sqlx::postgres::PgRow) -> super::AgentInstance {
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

fn map_subscription_row_pg(row: sqlx::postgres::PgRow) -> super::Subscription {
    super::Subscription {
        id: row.get("id"),
        subscriber_tenant_id: row.get("subscriber_tenant_id"),
        service_tenant_id: row.get("service_tenant_id"),
        service_slug: row.get("service_slug"),
        service_did: row.get("service_did"),
        plan: row.get("plan"),
        limits: row.get("limits"),
        status: row.get("status"),
        billing_ref: row.get("billing_ref"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}
