//! Agent runtime state, verification keys, re-enrol codes and the identity
//! audit trail. The DID itself lives on `auth.agent_instances` and never
//! changes; everything here can.

use serde::{Deserialize, Serialize};

pub const KEY_ACTIVE: &str = "active";
pub const KEY_REVOKED: &str = "revoked";
/// Fragment the DID document has always published for an instance's
/// original key.
pub const INITIAL_KEY_ID: &str = "key-1";

/// One model provider the agent's runtime calls. Descriptive only: it
/// carries no credential and grants nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelBackend {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub primary: bool,
}

/// A private address of a service agent. Never published in the card or
/// DID document; returned only to the owner, the agent itself and
/// entitled callers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceEndpoint {
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
}

/// Mutable per-instance profile. An instance without a row, or with a
/// `None` runtime or transport, inherits the blueprint's harness and
/// transport.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub instance_id: String,
    pub tenant_id: String,
    pub runtime: Option<String>,
    pub transport: Option<String>,
    pub description: Option<String>,
    /// `agent` or `service`; `None` reads as `agent`.
    pub kind: Option<String>,
    pub model_backends: Vec<ModelBackend>,
    pub service_endpoints: Vec<ServiceEndpoint>,
    pub updated_at: f64,
}

/// A validated partial profile change. `None` leaves a column as it is;
/// `description: Some(None)` clears it. Applied column by column, so two
/// concurrent updates of different fields both land.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfileUpdate {
    pub runtime: Option<String>,
    pub transport: Option<String>,
    pub description: Option<Option<String>>,
    pub kind: Option<String>,
    pub model_backends: Option<Vec<ModelBackend>>,
    pub service_endpoints: Option<Vec<ServiceEndpoint>>,
}

impl ProfileUpdate {
    /// The profile this update would produce, for audit and no-op checks.
    pub fn applied_to(&self, mut profile: AgentProfile) -> AgentProfile {
        if let Some(v) = &self.runtime {
            profile.runtime = Some(v.clone());
        }
        if let Some(v) = &self.transport {
            profile.transport = Some(v.clone());
        }
        if let Some(v) = &self.description {
            profile.description = v.clone();
        }
        if let Some(v) = &self.kind {
            profile.kind = Some(v.clone());
        }
        if let Some(v) = &self.model_backends {
            profile.model_backends = v.clone();
        }
        if let Some(v) = &self.service_endpoints {
            profile.service_endpoints = v.clone();
        }
        profile
    }
}

/// Which page of the audit trail to read.
#[derive(Clone, Debug, Default)]
pub struct EventQuery {
    pub limit: i64,
    /// Only events older than the event with this id.
    pub before: Option<String>,
    /// Only events with this name.
    pub event: Option<String>,
}

/// An Ed25519 verification method of an agent DID (`<did>#<key_id>`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentKey {
    pub instance_id: String,
    pub key_id: String,
    pub tenant_id: String,
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    pub status: String,
    pub created_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<f64>,
}

impl AgentKey {
    pub fn is_active(&self) -> bool {
        self.status == KEY_ACTIVE
    }
}

/// An owner-issued one-time code; only its SHA-256 is stored.
#[derive(Clone, Debug, PartialEq)]
pub struct ReenrolCode {
    pub code_hash: String,
    pub instance_id: String,
    pub tenant_id: String,
    pub runtime: Option<String>,
    pub keep_existing_keys: bool,
    pub created_at: f64,
    pub expires_at: f64,
    pub used_at: Option<f64>,
}

/// Which keys a key change revokes.
#[derive(Clone, Debug, PartialEq)]
pub enum RevokeKeys {
    /// Exactly this key, which must still be active.
    One(String),
    /// Every key that is active at the time of the change.
    AllActive,
    None,
}

