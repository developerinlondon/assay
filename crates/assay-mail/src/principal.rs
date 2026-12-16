//! Who is calling, who is being addressed, and whether the first may message
//! the second.
//!
//! A principal is an AgentID identity: an agent or service instance
//! (`did:web:agentid.rs:<tenant>:<slug>`) or the human owner of a tenant
//! (`did:web:agentid.rs:<user-id>:<did-slug>`). In v1 a tenant is the user
//! that owns it, so the human principal of a tenant is its owner.
//!
//! Grant rule, evaluated in-process and denying by default:
//! 1. Same tenant and either side is the tenant owner: allowed. This is the
//!    built-in `agentid_tenant:<tenant>#member` userset: every principal of a
//!    tenant may message its owner and be messaged by it.
//! 2. Otherwise zanzibar must hold
//!    `agentid_agent:<recipient-did>#message_send@agentid_agent:<sender-did>`
//!    (directly, or through a userset such as `agentid_group:lab#member`).
//!    Agent-to-agent mail inside one tenant, and every cross-tenant send, take
//!    this path.
//!
//! A missing zanzibar store, an undefined namespace or a backend error all
//! deny.

use std::collections::HashMap;

use axum::http::{HeaderMap, header};
use axum::response::Response;

use assay_auth::AuthCtx;
use assay_auth::agent_identity::AGENT_DID_DOMAIN;
use assay_auth::gate::{CallerSource, extract_caller};
use assay_auth::state::AdminApiKeys;
use assay_auth::zanzibar::{CheckResult, Consistency, ObjectRef, SubjectRef};

use crate::api::error::{ApiError, api_error, internal};

pub const GRANT_OBJECT_TYPE: &str = "agentid_agent";
pub const GRANT_RELATION: &str = "message_send";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrincipalKind {
    Human,
    Agent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub did: String,
    pub tenant_id: String,
    pub kind: PrincipalKind,
    pub name: String,
}

impl Principal {
    pub fn is_owner(&self) -> bool {
        self.kind == PrincipalKind::Human
    }

    pub fn kind_str(&self) -> &'static str {
        match self.kind {
            PrincipalKind::Human => "human",
            PrincipalKind::Agent => "agent",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grant {
    TenantOwner,
    Tuple,
}

impl Grant {
    pub fn as_str(self) -> &'static str {
        match self {
            Grant::TenantOwner => "tenant_owner",
            Grant::Tuple => "tuple",
        }
    }
}

/// Split `did:web:agentid.rs:<tenant>:<slug>` into `(tenant, slug)`.
pub fn parse_did(did: &str) -> Option<(&str, &str)> {
    let rest = did
        .strip_prefix("did:web:")?
        .strip_prefix(AGENT_DID_DOMAIN)?
        .strip_prefix(':')?;
    let (tenant, slug) = rest.split_once(':')?;
    (!tenant.is_empty() && !slug.is_empty() && !slug.contains(':')).then_some((tenant, slug))
}

/// Resolve a DID to a live principal: an active agent instance, or a human.
pub async fn resolve_did(auth: &AuthCtx, did: &str) -> anyhow::Result<Option<Principal>> {
    let Some((tenant, _)) = parse_did(did) else {
        return Ok(None);
    };
    if let Some(identity) = auth.agent_identity.as_ref()
        && let Some(instance) = identity.get_instance_by_did(did).await?
    {
        return Ok((instance.status == "active").then_some(Principal {
            did: instance.did,
            tenant_id: instance.tenant_id,
            kind: PrincipalKind::Agent,
            name: instance.display_name,
        }));
    }
    Ok(human_principal(auth, tenant)
        .await?
        .filter(|human| human.did == did))
}

async fn human_principal(auth: &AuthCtx, user_id: &str) -> anyhow::Result<Option<Principal>> {
    Ok(auth
        .users
        .get_user_by_id(user_id)
        .await?
        .map(|user| Principal {
            did: user.did(),
            tenant_id: user.id.clone(),
            kind: PrincipalKind::Human,
            name: user.display_name.clone().unwrap_or_else(|| user.did_slug()),
        }))
}

/// The authenticated caller as a principal. The admin api-key has no identity
/// to send as and is refused; so is an agent that was revoked after its
/// token was issued.
pub async fn caller_principal(
    headers: &HeaderMap,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
) -> Result<Principal, Box<Response>> {
    let caller = extract_caller(headers, auth, keys).await?;
    if matches!(caller.source, CallerSource::AdminApiKey) {
        return Err(api_error(
            ApiError::Forbidden,
            "mail needs a principal identity; the admin key has none",
        ));
    }
    let principal = if caller.user_id.starts_with("did:web:") {
        if !internal_issuer_asserts(headers, auth) {
            return Err(api_error(
                ApiError::Forbidden,
                "did:web subjects are accepted only from the engine's own issuer",
            ));
        }
        resolve_did(auth, &caller.user_id).await
    } else {
        human_principal(auth, &caller.user_id).await
    };
    match principal {
        Ok(Some(p)) => Ok(p),
        Ok(None) => Err(api_error(
            ApiError::Forbidden,
            "caller is not an active AgentID principal",
        )),
        Err(e) => Err(internal("resolve caller", &e)),
    }
}

/// The owner and every active agent or service of `tenant_id`.
pub async fn tenant_principals(auth: &AuthCtx, tenant_id: &str) -> anyhow::Result<Vec<Principal>> {
    let mut principals: Vec<Principal> = human_principal(auth, tenant_id)
        .await?
        .into_iter()
        .collect();
    if let Some(identity) = auth.agent_identity.as_ref() {
        for instance in identity.list_instances(tenant_id, None).await? {
            if instance.status == "active" {
                principals.push(Principal {
                    did: instance.did,
                    tenant_id: instance.tenant_id,
                    kind: PrincipalKind::Agent,
                    name: instance.display_name,
                });
            }
        }
    }
    Ok(principals)
}

/// Whether the bearer token verifies against the engine's own signing keys.
/// A trusted external issuer may name any `sub`; letting one assert a
/// `did:web:` subject would let it speak as any agent.
pub fn internal_issuer_asserts(headers: &HeaderMap, auth: &AuthCtx) -> bool {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim);
    match (token, auth.jwt.as_ref()) {
        (Some(token), Some(jwt)) => jwt.verify::<serde_json::Value>(token).is_ok(),
        _ => false,
    }
}

