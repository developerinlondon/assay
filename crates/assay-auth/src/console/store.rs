//! Persistence for the tenant console: groups, pending grant requests,
//! personal access tokens, the tenant audit feed, agent last-seen and
//! passkey names. Every read and write is keyed by the tenant or user it
//! belongs to, so a handler cannot reach another tenant's rows by id alone.

use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Group {
    pub id: String,
    pub tenant_id: String,
    pub slug: String,
    pub name: String,
    pub created_at: f64,
    pub updated_at: f64,
}

pub const REQUEST_PENDING: &str = "pending";
pub const REQUEST_APPROVED: &str = "approved";
pub const REQUEST_DENIED: &str = "denied";

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GrantRequest {
    pub id: String,
    pub tenant_id: String,
    pub object: String,
    pub relation: String,
    pub subject: String,
    pub status: String,
    pub requested_by: String,
    pub reason: Option<String>,
    pub created_at: f64,
    pub decided_at: Option<f64>,
    pub decided_by: Option<String>,
}

/// A personal access token row. The plaintext is never stored; `prefix` is
/// the first characters shown back so an owner can tell tokens apart.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PersonalToken {
    pub id: String,
    pub user_id: String,
    /// The one tenant the token acts in.
    pub tenant_id: String,
    pub name: String,
    #[serde(skip)]
    pub token_hash: String,
    pub prefix: String,
    pub scopes: Vec<String>,
    pub created_at: f64,
    pub expires_at: f64,
    pub last_used_at: Option<f64>,
    pub revoked_at: Option<f64>,
}

impl PersonalToken {
    pub fn is_live(&self, now: f64) -> bool {
        self.revoked_at.is_none() && self.expires_at > now
    }
}

pub const OUTCOME_OK: &str = "ok";
pub const OUTCOME_DENIED: &str = "denied";
/// Parked for a human decision, e.g. a message waiting for approval.
pub const OUTCOME_HELD: &str = "held";
pub const SOURCES: [&str; 6] = ["console", "mcp", "a2a", "rest", "system", "admin"];

/// One tenant audit event. Denials that repeat inside a window collapse into
/// one row whose `count` grows and whose `last_at` moves.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AuditRecord {
    pub id: String,
    pub tenant_id: String,
    pub created_at: f64,
    pub last_at: f64,
    pub kind: String,
    pub action: String,
    pub outcome: String,
    pub actor: String,
    pub agent_did: Option<String>,
    pub key_id: Option<String>,
    pub subject: Option<String>,
    pub detail: Value,
    pub count: i64,
    #[serde(skip)]
    pub dedupe_key: Option<String>,
    /// Which surface the event came through; one of [`SOURCES`].
    pub source: String,
    /// Position in the tenant chain; `None` for rows written before it.
    pub seq: Option<i64>,
    pub prev_hash: Option<String>,
    pub hash: Option<String>,
    /// Who acted on whose behalf, outermost first:
    /// `[{"sub": did, "via": "biscuit" | "token_exchange"}]`.
    pub delegation: Option<Value>,
    #[serde(flatten)]
    pub commit: Commitments,
}

/// Salted commitments the chain hashes in place of `actor`, `subject` and
/// `delegation`, so erasing a value (and its salt) leaves the row verifiable.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Commitments {
    #[serde(skip)]
    pub actor_salt: Option<String>,
    #[serde(skip)]
    pub actor_digest: Option<String>,
    #[serde(skip)]
    pub subject_salt: Option<String>,
    #[serde(skip)]
    pub subject_digest: Option<String>,
    #[serde(skip)]
    pub delegation_salt: Option<String>,
    #[serde(skip)]
    pub delegation_digest: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub redacted: bool,
}

#[derive(Clone, Debug, Default)]
pub struct AuditQuery {
    pub kind: Option<String>,
    pub agent_did: Option<String>,
    pub outcome: Option<String>,
    pub since: Option<f64>,
    /// Keyset cursor: rows strictly older than `(created_at, id)`.
    pub before: Option<(f64, String)>,
    /// Account rows (sessions, passkeys, tokens, preferences) are shown
    /// only to the user who acted.
    pub viewer: Option<String>,
    pub source: Option<String>,
    /// Substring of actor, action, subject or agent DID.
    pub search: Option<String>,
    pub limit: i64,
}

/// How and from what a session signed in. Device and browser are coarse
/// labels parsed from the user agent; the agent string is not kept.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SessionMeta {
    pub session_id: String,
    pub user_id: String,
    pub method: String,
    pub device: Option<String>,
    pub browser: Option<String>,
    pub created_at: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LastSeen {
    pub instance_id: String,
    pub last_seen_at: f64,
    pub key_id: Option<String>,
}

