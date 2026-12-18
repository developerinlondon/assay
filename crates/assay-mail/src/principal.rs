//! The mail grant rule is `assay_auth::principal::messaging::decide`; this
//! module gives it mail's shapes. A missing store, undefined namespace or
//! backend error denies.

use std::collections::HashMap;

use axum::http::HeaderMap;
use axum::response::Response;

use assay_auth::AuthCtx;
use assay_auth::principal::CallerError;
use assay_auth::principal::messaging::decide;
use assay_auth::state::AdminApiKeys;

pub use assay_auth::principal::{
    Principal, PrincipalKind, internal_issuer_asserts, parse_did, resolve_did, tenant_principals,
};

use crate::api::error::{ApiError, api_error, internal};

pub const GRANT_OBJECT_TYPE: &str = assay_auth::principal::AGENT_TYPE;
pub const GRANT_RELATION: &str = assay_auth::principal::MESSAGE_SEND;

pub use assay_auth::principal::messaging::Grant;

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
    Ok(decide(auth, sender, recipient).await?.grant())
}

/// DIDs of live principals outside `sender`'s own tenant that a send from
/// `sender` would reach through a tuple, each re-checked with
/// [`authorize_send`] so a lock never leaves one listed. Backend errors
/// yield none: a directory must never list more than a send would accept.
pub async fn granted_dids(auth: &AuthCtx, sender: &Principal) -> Vec<(Principal, Grant)> {
    let Some(zanzibar) = auth.zanzibar.as_ref() else {
        return Vec::new();
    };
    let objects = match zanzibar
        .lookup_resources(GRANT_OBJECT_TYPE, GRANT_RELATION, &sender.subject())
        .await
    {
        Ok(objects) => objects,
        Err(e) => {
            tracing::warn!(error = %e, "mail directory: zanzibar lookup failed");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for o in objects {
        let Ok(Some(peer)) = resolve_did(auth, &o.object_id).await else {
            continue;
        };
        match authorize_send(auth, sender, &peer).await {
            Ok(Some(grant)) => out.push((peer, grant)),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(error = %e, "mail directory: grant check failed; peer skipped")
            }
        }
    }
    out
}
