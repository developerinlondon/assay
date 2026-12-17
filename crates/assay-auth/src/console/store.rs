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
    pub limit: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LastSeen {
    pub instance_id: String,
    pub last_seen_at: f64,
    pub key_id: Option<String>,
}

#[async_trait::async_trait]
pub trait ConsoleStore: super::tenancy_store::TenancyStore + Send + Sync + 'static {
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

    /// Append `record`. With `collapse_secs`, a row with the same tenant and
    /// `dedupe_key` whose `last_at` is inside the window is bumped instead.
    async fn append_audit(
        &self,
        record: &AuditRecord,
        collapse_secs: Option<f64>,
    ) -> anyhow::Result<()>;
    /// Newest first.
    async fn list_audit(
        &self,
        tenant_id: &str,
        query: &AuditQuery,
    ) -> anyhow::Result<Vec<AuditRecord>>;
    /// Sum of `count` over rows with `outcome` whose `last_at >= since`.
    async fn count_audit(&self, tenant_id: &str, outcome: &str, since: f64) -> anyhow::Result<i64>;

    async fn touch_last_seen(
        &self,
        tenant_id: &str,
        instance_id: &str,
        key_id: Option<&str>,
        now: f64,
    ) -> anyhow::Result<()>;
    async fn last_seen(&self, tenant_id: &str) -> anyhow::Result<Vec<LastSeen>>;

    async fn passkey_names(&self, user_id: &str) -> anyhow::Result<Vec<(Vec<u8>, String)>>;
    async fn rename_passkey(
        &self,
        user_id: &str,
        credential_id: &[u8],
        name: &str,
    ) -> anyhow::Result<bool>;
    async fn delete_passkey(&self, user_id: &str, credential_id: &[u8]) -> anyhow::Result<bool>;
}
