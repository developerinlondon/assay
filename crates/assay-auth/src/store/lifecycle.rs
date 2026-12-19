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
    #[serde(default)]
    pub persona_public: PersonaPublic,
    /// Owner, the agent and approved subscribers only.
    #[serde(default, skip_serializing)]
    pub persona_private: PersonaPrivate,
    #[serde(default, skip)]
    pub icon: Option<AgentIcon>,
    pub updated_at: f64,
}

/// The persona published on the card (`https://neutronid.ai/ext/persona/v1`)
/// and in the directory.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaPublic {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pronouns: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<VoicePublic>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoicePublic {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaPrivate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<VoicePrivate>,
}

/// Provider settings for speaking as this agent. `cloned_voice_ref` is an
/// opaque provider reference, never audio.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoicePrivate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloned_voice_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pitch: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentIcon {
    pub content_type: String,
    pub bytes: Vec<u8>,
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
    pub persona_public: Option<PersonaPublic>,
    pub persona_private: Option<PersonaPrivate>,
    /// `Some(None)` removes the icon.
    pub icon: Option<Option<AgentIcon>>,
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
        if let Some(v) = &self.persona_public {
            profile.persona_public = v.clone();
        }
        if let Some(v) = &self.persona_private {
            profile.persona_private = v.clone();
        }
        if let Some(v) = &self.icon {
            profile.icon = v.clone();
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
    /// The user who added the key: the signed-in user who stamped the agent
    /// or replaced its keys, the issuer of the re-enrol code it came in
    /// under, or, after a rotation, whoever added the key it replaced.
    #[serde(default, skip_serializing)]
    pub added_by: Option<String>,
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
    /// The signed-in user who issued the code; NULL for codes issued
    /// before issuers were recorded.
    pub issued_by: Option<String>,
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
    /// Set as the instance's `enrolled_by` when the change applies.
    pub enrolled_by: Option<String>,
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
    /// [`Self::create_reenrol_code`] while the issuer's `auth_epoch` is
    /// still `epoch`; `Ok(false)`, voiding nothing, when a takeover moved it.
    async fn create_reenrol_code_at_epoch(
        &self,
        code: &ReenrolCode,
        epoch: i64,
    ) -> anyhow::Result<bool> {
        let _ = (code, epoch);
        anyhow::bail!("this agent lifecycle store has no auth epoch")
    }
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
    /// codes are voided, `event.actor` becomes the enroller and `event` is
    /// recorded. False, with nothing changed, when the instance is missing,
    /// not active, already engine-custodied or a service, or the actor's
    /// `auth_epoch` is no longer `epoch`.
    async fn transfer_to_engine_custody(
        &self,
        event: &AgentEvent,
        epoch: i64,
    ) -> anyhow::Result<bool>;
    async fn list_events(
        &self,
        tenant_id: &str,
        instance_id: &str,
        query: &EventQuery,
    ) -> anyhow::Result<Vec<AgentEvent>>;
    /// Turn a revoked instance into a `removed` tombstone and purge what
    /// hangs off it ([`REMOVAL_PURGE`]), in one transaction. `None`, with
    /// nothing changed, unless it was `revoked`.
    async fn remove_instance(
        &self,
        tenant_id: &str,
        instance_id: &str,
        now: f64,
    ) -> anyhow::Result<Option<super::AgentInstance>>;
    /// Record `user` as the human accountable for the instance. `false` for
    /// a missing instance, one in another tenant, or when `user`'s
    /// `auth_epoch` is no longer `epoch`.
    async fn set_enrolled_by(
        &self,
        tenant_id: &str,
        instance_id: &str,
        user: &str,
        epoch: i64,
    ) -> anyhow::Result<bool>;
    /// Set the display name and drop the card signature, which covered the
    /// old name. `false` for a missing or removed instance.
    async fn rename_instance(
        &self,
        tenant_id: &str,
        instance_id: &str,
        name: &str,
    ) -> anyhow::Result<bool>;
    /// When the instance with this DID was removed, if it was.
    async fn removed_at(&self, did: &str) -> anyhow::Result<Option<f64>>;
    /// DIDs of removed instances with no `event` in their trail, those whose
    /// cleanup failed least recently first, then earliest removal first.
    async fn removed_without_event(&self, event: &str, limit: i64) -> anyhow::Result<Vec<String>>;
    /// Count an identity event whose audit append failed in the tenant's
    /// chain head, where verify reports it.
    async fn record_dropped(&self, tenant_id: &str) -> anyhow::Result<()>;
}

pub(crate) const REMOVED_WITHOUT_EVENT: &str = "SELECT i.did FROM auth.agent_instances i
     WHERE i.status = 'removed' AND NOT EXISTS (
         SELECT 1 FROM auth.agent_identity_events e
         WHERE e.tenant_id = i.tenant_id AND e.instance_id = i.id AND e.event = ?)
     ORDER BY COALESCE((SELECT MAX(f.created_at) FROM auth.agent_identity_events f
         WHERE f.tenant_id = i.tenant_id AND f.instance_id = i.id
           AND f.event = 'agent.data_purge_failed'), 0), i.removed_at, i.id LIMIT ?";

pub const STATUS_REMOVED: &str = "removed";

