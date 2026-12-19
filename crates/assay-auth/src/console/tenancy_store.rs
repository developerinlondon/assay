//! Persistence for tenant membership, invites, danger-zone confirmations,
//! tenant state, notification preferences and the messaging default.

use serde::Serialize;
use serde_json::Value;

use crate::authz::catalogue::role_policy;
use crate::authz::{Grant, scope_of};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Member {
    pub tenant_id: String,
    pub user_id: String,
    pub role: String,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Invite {
    pub id: String,
    pub tenant_id: String,
    #[serde(skip)]
    pub code_hash: String,
    pub role: String,
    pub created_by: String,
    pub created_at: f64,
    pub expires_at: f64,
    pub used_by: Option<String>,
    pub used_at: Option<f64>,
    pub revoked_at: Option<f64>,
    /// Only a user whose verified email matches may accept it.
    pub email: Option<String>,
}

/// A revoke refused because it would leave the Org with no owner.
#[derive(Debug, thiserror::Error)]
#[error("the Org must keep an owner")]
pub(crate) struct LastOwner;

#[derive(Clone, Debug, PartialEq)]
pub struct RoleChange {
    pub user_id: String,
    /// `None` removes the member.
    pub role: Option<String>,
}

/// One Org's link to an external service tenant: the service's DID and
/// the reference the service knows the Org by. Opaque to the engine;
/// one row per (Org, service DID) pair.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ServiceBinding {
    pub id: String,
    pub tenant_id: String,
    pub service_did: String,
    pub external_ref: String,
    pub created_at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Confirmation {
    pub token_hash: String,
    pub tenant_id: String,
    pub user_id: String,
    pub action: String,
    pub params: Value,
    pub created_at: f64,
    pub expires_at: f64,
}

pub const TENANT_PENDING_DELETION: &str = "pending_deletion";
pub const TENANT_PURGING: &str = "purging";
/// A `purging` claim this old belongs to a purger that died; the next
/// purge takes it over.
pub const STALE_PURGE_SECS: f64 = 600.0;
pub const TENANT_DELETED: &str = "deleted";

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TenantState {
    pub tenant_id: String,
    pub status: String,
    pub delete_after: Option<f64>,
    pub requested_by: String,
    pub updated_at: f64,
}

#[async_trait::async_trait]
pub trait TenancyStore: Send + Sync + 'static {
    async fn list_members(&self, tenant_id: &str) -> anyhow::Result<Vec<Member>>;
    async fn get_member(&self, tenant_id: &str, user_id: &str) -> anyhow::Result<Option<Member>>;
    /// Insert or change a member's role.
    async fn put_member(
        &self,
        tenant_id: &str,
        user_id: &str,
        role: &str,
        now: f64,
    ) -> anyhow::Result<()>;
    async fn delete_member(&self, tenant_id: &str, user_id: &str) -> anyhow::Result<bool>;
    /// Add a member from an accepted invite: insert when absent, or revive a
    /// removed (`none`) row. Never changes a live member's role, and never
    /// gives the founder a row unless it was removed, nor joins a principal
    /// already granted an Org-wide role. `false` when nothing changed.
    async fn join_member(
        &self,
        tenant_id: &str,
        user_id: &str,
        role: &str,
        now: f64,
    ) -> anyhow::Result<bool>;
    async fn memberships(&self, user_id: &str) -> anyhow::Result<Vec<Member>>;
    /// Apply role changes (`None` removes the member; for the founder it
    /// stores `none`) and count owners in one serialised transaction.
    /// Nothing changes, and the result is `false`, if a change names someone
    /// who is not a member or no owner would remain.
    async fn change_roles(
        &self,
        tenant_id: &str,
        changes: &[RoleChange],
        now: f64,
    ) -> anyhow::Result<bool>;

    async fn create_invite(&self, invite: &Invite) -> anyhow::Result<()>;
    /// [`Self::create_invite`] while the creator's `auth_epoch` is still `epoch`.
    async fn create_invite_at_epoch(&self, invite: &Invite, epoch: i64) -> anyhow::Result<bool> {
        let _ = (invite, epoch);
        anyhow::bail!("this console store has no auth epoch")
    }
    async fn list_invites(&self, tenant_id: &str) -> anyhow::Result<Vec<Invite>>;
    async fn revoke_invite(&self, tenant_id: &str, id: &str, now: f64) -> anyhow::Result<bool>;
    /// Claim an unused, unrevoked, unexpired invite for `user_id`. `None`
    /// when no such invite exists or another redemption won.
    async fn redeem_invite(
        &self,
        code_hash: &str,
        user_id: &str,
        verified_email: Option<&str>,
        now: f64,
    ) -> anyhow::Result<Option<Invite>>;

    async fn create_confirmation(&self, c: &Confirmation) -> anyhow::Result<()>;
    /// Use a confirmation once. It must match the tenant, the user and the
    /// action it was issued for, and be unexpired.
    async fn consume_confirmation(
        &self,
        token_hash: &str,
        tenant_id: &str,
        user_id: &str,
        action: &str,
        now: f64,
    ) -> anyhow::Result<Option<Confirmation>>;

    async fn tenant_state(&self, tenant_id: &str) -> anyhow::Result<Option<TenantState>>;
    async fn put_tenant_state(&self, state: &TenantState) -> anyhow::Result<()>;
    /// Remove the state row only while it still has `status`.
    async fn clear_tenant_state(&self, tenant_id: &str, status: &str) -> anyhow::Result<bool>;
    /// Tenants due for purging: `pending_deletion` past their grace period,
    /// and `purging` claims older than [`STALE_PURGE_SECS`].
    async fn due_deletions(&self, now: f64) -> anyhow::Result<Vec<TenantState>>;
    /// Claim a due tenant for purging (or take over a stale claim). `false`
    /// when it was cancelled, is not due, or a live purger holds it.
    async fn claim_deletion(&self, tenant_id: &str, now: f64) -> anyhow::Result<bool>;

    async fn notification_prefs(&self, user_id: &str) -> anyhow::Result<Option<Value>>;
    async fn put_notification_prefs(
        &self,
        user_id: &str,
        prefs: &Value,
        now: f64,
    ) -> anyhow::Result<()>;

    /// The Org's stored `agent_messaging_default`; `None` when never set.
    async fn messaging_default(&self, tenant_id: &str) -> anyhow::Result<Option<String>>;
    /// `None` removes the row, which reads as the built-in default.
    async fn put_messaging_default(
        &self,
        tenant_id: &str,
        value: Option<&str>,
        now: f64,
    ) -> anyhow::Result<()>;

    /// Every grant `principal` holds. Without a grants table each role row
    /// grants that role's bundle at its Org.
    async fn principal_grants(&self, principal: &str) -> anyhow::Result<Vec<Grant>> {
        Ok(row_grants(self.memberships(principal).await?))
    }
    /// Every grant at or under Org `org`, derived from role rows likewise.
    async fn org_grants(&self, org: &str) -> anyhow::Result<Vec<Grant>> {
        Ok(row_grants(self.list_members(org).await?))
    }
    /// Store `grant`; `false` when it was already held.
    async fn put_grant(&self, grant: &Grant, granted_by: &str, now: f64) -> anyhow::Result<bool> {
        let _ = (grant, granted_by, now);
        anyhow::bail!("this console store keeps no grants")
    }
    /// Revoke `grant`; `false` when it was not held.
    async fn delete_grant(&self, grant: &Grant) -> anyhow::Result<bool> {
        let _ = grant;
        anyhow::bail!("this console store keeps no grants")
    }

    /// The Org's revision fingerprint: changes whenever membership or
    /// grants in the Org change, so a service can cache role answers.
    async fn tenant_rev(&self, tenant_id: &str) -> anyhow::Result<i64> {
        let _ = tenant_id;
        anyhow::bail!("this console store has no tenant revision")
    }

    /// Bind an Org to a service's external reference. `false` when the
    /// (Org, service DID) pair is already bound.
    async fn create_service_binding(&self, binding: &ServiceBinding) -> anyhow::Result<bool> {
        let _ = binding;
        anyhow::bail!("this console store keeps no service bindings")
    }
    /// The Org's bindings, optionally only those for one service DID.
    async fn list_service_bindings(
        &self,
        tenant_id: &str,
        service_did: Option<&str>,
    ) -> anyhow::Result<Vec<ServiceBinding>> {
        let _ = (tenant_id, service_did);
        anyhow::bail!("this console store keeps no service bindings")
    }
    /// Remove one binding by id within the Org; `false` when absent.
    async fn delete_service_binding(&self, tenant_id: &str, id: &str) -> anyhow::Result<bool> {
        let _ = (tenant_id, id);
        Ok(false)
    }
    /// The binding for one service DID, whichever Org holds it: the
    /// service-side view of `create_service_binding`.
    async fn org_for_service(&self, service_did: &str) -> anyhow::Result<Option<ServiceBinding>> {
        let _ = service_did;
        Ok(None)
    }
}

fn row_grants(rows: Vec<Member>) -> Vec<Grant> {
    rows.into_iter()
        .filter_map(|m| {
            let role = crate::console::tenancy::Role::parse(&m.role)?;
            Some(Grant::new(
                &m.user_id,
                &m.tenant_id,
                &scope_of(&m.tenant_id, None),
                &role_policy(role),
            ))
        })
        .collect()
}
