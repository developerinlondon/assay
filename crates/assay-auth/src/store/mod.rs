//! Storage traits + concrete backends for the auth crate.
//!
//! The traits ([`UserStore`], [`SessionStore`]) are object-safe so
//! [`crate::ctx::AuthCtx`] can hold `Arc<dyn UserStore>`. Backend
//! implementations live behind their respective Cargo features —
//! `backend-postgres` and `backend-sqlite` — so a slim downstream
//! build (`--no-default-features --features auth-jwt`) compiles
//! without sqlx.
//!
//! All concrete impls assume the auth schema/attached database has
//! already been migrated by [`crate::schema`]. Engine boot runs the
//! migration before constructing the stores.

/// A new user's founder row in its own tenant, inside the user insert.
macro_rules! insert_founder {
    ($tx:expr, $user:expr, $conv:expr) => {
        sqlx::query(&$conv(
            "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
             VALUES (?, ?, 'owner', ?, ?)",
        ))
        .bind(&$user.id)
        .bind(&$user.id)
        .bind($user.created_at)
        .bind($user.created_at)
        .execute(&mut *$tx)
        .await
        .context("auth.tenant_members insert founder")?
    };
}

/// The rows of a deleted user's own tenant that name no agent.
macro_rules! delete_founder_tenant {
    ($tx:expr, $id:expr, $conv:expr) => {
        sqlx::query(&$conv(
            "DELETE FROM auth.agent_blueprints WHERE tenant_id = ?",
        ))
        .bind($id)
        .execute(&mut *$tx)
        .await
        .context("auth.users delete tenant")?;
        sqlx::query(&$conv(
            "DELETE FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?",
        ))
        .bind($id)
        .bind($id)
        .execute(&mut *$tx)
        .await
        .context("auth.users delete tenant")?;
    };
}

pub mod lifecycle;
pub mod types;

#[cfg(feature = "backend-postgres")]
pub mod postgres;
#[cfg(feature = "backend-postgres")]
mod postgres_lifecycle;
#[cfg(feature = "backend-sqlite")]
pub mod sqlite;
#[cfg(feature = "backend-sqlite")]
mod sqlite_lifecycle;

pub use lifecycle::{
    AgentEvent, AgentKey, AgentLifecycleStore, AgentProfile, ModelBackend, STATUS_REMOVED,
    ServiceEndpoint,
};
pub mod claim;
pub(crate) mod epoch;
pub use claim::ClaimOutcome;
pub use types::*;

