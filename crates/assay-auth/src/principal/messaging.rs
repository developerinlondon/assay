//! Who may message whom: the one decision mail sends, the directory, the
//! matrix and explain all use. Explicit locks deny before any grant counts;
//! an Org's agents reach each other by its default; across Orgs only a
//! `message_send` tuple opens the way. Backend errors are returned, and
//! without a Zanzibar store only the owner rule can allow.

use super::{AGENT_TYPE, MESSAGE_SEND, Principal, PrincipalKind};
use crate::AuthCtx;
use crate::console::tenancy::{Role, holds_own_tenant};
use crate::zanzibar::{CheckResult, Consistency, ObjectRef, ZanzibarStore};

pub const ORG_TYPE: &str = "agentid_org";
pub const LOCK_OUTBOUND: &str = "messaging_lock_outbound";
pub const LOCK_INBOUND: &str = "messaging_lock_inbound";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrgDefault {
    Allow,
    Deny,
}

impl OrgDefault {
    pub fn as_str(self) -> &'static str {
        match self {
            OrgDefault::Allow => "allow",
            OrgDefault::Deny => "deny",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "allow" => Some(OrgDefault::Allow),
            "deny" => Some(OrgDefault::Deny),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grant {
    TenantOwner,
    Tuple,
    OrgDefault,
}

impl Grant {
    pub fn as_str(self) -> &'static str {
        match self {
            Grant::TenantOwner => "tenant_owner",
            Grant::Tuple => "tuple",
            Grant::OrgDefault => "org_default",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenyReason {
    SenderLockedOutbound,
    RecipientLockedInbound,
    OrgDefaultDeny,
    NoGrant,
}

impl DenyReason {
    pub fn as_str(self) -> &'static str {
        match self {
            DenyReason::SenderLockedOutbound => "sender_locked_outbound",
            DenyReason::RecipientLockedInbound => "recipient_locked_inbound",
            DenyReason::OrgDefaultDeny => "org_default_deny",
            DenyReason::NoGrant => "no_grant",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessagingDecision {
    Allow(Grant),
    Deny(DenyReason),
}

impl MessagingDecision {
    pub fn grant(self) -> Option<Grant> {
        match self {
            MessagingDecision::Allow(g) => Some(g),
            MessagingDecision::Deny(_) => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MessagingDecision::Allow(g) => g.as_str(),
            MessagingDecision::Deny(r) => r.as_str(),
        }
    }
}

/// The Org's default; no row (or no console store) is allow. A value the
/// store should never hold reads as deny.
pub async fn org_default(auth: &AuthCtx, tenant_id: &str) -> anyhow::Result<OrgDefault> {
    let Some(store) = auth.console.as_deref() else {
        return Ok(OrgDefault::Allow);
    };
    Ok(match store.messaging_default(tenant_id).await? {
        None => OrgDefault::Allow,
        Some(raw) => OrgDefault::parse(&raw).unwrap_or(OrgDefault::Deny),
    })
}

/// Whether `agentid_org:<p.tenant_id>#<lock>` holds for `p`, directly or
/// through a group. An undefined lock relation is an error, never "not
/// locked": `check` answers Denied for it, which would open a deny rule.
pub async fn locked(z: &dyn ZanzibarStore, p: &Principal, lock: &str) -> anyhow::Result<bool> {
    if p.kind != PrincipalKind::Agent {
        return Ok(false);
    }
    let defined = z
        .get_namespace(ORG_TYPE)
        .await?
        .is_some_and(|ns| ns.definitions.contains_key(lock));
    anyhow::ensure!(
        defined,
        "{ORG_TYPE}#{lock} is not defined; messaging locks cannot be evaluated"
    );
    let org = ObjectRef::new(ORG_TYPE, p.tenant_id.clone());
    let verdict = z
        .check(&org, lock, &p.subject(), Consistency::Minimum)
        .await?;
    Ok(matches!(verdict, CheckResult::Allowed { .. }))
}

pub async fn decide(
    auth: &AuthCtx,
    sender: &Principal,
    recipient: &Principal,
) -> anyhow::Result<MessagingDecision> {
    use MessagingDecision::{Allow, Deny};
    let same_tenant = sender.tenant_id == recipient.tenant_id;
    let human = [sender, recipient].into_iter().find(|p| p.is_owner());
    if same_tenant
        && let Some(human) = human
        && holds_own_tenant(auth.console.as_deref(), &human.tenant_id, Role::Owner).await?
    {
        return Ok(Allow(Grant::TenantOwner));
    }
    let Some(z) = auth.zanzibar.as_deref() else {
        return Ok(Deny(DenyReason::NoGrant));
    };
    if locked(z, sender, LOCK_OUTBOUND).await? {
        return Ok(Deny(DenyReason::SenderLockedOutbound));
    }
    if locked(z, recipient, LOCK_INBOUND).await? {
        return Ok(Deny(DenyReason::RecipientLockedInbound));
    }
    let resource = ObjectRef::new(AGENT_TYPE, recipient.did.clone());
    let verdict = z
        .check(
            &resource,
            MESSAGE_SEND,
            &sender.subject(),
            Consistency::Minimum,
        )
        .await?;
    if matches!(verdict, CheckResult::Allowed { .. }) {
        return Ok(Allow(Grant::Tuple));
    }
    let both_agents = sender.kind == PrincipalKind::Agent && recipient.kind == PrincipalKind::Agent;
    if same_tenant && both_agents {
        return Ok(match org_default(auth, &sender.tenant_id).await? {
            OrgDefault::Allow => Allow(Grant::OrgDefault),
            OrgDefault::Deny => Deny(DenyReason::OrgDefaultDeny),
        });
    }
    Ok(Deny(DenyReason::NoGrant))
}