/// Per-request memo of DID and owner lookups, so rendering a thread does one
/// lookup per distinct party rather than one per message.
#[derive(Default)]
pub struct PrincipalCache {
    principals: HashMap<String, Option<Principal>>,
    owners: HashMap<String, Option<String>>,
}

impl PrincipalCache {
    pub async fn principal(&mut self, auth: &AuthCtx, did: &str) -> Option<Principal> {
        if !self.principals.contains_key(did) {
            let found = resolve_did(auth, did).await.ok().flatten();
            self.principals.insert(did.to_string(), found);
        }
        self.principals[did].clone()
    }

    pub async fn owner_did(&mut self, auth: &AuthCtx, tenant_id: &str) -> Option<String> {
        if !self.owners.contains_key(tenant_id) {
            let owner = match auth.users.get_user_by_id(tenant_id).await {
                Ok(user) => user.map(|u| u.did()),
                Err(_) => None,
            };
            self.owners.insert(tenant_id.to_string(), owner);
        }
        self.owners[tenant_id].clone()
    }
}

/// `Ok(None)` means denied.
pub async fn authorize_send(
    auth: &AuthCtx,
    sender: &Principal,
    recipient: &Principal,
) -> anyhow::Result<Option<Grant>> {
    if sender.tenant_id == recipient.tenant_id && (sender.is_owner() || recipient.is_owner()) {
        return Ok(Some(Grant::TenantOwner));
    }
    let Some(zanzibar) = auth.zanzibar.as_ref() else {
        return Ok(None);
    };
    let resource = ObjectRef::new(GRANT_OBJECT_TYPE, recipient.did.clone());
    let subject = SubjectRef::direct(GRANT_OBJECT_TYPE, sender.did.clone());
    let verdict = zanzibar
        .check(&resource, GRANT_RELATION, &subject, Consistency::Minimum)
        .await?;
    Ok(matches!(verdict, CheckResult::Allowed { .. }).then_some(Grant::Tuple))
}

/// DIDs of principals outside `sender`'s own tenant that zanzibar lets it
/// message. Backend errors yield none: a directory must never list more than
/// a send would accept.
pub async fn granted_dids(auth: &AuthCtx, sender: &Principal) -> Vec<String> {
    let Some(zanzibar) = auth.zanzibar.as_ref() else {
        return Vec::new();
    };
    let subject = SubjectRef::direct(GRANT_OBJECT_TYPE, sender.did.clone());
    match zanzibar
        .lookup_resources(GRANT_OBJECT_TYPE, GRANT_RELATION, &subject)
        .await
    {
        Ok(objects) => objects.into_iter().map(|o| o.object_id).collect(),
        Err(e) => {
            tracing::warn!(error = %e, "mail directory: zanzibar lookup failed");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_two_segment_agentid_dids() {
        assert_eq!(
            parse_did("did:web:agentid.rs:usr_a:k7x2q9m4t8zz"),
            Some(("usr_a", "k7x2q9m4t8zz"))
        );
        assert_eq!(parse_did("did:web:agentid.rs:usr_a"), None);
        assert_eq!(parse_did("did:web:agentid.rs:usr_a:b:c"), None);
        assert_eq!(parse_did("did:web:evil.example:usr_a:slug"), None);
        assert_eq!(parse_did("usr_a"), None);
    }
}