/// Rewrite `?` placeholders to Postgres `$n`, so one SQL body serves both
/// backends.
#[cfg(feature = "backend-postgres")]
pub(crate) fn numbered(sql: &str) -> String {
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

#[cfg(feature = "backend-postgres")]
pub use postgres::{PostgresAgentIdentityStore, PostgresSessionStore, PostgresUserStore};
#[cfg(feature = "backend-sqlite")]
pub use sqlite::{SqliteAgentIdentityStore, SqliteSessionStore, SqliteUserStore};

/// CRUD over `auth.users`, `auth.user_upstream`, `auth.passkeys`.
///
/// Methods that touch passwords go through this trait too — the
/// password module hashes the plaintext, then asks the store to
/// persist the resulting hash.
#[async_trait::async_trait]
pub trait UserStore: Send + Sync + 'static {
    async fn create_user(&self, user: &User) -> anyhow::Result<()>;
    async fn get_user_by_id(&self, id: &str) -> anyhow::Result<Option<User>>;
    async fn get_user_by_email(&self, email: &str) -> anyhow::Result<Option<User>>;
    async fn update_user(&self, user: &User) -> anyhow::Result<()>;

    /// Admin: paginated user list. `limit` is clamped by the impl;
    /// `offset` may be 0. `search` is an optional case-insensitive
    /// substring match on `email` (or `display_name` when email is
    /// NULL). Returns rows sorted by `created_at DESC`.
    async fn list_users(
        &self,
        limit: i64,
        offset: i64,
        search: Option<&str>,
    ) -> anyhow::Result<Vec<User>>;

    /// Admin: total user count (after applying `search` if provided).
    /// Used by the dashboard's pagination + the Lua wrapper.
    async fn count_users(&self, search: Option<&str>) -> anyhow::Result<i64>;

    /// Admin: hard-delete a user row + cascade dependents. Returns
    /// `Ok(true)` iff a row was removed. The schema's
    /// `ON DELETE CASCADE` foreign keys handle the dependents
    /// (`auth.passkeys`, `auth.sessions`, `auth.user_upstream`).
    async fn delete_user(&self, id: &str) -> anyhow::Result<bool>;
    /// Display name of a tenant (Org); `None` until one is set.
    async fn get_tenant_name(&self, tenant_id: &str) -> anyhow::Result<Option<String>>;
    async fn set_tenant_name(&self, tenant_id: &str, name: &str) -> anyhow::Result<()>;

    // Password credentials — stored as Argon2id PHC strings on `auth.users`.
    async fn set_password_hash(&self, user_id: &str, hash: &str) -> anyhow::Result<()>;
    async fn get_password_hash(&self, user_id: &str) -> anyhow::Result<Option<String>>;
    /// Take over an account whose email is unverified: in one transaction,
    /// refuse if it owns anything beyond its sign-in credentials, otherwise
    /// revoke every way into it and mark its email verified.
    async fn claim_unverified_account(
        &self,
        user_id: &str,
        now: f64,
    ) -> anyhow::Result<claim::ClaimOutcome> {
        let _ = (user_id, now);
        anyhow::bail!("this user store cannot claim accounts")
    }

    /// The account's `auth_epoch`, `None` when there is no such account. A
    /// login reads it before checking credentials and hands it to
    /// [`SessionStore::create_if_epoch`].
    async fn auth_epoch(&self, user_id: &str) -> anyhow::Result<Option<i64>> {
        let _ = user_id;
        anyhow::bail!("this user store has no auth epoch")
    }

    /// [`Self::set_password_hash`] while the account's `auth_epoch` is still
    /// `epoch`; `Ok(false)` when it moved (the account was taken over).
    async fn set_password_hash_at_epoch(
        &self,
        user_id: &str,
        hash: &str,
        epoch: i64,
    ) -> anyhow::Result<bool> {
        let _ = (user_id, hash, epoch);
        anyhow::bail!("this user store has no auth epoch")
    }

    /// [`Self::add_passkey`] while the account's `auth_epoch` is still `epoch`.
    async fn add_passkey_at_epoch(
        &self,
        user_id: &str,
        cred: &PasskeyCred,
        epoch: i64,
    ) -> anyhow::Result<bool> {
        let _ = (user_id, cred, epoch);
        anyhow::bail!("this user store has no auth epoch")
    }

    // Passkey credentials — `auth.passkeys`.
    async fn list_passkeys(&self, user_id: &str) -> anyhow::Result<Vec<PasskeyCred>>;
    async fn add_passkey(&self, user_id: &str, cred: &PasskeyCred) -> anyhow::Result<()>;
    async fn remove_passkey(&self, credential_id: &[u8]) -> anyhow::Result<bool>;

    /// Fetch a single stored credential by its raw credential id, plus
    /// the `user_id` that owns it. Returns `Ok(None)` when no row
    /// matches. The authentication ceremony uses this to resolve the
    /// owning user from the credential the authenticator asserted —
    /// server-side, never trusting a client-supplied identity.
    async fn get_passkey(
        &self,
        credential_id: &[u8],
    ) -> anyhow::Result<Option<(String, PasskeyCred)>>;

    /// Persist the post-authentication sign-count bump (and the refreshed
    /// serialised blob, which carries the same counter + any backup-state
    /// changes) for the credential. Keyed on `credential_id`. Returns
    /// `Ok(true)` iff a row was updated.
    async fn update_passkey_counter(
        &self,
        credential_id: &[u8],
        sign_count: u32,
        passkey_json: &str,
    ) -> anyhow::Result<bool>;

    // Federated upstream links — `auth.user_upstream`.
    async fn link_upstream(
        &self,
        user_id: &str,
        provider: &str,
        subject: &str,
    ) -> anyhow::Result<()>;
    async fn get_user_by_upstream(
        &self,
        provider: &str,
        subject: &str,
    ) -> anyhow::Result<Option<User>>;

    /// Admin: list every (provider, subject) link for a user. Used by
    /// the dashboard's user-detail pane to show federated identities.
    async fn list_upstream_for_user(&self, user_id: &str) -> anyhow::Result<Vec<(String, String)>>;

    // Sign-up invites — `auth.signup_invites`. Codes are stored hashed
    // (SHA-256 hex); redemption is atomic and single-use.
    async fn create_signup_invite(&self, invite: &SignupInvite) -> anyhow::Result<()>;
    /// Atomically redeem an invite for `user_id` at `now` (epoch secs).
    /// Returns `Ok(true)` iff the invite existed, was unused, and was
    /// unexpired — and is now marked used by `user_id`.
    async fn redeem_signup_invite(
        &self,
        code_hash: &str,
        user_id: &str,
        now: f64,
    ) -> anyhow::Result<bool>;
    /// Admin: every invite, newest first.
    async fn list_signup_invites(&self) -> anyhow::Result<Vec<SignupInvite>>;
    /// Insert a tenant-minted invite only while the tenant holds fewer than
    /// `limit` live codes (unused and unexpired, or used; revoked and lapsed
    /// codes free their slot). `Ok(false)` when the quota is full.
    async fn create_signup_invite_within_quota(
        &self,
        invite: &SignupInvite,
        limit: i64,
    ) -> anyhow::Result<bool>;
    async fn get_signup_invite(&self, code_hash: &str) -> anyhow::Result<Option<SignupInvite>>;
    /// A tenant's own invites, newest first.
    async fn list_signup_invites_for_tenant(
        &self,
        tenant_id: &str,
    ) -> anyhow::Result<Vec<SignupInvite>>;
    /// Revoke a tenant's own unused, unrevoked invite.
    async fn revoke_signup_invite(
        &self,
        tenant_id: &str,
        code_hash: &str,
        now: f64,
    ) -> anyhow::Result<bool>;
    /// Record the address a tenant's own unused, unrevoked invite was mailed to.
    async fn mark_signup_invite_sent(
        &self,
        tenant_id: &str,
        code_hash: &str,
        email: &str,
    ) -> anyhow::Result<bool>;
}