/// What a purge statement binds, in order.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PurgeBind {
    Instance,
    /// The instance id as it appears quoted inside a JSON column.
    InstanceQuoted,
    Did,
    AgentRef,
    ServiceRef,
}

/// Everything removed with an agent beyond its instance row: keys,
/// profile (persona and icon included), re-enrol codes, last-seen, MCP
/// connections, refresh tokens, pending custody transfers, grant requests
/// naming it in any tenant, subscriptions to it, and every tuple naming it
/// as object or subject, expired ones included.
pub(crate) const REMOVAL_PURGE: &[(&str, &[PurgeBind])] = {
    use PurgeBind::*;
    &[
        (
            "DELETE FROM auth.agent_keys WHERE instance_id = ?",
            &[Instance],
        ),
        (
            "DELETE FROM auth.agent_profiles WHERE instance_id = ?",
            &[Instance],
        ),
        (
            "DELETE FROM auth.agent_reenrol_codes WHERE instance_id = ?",
            &[Instance],
        ),
        (
            "DELETE FROM auth.agent_last_seen WHERE instance_id = ?",
            &[Instance],
        ),
        (
            "DELETE FROM auth.mcp_connections WHERE instance_id = ?",
            &[Instance],
        ),
        (
            "DELETE FROM auth.oidc_refresh_tokens WHERE user_id = ?",
            &[Did],
        ),
        (
            "DELETE FROM auth.oidc_authorization_codes WHERE custody_transfer LIKE ? ESCAPE '\\'",
            &[InstanceQuoted],
        ),
        (
            "DELETE FROM auth.grant_requests
             WHERE requested_by = ? OR object IN (?, ?) OR subject IN (?, ?)",
            &[Did, AgentRef, ServiceRef, AgentRef, ServiceRef],
        ),
        (
            "DELETE FROM auth.subscriptions WHERE service_did = ?",
            &[Did],
        ),
        (
            "DELETE FROM auth.zanzibar_tuples
             WHERE (object_type IN ('agentid_agent', 'agentid_service') AND object_id = ?)
                OR (subject_type IN ('agentid_agent', 'agentid_service') AND subject_id = ?)",
            &[Did, Did],
        ),
    ]
};

impl PurgeBind {
    pub(crate) fn value(self, instance_id: &str, did: &str) -> String {
        match self {
            PurgeBind::Instance => instance_id.to_string(),
            PurgeBind::InstanceQuoted => {
                let escaped = instance_id
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_");
                format!("%\"{escaped}\"%")
            }
            PurgeBind::Did => did.to_string(),
            PurgeBind::AgentRef => format!("agentid_agent:{did}"),
            PurgeBind::ServiceRef => format!("agentid_service:{did}"),
        }
    }
}

/// The compare-and-set that makes a revoked instance a tombstone. The
/// display name is cleared; slug and DID stay so neither is reissued.
pub(crate) const REMOVE_INSTANCE: &str = "UPDATE auth.agent_instances
     SET status = 'removed', removed_at = ?, display_name = '',
         card_signature = NULL, card_statement = NULL
     WHERE tenant_id = ? AND id = ? AND status = 'revoked'";

/// Bound as tenant, GENESIS, now, GENESIS, now: a tenant that has never
/// appended gets its genesis head, so the drop is still counted.
pub(crate) const RECORD_DROPPED: &str = "INSERT INTO auth.tenant_audit_head AS h
     (tenant_id, seq, hash, chain_start, anchor_seq, anchor_hash, dropped, updated_at)
     VALUES (?, 0, ?, ?, 0, ?, 1, ?)
     ON CONFLICT (tenant_id) DO UPDATE SET dropped = h.dropped + 1";

/// Appended to a code insert: a row only while the issuer, bound as
/// tenant, issuer, tenant, issuer, still holds admin or owner in the
/// tenant, the founder by default unless a member row says otherwise.
pub(crate) const ISSUER_HOLDS: &str = "
     FROM (SELECT 1 AS held WHERE COALESCE(
         (SELECT role FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ? :lock),
         CASE WHEN ? = ? THEN 'owner' END) IN ('admin', 'owner')) AS issuer";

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

/// An identity event as its tenant's audit chain records it.
pub(crate) fn audit_record(e: &AgentEvent) -> crate::console::store::AuditRecord {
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
    let source = match e.actor.as_str() {
        "system" => "system",
        _ if e.event == "key.reenrolled" => "rest",
        a if a.starts_with("did:") => "rest",
        _ => "console",
    };
    crate::console::store::AuditRecord {
        id: e.id.clone(),
        tenant_id: e.tenant_id.clone(),
        created_at: e.created_at,
        last_at: e.created_at,
        kind: kind.to_string(),
        action: e.event.clone(),
        outcome: crate::console::store::OUTCOME_OK.to_string(),
        actor: e.actor.clone(),
        agent_did: Some(e.did.clone()),
        key_id,
        subject: None,
        detail: e.detail.clone(),
        count: 1,
        dedupe_key: None,
        source: source.to_string(),
        seq: None,
        prev_hash: None,
        hash: None,
        delegation: None,
        commit: Default::default(),
    }
}

pub(crate) fn icon_of(bytes: Option<Vec<u8>>, content_type: Option<String>) -> Option<AgentIcon> {
    Some(AgentIcon {
        bytes: bytes?,
        content_type: content_type?,
    })
}
