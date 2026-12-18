//! Persistence behind the Org screens: links between Orgs and inbound
//! policy, agent join codes and pending joins, the services directory and
//! the `memberOf` opt-in.

use crate::console::orgs::OrgStore;
use serde::Serialize;

use crate::console::tenancy_store::Invite;

/// One side of a link: what `peer_id`'s people may reach in `tenant_id`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OrgLink {
    pub tenant_id: String,
    pub peer_id: String,
    /// `agents`, `humans` or `both`: who in the peer may message.
    pub who: String,
    /// The agents or groups of `tenant_id` the peer may reach.
    pub reachable: Vec<String>,
    /// What `tenant_id` asks of the peer, in its own words.
    pub ask: String,
    pub created_by: String,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct JoinCode {
    pub id: String,
    pub tenant_id: String,
    #[serde(skip)]
    pub code_hash: String,
    pub created_by: String,
    pub created_at: f64,
    pub expires_at: f64,
    pub max_uses: i64,
    pub uses: i64,
    pub revoked_at: Option<f64>,
}

pub const JOIN_PENDING: &str = "pending";
pub const JOIN_APPROVED: &str = "approved";
pub const JOIN_REJECTED: &str = "rejected";
/// A pending join older than this can no longer be decided.
pub const PENDING_JOIN_TTL_SECS: f64 = 7.0 * 24.0 * 3600.0;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AgentJoin {
    pub id: String,
    pub tenant_id: String,
    pub code_id: String,
    pub display_name: String,
    pub public_key: String,
    pub runtime: Option<String>,
    pub asked_from: Option<String>,
    pub status: String,
    pub instance_id: Option<String>,
    pub did: Option<String>,
    pub decided_by: Option<String>,
    pub decided_at: Option<f64>,
    pub created_at: f64,
}

#[derive(Debug, PartialEq)]
pub enum Redeemed {
    /// Unknown, revoked, expired or used up.
    Invalid,
    /// The Org already has as many pending joins as it may.
    Full,
    Pending(Box<AgentJoin>),
}

/// An active agent whose owner marked it a service.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ServiceListing {
    pub tenant_id: String,
    pub instance_id: String,
    pub slug: String,
    pub did: String,
    pub display_name: String,
}

#[async_trait::async_trait]
pub trait OrgScreensStore: Send + Sync + 'static {
    async fn inbound_policy(&self, tenant_id: &str) -> anyhow::Result<Option<String>>;
    /// `false` when the tenant has no `auth.tenants` row.
    async fn set_inbound_policy(&self, tenant_id: &str, policy: &str) -> anyhow::Result<bool>;
    /// Rows either side of which is `tenant_id`.
    async fn links_touching(&self, tenant_id: &str) -> anyhow::Result<Vec<OrgLink>>;
    async fn put_link(&self, link: &OrgLink) -> anyhow::Result<()>;
    /// Remove both sides of the link; the number of rows removed.
    async fn delete_link(&self, tenant_id: &str, peer_id: &str) -> anyhow::Result<u64>;
    /// In one transaction: drop both sides of every link, revoke the join
    /// codes, reject pending joins and remove the `auth.tenants` row.
    async fn purge_org(&self, tenant_id: &str, now: f64) -> anyhow::Result<()>;
    /// Tenants `tenant_id` blocks, with when.
    async fn list_blocks(&self, tenant_id: &str) -> anyhow::Result<Vec<(String, f64)>>;

    async fn invite_by_hash(&self, code_hash: &str) -> anyhow::Result<Option<Invite>>;

    async fn create_join_code(&self, code: &JoinCode) -> anyhow::Result<()>;
    async fn list_join_codes(&self, tenant_id: &str) -> anyhow::Result<Vec<JoinCode>>;
    async fn revoke_join_code(&self, tenant_id: &str, id: &str, now: f64) -> anyhow::Result<bool>;
    async fn join_code_by_hash(&self, code_hash: &str) -> anyhow::Result<Option<JoinCode>>;
    /// Spend one use of a live code and file `join` (whose tenant and code
    /// are taken from the code) as pending, in one transaction.
    async fn redeem_join_code(
        &self,
        code_hash: &str,
        join: AgentJoin,
        max_pending: i64,
        now: f64,
    ) -> anyhow::Result<Redeemed>;
    async fn list_joins(&self, tenant_id: &str) -> anyhow::Result<Vec<AgentJoin>>;
    async fn get_join(&self, id: &str) -> anyhow::Result<Option<AgentJoin>>;
    /// Move a pending join of `tenant_id` to `status`; `false` when it is
    /// not pending (decided already, or not this tenant's).
    async fn decide_join(
        &self,
        tenant_id: &str,
        id: &str,
        status: &str,
        decided_by: &str,
        now: f64,
    ) -> anyhow::Result<bool>;
    /// Record the agent an approved join became, or with `None` put a join
    /// whose agent could not be created back to pending.
    async fn settle_join(&self, id: &str, agent: Option<(&str, &str)>) -> anyhow::Result<()>;

    async fn service_directory(&self) -> anyhow::Result<Vec<ServiceListing>>;

    async fn member_of_published(&self, user_id: &str) -> anyhow::Result<bool>;
    async fn set_member_of_published(
        &self,
        user_id: &str,
        on: bool,
        now: f64,
    ) -> anyhow::Result<()>;
}

/// The DIDs of the Orgs `user_id` belongs to, when it publishes them.
/// The Org `id`, unless it is unknown or deleted.
pub async fn live_org(
    store: &dyn crate::console::store::ConsoleStore,
    id: &str,
) -> Option<super::Org> {
    let org = store.get_org(id).await.ok()??;
    match crate::console::tenancy::lifecycle_block(store, id).await {
        Ok(None) => Some(org),
        _ => None,
    }
}

pub async fn member_of(
    store: &dyn crate::console::store::ConsoleStore,
    user_id: &str,
) -> Option<Vec<String>> {
    if !store.member_of_published(user_id).await.ok()? {
        return None;
    }
    let mut dids = Vec::new();
    for m in store.memberships(user_id).await.ok()? {
        if m.tenant_id.starts_with(super::ORG_PREFIX)
            && matches!(
                crate::console::tenancy::effective_role(store, &m.tenant_id, user_id).await,
                Ok(Some(_))
            )
            && let Some(org) = live_org(store, &m.tenant_id).await
        {
            dids.push(org.did);
        }
    }
    Some(dids)
}
