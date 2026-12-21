//! NeutronID principals (agent or service instances, and a tenant's human
//! owner) and the one Zanzibar subject mapping every check uses: an agent is
//! `agentid_agent:<did>`, a human `user:<user-id>`. In v1 a tenant is the
//! user that owns it. Mail, grants and groups all go through
//! [`Principal::subject`], so a tuple written for one is honoured by all.

use axum::http::{HeaderMap, header};
use axum::response::Response;

use crate::AuthCtx;
use crate::gate::{CallerSource, extract_caller};
use crate::state::AdminApiKeys;
use crate::store::did_host;
#[cfg(feature = "auth-zanzibar")]
use crate::zanzibar::SubjectRef;

#[cfg(feature = "auth-zanzibar")]
pub mod messaging;

pub const AGENT_TYPE: &str = "agentid_agent";
pub const USER_TYPE: &str = "user";
pub const GROUP_TYPE: &str = "agentid_group";
pub const SERVICE_TYPE: &str = "agentid_service";
pub const MEMBER_RELATION: &str = "member";
pub const MESSAGE_SEND: &str = "message_send";
pub const SERVICE_CONSUMER: &str = "consumer";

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

    /// The Zanzibar subject this principal is checked as.
    #[cfg(feature = "auth-zanzibar")]
    pub fn subject(&self) -> SubjectRef {
        match self.kind {
            PrincipalKind::Human => SubjectRef::direct(USER_TYPE, self.tenant_id.clone()),
            PrincipalKind::Agent => SubjectRef::direct(AGENT_TYPE, self.did.clone()),
        }
    }
}