#[async_trait::async_trait]
pub trait ConsoleStore:
    super::tenancy_store::TenancyStore
    + super::audit_store::AuditChain
    + super::account::AccountStore
    + Send
    + Sync
    + 'static
{
    /// `false` when the tenant already has a group with that slug.
    async fn create_group(&self, group: &Group) -> anyhow::Result<bool>;
    async fn list_groups(&self, tenant_id: &str) -> anyhow::Result<Vec<Group>>;
    async fn get_group(&self, tenant_id: &str, slug: &str) -> anyhow::Result<Option<Group>>;
    async fn rename_group(
        &self,
        tenant_id: &str,
        slug: &str,
        name: &str,
        now: f64,
    ) -> anyhow::Result<bool>;
    async fn delete_group(&self, tenant_id: &str, slug: &str) -> anyhow::Result<bool>;

    async fn create_grant_request(&self, request: &GrantRequest) -> anyhow::Result<()>;
    /// `tenant` refuses grant requests from `blocked` (`true` blocks).
    async fn set_request_block(
        &self,
        tenant_id: &str,
        blocked: &str,
        block: bool,
        now: f64,
    ) -> anyhow::Result<()>;
    async fn request_blocked(&self, tenant_id: &str, from: &str) -> anyhow::Result<bool>;
    async fn list_grant_requests(
        &self,
        tenant_id: &str,
        status: Option<&str>,
    ) -> anyhow::Result<Vec<GrantRequest>>;
    async fn get_grant_request(
        &self,
        tenant_id: &str,
        id: &str,
    ) -> anyhow::Result<Option<GrantRequest>>;
    /// Move a pending request to `status`. `false` when it was not pending,
    /// so two owners deciding at once cannot both win.
    async fn decide_grant_request(
        &self,
        tenant_id: &str,
        id: &str,
        status: &str,
        decided_by: &str,
        now: f64,
    ) -> anyhow::Result<bool>;

    /// Put an approved request back to pending after its tuple write failed.
    async fn reopen_grant_request(&self, tenant_id: &str, id: &str) -> anyhow::Result<()>;

    /// Compare-and-set a subscription's status: `false` when it was not
    /// `from`, so a pause cannot resurrect a concurrent revoke.
    async fn transition_subscription(
        &self,
        subscriber_tenant_id: &str,
        id: &str,
        from: &str,
        to: &str,
        now: f64,
    ) -> anyhow::Result<bool>;

    async fn create_token(&self, token: &PersonalToken) -> anyhow::Result<()>;
    /// [`Self::create_token`] while the token owner's `auth_epoch` is still
    /// `epoch`; `Ok(false)` when a takeover moved it.
    async fn create_token_at_epoch(
        &self,
        token: &PersonalToken,
        epoch: i64,
    ) -> anyhow::Result<bool> {
        let _ = (token, epoch);
        anyhow::bail!("this console store has no auth epoch")
    }
    async fn list_tokens(&self, user_id: &str) -> anyhow::Result<Vec<PersonalToken>>;
    async fn token_by_hash(&self, token_hash: &str) -> anyhow::Result<Option<PersonalToken>>;
    async fn revoke_token(&self, user_id: &str, id: &str, now: f64) -> anyhow::Result<bool>;
    async fn touch_token(&self, id: &str, now: f64) -> anyhow::Result<()>;

    /// Newest first.
    async fn list_audit(
        &self,
        tenant_id: &str,
        query: &AuditQuery,
    ) -> anyhow::Result<Vec<AuditRecord>>;
    /// Sum of `count` over rows with `outcome` whose `last_at >= since`.
    async fn count_audit(&self, tenant_id: &str, outcome: &str, since: f64) -> anyhow::Result<i64>;
    /// Event counts (collapsed rows weighted by `count`) per kind, outcome
    /// and source under `query`'s filters, ignoring its cursor and limit.
    async fn audit_facets(
        &self,
        tenant_id: &str,
        query: &AuditQuery,
    ) -> anyhow::Result<Vec<(String, String, String, i64)>>;

    async fn touch_last_seen(
        &self,
        tenant_id: &str,
        instance_id: &str,
        key_id: Option<&str>,
        now: f64,
    ) -> anyhow::Result<()>;
    async fn last_seen(&self, tenant_id: &str) -> anyhow::Result<Vec<LastSeen>>;

    /// The permissions-console tables, when this store has them.
    fn perm(&self) -> Option<&dyn super::perm_store::PermStore> {
        None
    }

    /// The Org tables, when this store has them.
    fn orgs(&self) -> Option<&dyn super::orgs::OrgStore> {
        None
    }

    fn org_screens(&self) -> Option<&dyn super::orgs::screens::OrgScreensStore> {
        None
    }

    fn sign_in(&self) -> Option<&dyn super::signin::SignInStore> {
        None
    }

    async fn passkey_names(&self, user_id: &str) -> anyhow::Result<Vec<(Vec<u8>, String)>>;
    /// `(credential_id, last_used_at)` for the user's passkeys used at least once.
    async fn passkey_last_used(&self, user_id: &str) -> anyhow::Result<Vec<(Vec<u8>, f64)>>;
    async fn put_session_meta(&self, meta: &SessionMeta) -> anyhow::Result<()>;
    /// Sign-ins of one user, newest first.
    async fn session_meta(&self, user_id: &str) -> anyhow::Result<Vec<SessionMeta>>;
    /// Each member's newest sign-in in the tenant.
    async fn member_sign_ins(&self, tenant_id: &str) -> anyhow::Result<Vec<SessionMeta>>;
    async fn rename_passkey(
        &self,
        user_id: &str,
        credential_id: &[u8],
        name: &str,
    ) -> anyhow::Result<bool>;
    async fn delete_passkey(&self, user_id: &str, credential_id: &[u8]) -> anyhow::Result<bool>;
}
