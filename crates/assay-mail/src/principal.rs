//! The mail grant rule over `assay_auth::principal`: same tenant with the
//! tenant's current owner on either side is allowed; otherwise zanzibar must hold
//! `agentid_agent:<recipient-did>#message_send` for the sender's subject.
//! A missing store, undefined namespace or backend error denies.

use std::collections::HashMap;

use axum::http::HeaderMap;
use axum::response::Response;

use assay_auth::AuthCtx;
use assay_auth::console::tenancy::{Role, holds_own_tenant};
use assay_auth::principal::CallerError;
use assay_auth::state::AdminApiKeys;
use assay_auth::zanzibar::{CheckResult, Consistency, ObjectRef};

pub use assay_auth::principal::{
    Principal, PrincipalKind, internal_issuer_asserts, parse_did, resolve_did, tenant_principals,
};

use crate::api::error::{ApiError, api_error, internal};

pub const GRANT_OBJECT_TYPE: &str = assay_auth::principal::AGENT_TYPE;
pub const GRANT_RELATION: &str = assay_auth::principal::MESSAGE_SEND;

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

/// The authenticated caller as a principal, with mail's error shape.
pub async fn caller_principal(
    headers: &HeaderMap,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
) -> Result<Principal, Box<Response>> {
    assay_auth::principal::caller_principal(headers, auth, keys)
        .await
        .map_err(|e| match e {
            CallerError::Unauthenticated(r) => r,
            CallerError::Forbidden(msg) => api_error(ApiError::Forbidden, msg),
            CallerError::Internal(e) => internal("resolve caller", &e),
        })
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
    let human = [sender, recipient].into_iter().find(|p| p.is_owner());
    if sender.tenant_id == recipient.tenant_id
        && let Some(human) = human
        && holds_own_tenant(auth.console.as_deref(), &human.tenant_id, Role::Owner).await?
    {
        return Ok(Some(Grant::TenantOwner));
    }
    let Some(zanzibar) = auth.zanzibar.as_ref() else {
        return Ok(None);
    };
    let resource = ObjectRef::new(GRANT_OBJECT_TYPE, recipient.did.clone());
    let verdict = zanzibar
        .check(
            &resource,
            GRANT_RELATION,
            &sender.subject(),
            Consistency::Minimum,
        )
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
    match zanzibar
        .lookup_resources(GRANT_OBJECT_TYPE, GRANT_RELATION, &sender.subject())
        .await
    {
        Ok(objects) => objects.into_iter().map(|o| o.object_id).collect(),
        Err(e) => {
            tracing::warn!(error = %e, "mail directory: zanzibar lookup failed");
            Vec::new()
        }
    }
}