/// CRUD over `auth.sessions`. The session manager
/// ([`crate::session::SessionManager`]) is the primary caller.
#[async_trait::async_trait]
pub trait SessionStore: Send + Sync + 'static {
    async fn create(&self, session: &Session) -> anyhow::Result<()>;
    /// Insert `session` only while its user's `auth_epoch` is still `epoch`.
    /// `Ok(false)` means the account was claimed or removed meanwhile.
    async fn create_if_epoch(&self, session: &Session, epoch: i64) -> anyhow::Result<bool> {
        let _ = (session, epoch);
        anyhow::bail!("this session store cannot check the auth epoch")
    }
    async fn get(&self, id: &str) -> anyhow::Result<Option<Session>>;
    async fn delete(&self, id: &str) -> anyhow::Result<bool>;
    async fn list_for_user(&self, user_id: &str) -> anyhow::Result<Vec<Session>>;
    async fn delete_for_user(&self, user_id: &str) -> anyhow::Result<u64>;
    /// Drop every session whose `expires_at <= now`. Returns the row
    /// count for visibility (logging / metrics).
    async fn purge_expired(&self, now: f64) -> anyhow::Result<u64>;

    /// Admin: paginated global session list. `user_filter` narrows to
    /// a single user when provided. Returns rows sorted by
    /// `created_at DESC`. Used by the dashboard's Sessions pane and
    /// the Lua wrapper.
    async fn list_all(
        &self,
        limit: i64,
        offset: i64,
        user_filter: Option<&str>,
    ) -> anyhow::Result<Vec<Session>>;

    /// Admin: total session count (optionally filtered by user).
    async fn count_all(&self, user_filter: Option<&str>) -> anyhow::Result<i64>;
}

/// Tenant-scoped blueprints and instances. Reads return `None` for
/// rows owned by someone else — no cross-tenant existence leak.
#[derive(Debug)]
pub enum ProfileReadError {
    Sealed,
    Backend(anyhow::Error),
}