/// One atomic key change: optionally consume a re-enrol code, revoke
/// keys, add `new_key`, refresh the instance's mirrored public key and
/// drop its stale card signature.
#[derive(Clone, Debug)]
pub struct KeyChange {
    pub tenant_id: String,
    pub instance_id: String,
    pub revoke: RevokeKeys,
    pub new_key: AgentKey,
    /// `(code_hash, now)`: the code must be unused, unexpired and belong
    /// to this instance.
    pub consume_code: Option<(String, f64)>,
    pub max_active: usize,
    pub now: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyChangeOutcome {
    Applied,
    /// The key named by [`RevokeKeys::One`] is missing or not active.
    KeyNotActive,
    /// The code is unknown, used, expired or for another instance.
    CodeRejected,
    TooManyKeys,
    /// The instance is missing, not active, or in another tenant.
    InstanceNotActive,
    /// The engine holds the instance's key; it takes no client key.
    EngineCustody,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentEvent {
    pub id: String,
    pub tenant_id: String,
    pub instance_id: String,
    pub did: String,
    pub event: String,
    pub actor: String,
    pub detail: serde_json::Value,
    pub created_at: f64,
}

#[async_trait::async_trait]
pub trait AgentLifecycleStore: Send + Sync + 'static {
    async fn get_profile(&self, instance_id: &str) -> anyhow::Result<Option<AgentProfile>>;
    async fn list_profiles(&self, tenant_id: &str) -> anyhow::Result<Vec<AgentProfile>>;
    async fn patch_profile(
        &self,
        instance_id: &str,
        tenant_id: &str,
        update: &ProfileUpdate,
        now: f64,
    ) -> anyhow::Result<()>;
    async fn list_keys(&self, instance_id: &str) -> anyhow::Result<Vec<AgentKey>>;
    async fn list_tenant_keys(&self, tenant_id: &str) -> anyhow::Result<Vec<AgentKey>>;
    async fn apply_key_change(&self, change: &KeyChange) -> anyhow::Result<KeyChangeOutcome>;
    /// Revoke one active key, tenant-scoped. False when nothing matched.
    async fn revoke_key(
        &self,
        tenant_id: &str,
        instance_id: &str,
        key_id: &str,
        now: f64,
    ) -> anyhow::Result<bool>;
    /// Store a new code and void the instance's earlier unused codes.
    async fn create_reenrol_code(&self, code: &ReenrolCode) -> anyhow::Result<()>;
    /// Void every unused code of the instance; returns how many.
    async fn void_reenrol_codes(
        &self,
        tenant_id: &str,
        instance_id: &str,
        now: f64,
    ) -> anyhow::Result<u64>;
    /// Whether `subscriber_tenant_id` holds an active subscription to the
    /// service that its owner approved.
    async fn subscription_approved(
        &self,
        service_did: &str,
        subscriber_tenant_id: &str,
    ) -> anyhow::Result<bool>;
    /// Set the owner's approval on one subscription to a service of
    /// `service_tenant_id`. False when nothing matched.
    async fn set_subscription_approval(
        &self,
        service_tenant_id: &str,
        subscription_id: &str,
        approved: bool,
        now: f64,
    ) -> anyhow::Result<bool>;
    async fn get_reenrol_code(&self, code_hash: &str) -> anyhow::Result<Option<ReenrolCode>>;
    async fn record_event(&self, event: &AgentEvent) -> anyhow::Result<()>;
    /// Move a client-custodied agent of `event.tenant_id` to engine
    /// custody in one transaction: every key is revoked, unused re-enrol
    /// codes are voided and `event` is recorded. False, with nothing
    /// changed, when the instance is missing, not active, already
    /// engine-custodied or a service.
    async fn transfer_to_engine_custody(&self, event: &AgentEvent) -> anyhow::Result<bool>;
    async fn list_events(
        &self,
        tenant_id: &str,
        instance_id: &str,
        query: &EventQuery,
    ) -> anyhow::Result<Vec<AgentEvent>>;
}

/// Fresh fragment for a new key: `key-` plus 10 lowercase base32 chars.
pub fn mint_key_id() -> String {
    use rand::RngCore;
    let mut buf = [0u8; 8];
    rand::rng().fill_bytes(&mut buf);
    let tail = data_encoding::BASE32_NOPAD
        .encode(&buf)
        .to_ascii_lowercase();
    format!("key-{}", &tail[..10])
}

/// Kind and key id of an identity event as the tenant audit feed shows it.
pub(crate) fn audit_shape(e: &AgentEvent) -> (&'static str, Option<String>) {
    let kind = if e.event.starts_with("key.") || e.event.starts_with("reenrol_code.") {
        "key"
    } else {
        "agent"
    };
    let key_id = e
        .detail
        .get("key_id")
        .or_else(|| e.detail.get("new_key_id"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    (kind, key_id)
}
