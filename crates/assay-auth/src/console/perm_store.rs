//! Persistence for the permissions console: per-action grants, console-side
//! agent details, staged changes, and the filtered audit search.

use serde::Serialize;
use serde_json::Value;

use super::store::AuditRecord;

/// One allow entry for a service action. `subject` is an agent DID or a
/// group userset (`agentid_group:<tenant>/<slug>#member`). Grants only add:
/// the absence of a row is the denial.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ActionGrant {
    pub tenant_id: String,
    pub subject: String,
    pub service: String,
    pub action: String,
    pub scope: Option<String>,
    pub expires_at: Option<f64>,
    pub granted_by: String,
    pub granted_at: f64,
}

/// Console-side details the agent identity tables do not carry.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct AgentDetails {
    pub instance_id: String,
    pub tenant_id: String,
    pub display_name: Option<String>,
    pub role: Option<String>,
    pub catalog_id: Option<String>,
    pub tags: Vec<String>,
    pub runs_on: Option<String>,
    /// A `data:` URL for a PNG or SVG, at most 256 KB decoded.
    pub avatar: Option<String>,
    pub updated_at: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StagedChange {
    pub id: String,
    pub tenant_id: String,
    /// One row per target: staging the same target again replaces it.
    pub key: String,
    pub created_by: String,
    pub created_at: f64,
    pub change: Value,
}

#[derive(Clone, Debug, Default)]
pub struct AuditSearch {
    pub since: Option<f64>,
    pub until: Option<f64>,
    /// Matches the actor or agent DID, case-insensitive substring.
    pub actor: Option<String>,
    /// `human` (`user:` actors) or `agent`.
    pub actor_kind: Option<String>,
    /// Stored action names.
    pub actions: Vec<String>,
    pub outcome: Option<String>,
    /// Substring of the subject or detail.
    pub target: Option<String>,
    /// Substring of the id, actor, agent DID, subject or detail.
    pub text: Option<String>,
    /// Account rows are shown only to the user who acted.
    pub viewer: Option<String>,
}

#[async_trait::async_trait]
pub trait PermStore: Send + Sync {
    async fn put_action_grant(&self, grant: &ActionGrant) -> anyhow::Result<()>;
    async fn delete_action_grant(
        &self,
        tenant_id: &str,
        subject: &str,
        service: &str,
        action: &str,
    ) -> anyhow::Result<bool>;
    async fn list_action_grants(&self, tenant_id: &str) -> anyhow::Result<Vec<ActionGrant>>;

    async fn list_agent_details(&self, tenant_id: &str) -> anyhow::Result<Vec<AgentDetails>>;
    async fn put_agent_details(&self, details: &AgentDetails) -> anyhow::Result<()>;
    /// Write only the avatar and `updated_at`, leaving every other column as
    /// it is, so a concurrent edit of the rest is not overwritten.
    /// The write applies only if the row's `updated_at` is at most
    /// `not_after`; `false` means it did not.
    async fn set_agent_avatar(
        &self,
        tenant_id: &str,
        instance_id: &str,
        avatar: Option<&str>,
        updated_at: f64,
        not_after: f64,
    ) -> anyhow::Result<bool> {
        let _ = (tenant_id, instance_id, avatar, updated_at, not_after);
        Err(anyhow::anyhow!(
            "this permissions store does not support avatar writes"
        ))
    }

    /// `(subject, reports_to)` for every member of the tenant that has a manager.
    async fn list_reports_to(&self, tenant_id: &str) -> anyhow::Result<Vec<(String, String)>>;
    /// `None` clears the subject's manager.
    async fn set_reports_to(
        &self,
        tenant_id: &str,
        subject: &str,
        manager: Option<&str>,
    ) -> anyhow::Result<()>;
    /// Move everyone who reported to `from` to `to`, or to nobody when `to`
    /// is `None`, and drop `from`'s own row.
    async fn reparent_reports(
        &self,
        tenant_id: &str,
        from: &str,
        to: Option<&str>,
    ) -> anyhow::Result<()>;

    /// Insert, or replace the change already staged for `key`.
    async fn put_staged(&self, change: &StagedChange) -> anyhow::Result<()>;
    /// Oldest first.
    async fn list_staged(&self, tenant_id: &str) -> anyhow::Result<Vec<StagedChange>>;
    async fn delete_staged(&self, tenant_id: &str, id: &str) -> anyhow::Result<bool>;
    async fn clear_staged(&self, tenant_id: &str) -> anyhow::Result<u64>;

    /// Newest first: one page and the total matching rows.
    async fn search_audit(
        &self,
        tenant_id: &str,
        search: &AuditSearch,
        limit: i64,
        offset: i64,
    ) -> anyhow::Result<(Vec<AuditRecord>, i64)>;
    /// Stored action names with their row counts.
    async fn audit_action_counts(&self, tenant_id: &str) -> anyhow::Result<Vec<(String, i64)>>;
}