/// Reads an instance's vault profile item for recovery bundles.
/// An `Ok(None)` means the instance has not synced a profile yet.
#[async_trait::async_trait]
pub trait RecoveryProfileReader: Send + Sync + 'static {
    async fn read_profile(
        &self,
        realm: &str,
        instance_id: &str,
    ) -> Result<Option<String>, ProfileReadError>;
}

#[async_trait::async_trait]
pub trait AgentIdentityStore: AgentLifecycleStore + Send + Sync + 'static {
    async fn create_blueprint(&self, blueprint: &Blueprint) -> anyhow::Result<()>;
    async fn get_blueprint(&self, tenant_id: &str, id: &str) -> anyhow::Result<Option<Blueprint>>;
    async fn list_blueprints(&self, tenant_id: &str) -> anyhow::Result<Vec<Blueprint>>;
    async fn create_instance(&self, instance: &AgentInstance) -> anyhow::Result<()>;
    /// [`Self::create_instance`] while the enroller's `auth_epoch` is still
    /// `epoch`; `Ok(false)` when a takeover moved it.
    async fn create_instance_at_epoch(
        &self,
        instance: &AgentInstance,
        epoch: i64,
    ) -> anyhow::Result<bool> {
        let _ = (instance, epoch);
        anyhow::bail!("this agent identity store has no auth epoch")
    }
    async fn get_instance(
        &self,
        tenant_id: &str,
        id: &str,
    ) -> anyhow::Result<Option<AgentInstance>>;
    /// Lookup by DID alone (the DID embeds tenant + slug, so it is
    /// globally unique). Used by the machine-token exchange, where
    /// the caller proves possession of the instance key and there is
    /// no tenant session to scope by.
    async fn get_instance_by_did(&self, did: &str) -> anyhow::Result<Option<AgentInstance>>;
    /// Lookup by (tenant, slug) for the public DID publisher. The
    /// slug is unique per tenant, so this resolves a DID document
    /// without any caller authentication.
    async fn get_instance_by_slug(
        &self,
        tenant_id: &str,
        slug: &str,
    ) -> anyhow::Result<Option<AgentInstance>>;
    /// Rotate the instance key and/or flip its status, tenant-scoped.
    /// `None` leaves that column unchanged. A new key, recorded as added by
    /// the `adder` user, revokes every active key in `auth.agent_keys`,
    /// becomes the only one and makes the adder the enroller. Returns false when no row matched (unknown id,
    /// another tenant's instance, a new key for an agent that is not
    /// client-custodied, or an adder whose `auth_epoch` is no longer the
    /// one given).
    async fn update_instance(
        &self,
        tenant_id: &str,
        id: &str,
        public_key: Option<&str>,
        status: Option<&str>,
        adder: Option<(&str, i64)>,
    ) -> anyhow::Result<bool>;
    async fn list_instances(
        &self,
        tenant_id: &str,
        blueprint_id: Option<&str>,
    ) -> anyhow::Result<Vec<AgentInstance>>;
    /// Store the instance-signed agent card statement and signature,
    /// tenant-scoped. Returns false when no row matched. Key rotation
    /// through `update_instance` clears both columns.
    async fn set_card_signature(
        &self,
        tenant_id: &str,
        id: &str,
        signature: &str,
        statement: &str,
    ) -> anyhow::Result<bool>;
    async fn create_subscription(&self, subscription: &Subscription) -> anyhow::Result<()>;
    async fn get_subscription(
        &self,
        subscriber_tenant_id: &str,
        id: &str,
    ) -> anyhow::Result<Option<Subscription>>;
    async fn list_subscriptions(
        &self,
        subscriber_tenant_id: &str,
    ) -> anyhow::Result<Vec<Subscription>>;
    async fn list_subscriptions_for_service(
        &self,
        service_did: &str,
        subscriber_tenant_id: Option<&str>,
    ) -> anyhow::Result<Vec<Subscription>>;
    async fn set_subscription_status(
        &self,
        subscriber_tenant_id: &str,
        id: &str,
        status: &str,
        updated_at: f64,
    ) -> anyhow::Result<bool>;
}