/// Why the caller could not be resolved to a principal.
pub enum CallerError {
    /// No valid credential; carries the gate's 401.
    Unauthenticated(Box<Response>),
    Forbidden(&'static str),
    Internal(anyhow::Error),
}

/// Split `did:web:<host>:<tenant>:<slug>` into `(tenant, slug)`.
pub fn parse_did(did: &str) -> Option<(&str, &str)> {
    let rest = did
        .strip_prefix("did:web:")?
        .strip_prefix(did_host())?
        .strip_prefix(':')?;
    let (tenant, slug) = rest.split_once(':')?;
    (!tenant.is_empty() && !slug.is_empty() && !slug.contains(':')).then_some((tenant, slug))
}

/// Resolve a DID to a live principal: an active agent whose tenant is not suspended or
/// scheduled for deletion, or a human who still holds their tenant.
pub async fn resolve_did(auth: &AuthCtx, did: &str) -> anyhow::Result<Option<Principal>> {
    let Some((tenant, _)) = parse_did(did) else {
        return Ok(None);
    };
    if auth
        .users
        .get_user_by_id(tenant)
        .await?
        .is_some_and(|user| user.did() == did)
    {
        return human_principal(auth, tenant).await;
    }
    if let Some(identity) = auth.agent_identity.as_ref()
        && let Some(instance) = identity.get_instance_by_did(did).await?
    {
        if instance.status != "active" {
            return Ok(None);
        }
        if let Some(console) = auth.console.as_deref()
            && crate::console::tenancy::lifecycle_block(console, &instance.tenant_id)
                .await?
                .is_some()
        {
            return Ok(None);
        }
        return Ok(Some(Principal {
            did: instance.did,
            tenant_id: instance.tenant_id,
            kind: PrincipalKind::Agent,
            name: instance.display_name,
        }));
    }
    Ok(None)
}

/// The human of tenant `user_id`, while that user still holds admin or
/// owner there and the tenant is not suspended.
pub async fn human_principal(auth: &AuthCtx, user_id: &str) -> anyhow::Result<Option<Principal>> {
    let console = auth.console.as_deref();
    if let Some(store) = console
        && store.account_state(user_id).await?.is_some()
    {
        return Ok(None);
    }
    if !crate::console::tenancy::holds_own_tenant(
        console,
        user_id,
        crate::console::tenancy::Role::Admin,
    )
    .await?
    {
        return Ok(None);
    }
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

/// The authenticated caller as a principal. The admin api-key has no
/// identity and is refused; so is an agent revoked after its token was
/// issued, and a `did:web` subject asserted by an external issuer.
/// The agent behind an MCP access token, which is bound to the MCP resource
/// and so never passes the engine-token check.
async fn mcp_agent(headers: &HeaderMap, auth: &AuthCtx) -> Option<anyhow::Result<Principal>> {
    let (_, instance) = crate::oidc_provider::mcp::grant::authorize_mcp_bearer(auth, headers)
        .await
        .ok()?;
    resolve_did(auth, &instance.did).await.transpose()
}

pub async fn caller_principal(
    headers: &HeaderMap,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
) -> Result<Principal, CallerError> {
    let caller = match extract_caller(headers, auth, keys).await {
        Ok(caller) => caller,
        Err(refusal) => {
            return match mcp_agent(headers, auth).await {
                Some(found) => found.map_err(CallerError::Internal),
                None => Err(CallerError::Unauthenticated(refusal)),
            };
        }
    };
    if matches!(caller.source, CallerSource::AdminApiKey) {
        return Err(CallerError::Forbidden(
            "this route needs a principal identity; the admin key has none",
        ));
    }
    let principal = if caller.user_id.starts_with("did:web:") {
        if !internal_issuer_asserts(headers, auth) {
            return Err(CallerError::Forbidden(
                "did:web subjects are accepted only from the engine's own issuer",
            ));
        }
        resolve_did(auth, &caller.user_id).await
    } else {
        human_principal(auth, &caller.user_id).await
    };
    match principal {
        Ok(Some(p)) => Ok(p),
        Ok(None) => Err(CallerError::Forbidden(
            "caller is not an active NeutronID principal",
        )),
        Err(e) => Err(CallerError::Internal(e)),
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
#[cfg(feature = "auth-jwt")]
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

#[cfg(not(feature = "auth-jwt"))]
pub fn internal_issuer_asserts(headers: &HeaderMap, auth: &AuthCtx) -> bool {
    let _ = (headers.get(header::AUTHORIZATION), auth);
    false
}

/// Rewrite every tuple whose subject names a human by DID
/// (`agentid_agent:<human DID>`, the mapping before humans became `user`
/// subjects) to `user:<user id>`. A DID that is an agent instance, or that
/// matches no user, is left alone. Safe to run on every boot; returns how
/// many tuples it rewrote.
#[cfg(feature = "auth-zanzibar")]
pub async fn migrate_human_subjects(auth: &AuthCtx) -> anyhow::Result<usize> {
    use crate::zanzibar::{Tuple, TupleFilter};
    let Some(z) = auth.zanzibar.as_ref() else {
        return Ok(0);
    };
    let mut candidates: Vec<Tuple> = Vec::new();
    let mut offset = 0;
    loop {
        let page = z
            .list_tuples(&TupleFilter {
                subject_type: Some(AGENT_TYPE.to_string()),
                limit: Some(1000),
                offset: Some(offset),
                ..TupleFilter::default()
            })
            .await?;
        let n = page.len() as i64;
        candidates.extend(page.into_iter().filter(|t| t.subject_rel.is_empty()));
        if n < 1000 {
            break;
        }
        offset += n;
    }
    let mut rewritten = 0;
    for old in candidates {
        let Some((tenant, _)) = parse_did(&old.subject_id) else {
            continue;
        };
        if let Some(identity) = auth.agent_identity.as_ref()
            && identity
                .get_instance_by_did(&old.subject_id)
                .await?
                .is_some()
        {
            continue;
        }
        let Some(user) = auth.users.get_user_by_id(tenant).await? else {
            continue;
        };
        if user.did() != old.subject_id {
            continue;
        }
        let new = Tuple {
            subject_type: USER_TYPE.to_string(),
            subject_id: user.id.clone(),
            ..old.clone()
        };
        z.write_tuple(&new).await?;
        z.delete_tuple(&old).await?;
        rewritten += 1;
    }
    Ok(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_two_segment_agentid_dids() {
        assert_eq!(
            parse_did("did:web:identity.example.test:usr_a:k7x2q9m4t8zz"),
            Some(("usr_a", "k7x2q9m4t8zz"))
        );
        assert_eq!(parse_did("did:web:identity.example.test:usr_a"), None);
        assert_eq!(parse_did("did:web:identity.example.test:usr_a:b:c"), None);
        assert_eq!(parse_did("did:web:evil.example:usr_a:slug"), None);
        assert_eq!(parse_did("usr_a"), None);
    }

    #[cfg(feature = "auth-zanzibar")]
    #[test]
    fn humans_are_user_subjects_and_agents_are_did_subjects() {
        let human = Principal {
            did: "did:web:identity.example.test:usr_a:h1".into(),
            tenant_id: "usr_a".into(),
            kind: PrincipalKind::Human,
            name: "n".into(),
        };
        assert_eq!(human.subject().render(), "user:usr_a");
        let agent = Principal {
            kind: PrincipalKind::Agent,
            ..human
        };
        assert_eq!(
            agent.subject().render(),
            "agentid_agent:did:web:identity.example.test:usr_a:h1"
        );
    }
}
