//! Orgs: tenants that are rows in `auth.tenants` rather than a founder's
//! user id. Access in one comes from grants; `auth.tenant_members` lists
//! who belongs.

pub mod schema;
pub mod schema_v29;
pub mod schema_v35;
pub mod screens;
mod screens_sql;
mod sql;

use serde::Serialize;

pub use schema::org_did;

/// Prefix of a created Org's id; user ids start `usr_`, so an Org id never
/// names an account and the founder shortcut cannot reach it.
pub const ORG_PREFIX: &str = "org_";
pub const MAX_ORG_NAME_CHARS: usize = 100;
pub const MAX_TITLE_CHARS: usize = 60;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Org {
    pub tenant_id: String,
    pub name: String,
    pub did: String,
    pub created_at: f64,
}

#[async_trait::async_trait]
pub trait OrgStore: Send + Sync + 'static {
    async fn get_org(&self, tenant_id: &str) -> anyhow::Result<Option<Org>>;
    /// Insert the Org and its creator's owner row in one transaction.
    async fn create_org(&self, org: &Org, owner: &str) -> anyhow::Result<()>;
    /// Name a tenant, creating its row when it has none.
    async fn rename_org(&self, tenant_id: &str, name: &str, now: f64) -> anyhow::Result<()>;
    /// What the member does in the Org, e.g. "Tech Agent".
    async fn member_title(&self, tenant_id: &str, user_id: &str) -> anyhow::Result<Option<String>>;
    /// `false` when the user holds no role in the tenant.
    async fn set_member_title(
        &self,
        tenant_id: &str,
        user_id: &str,
        title: Option<&str>,
        now: f64,
    ) -> anyhow::Result<bool>;
}

/// A member's title, or none when the store keeps no Org tables.
pub(crate) async fn member_title(
    store: &dyn crate::console::store::ConsoleStore,
    tenant_id: &str,
    user_id: &str,
) -> anyhow::Result<Option<String>> {
    match store.orgs() {
        Some(orgs) => orgs.member_title(tenant_id, user_id).await,
        None => Ok(None),
    }
}
