//! Parties and delivery modes as the owner's console shows them.

use std::collections::HashMap;

use axum::response::Response;
use serde_json::{Value, json};

use assay_auth::AuthCtx;
use assay_auth::console::routes::Caller;
use assay_auth::store::AgentInstance;

use super::error::internal;
use crate::principal::{PrincipalCache, PrincipalKind, tenant_principals};
use crate::store::DeliverySettings;

pub const MODES: [&str; 3] = ["push", "wake", "pull"];

/// A tenant member as a mail recipient: an agent with its instance id, or
/// the signed-in human.
#[derive(Clone, Debug)]
pub struct Party {
    pub did: String,
    pub name: String,
    pub kind: &'static str,
    pub instance_id: Option<String>,
    pub status: String,
}

impl Party {
    pub fn json(&self) -> Value {
        json!({
            "did": self.did,
            "name": self.name,
            "kind": self.kind,
            "instance_id": self.instance_id,
        })
    }
}

fn agent_party(i: &AgentInstance) -> Party {
    Party {
        did: i.did.clone(),
        name: i.display_name.clone(),
        kind: "agent",
        instance_id: Some(i.id.clone()),
        status: i.status.clone(),
    }
}

/// The tenant's agents (every status) followed by its human owner.
pub async fn tenant_parties(
    auth: &AuthCtx,
    owner: &Caller,
) -> Result<(Vec<AgentInstance>, Vec<Party>), Box<Response>> {
    let identity = assay_auth::agent_identity::identity_store(auth)?;
    let instances = identity
        .list_instances(&owner.tenant_id, None)
        .await
        .map_err(|e| internal("list agents", &e))?;
    let mut parties: Vec<Party> = instances.iter().map(agent_party).collect();
    let people = tenant_principals(auth, &owner.tenant_id)
        .await
        .map_err(|e| internal("list tenant principals", &e))?;
    for p in people.iter().filter(|p| p.kind == PrincipalKind::Human) {
        parties.push(Party {
            did: p.did.clone(),
            name: p.name.clone(),
            kind: "human",
            instance_id: None,
            status: "active".into(),
        });
    }
    Ok((instances, parties))
}

/// A party by DID: the tenant's own when known, any other resolvable DID
/// otherwise, and the bare DID as a last resort.
pub async fn party_of(
    auth: &AuthCtx,
    cache: &mut PrincipalCache,
    known: &HashMap<String, Party>,
    did: &str,
) -> Party {
    if let Some(p) = known.get(did) {
        return p.clone();
    }
    match cache.principal(auth, did).await {
        Some(p) => Party {
            did: did.to_string(),
            name: p.name.clone(),
            kind: p.kind_str(),
            instance_id: None,
            status: "active".into(),
        },
        None => Party {
            did: did.to_string(),
            name: did.to_string(),
            kind: "unknown",
            instance_id: None,
            status: "unknown".into(),
        },
    }
}

pub fn wake_json(s: &DeliverySettings) -> Value {
    json!({
        "command": s.wake_command,
        "host": s.wake_host,
        "session": s.wake_session,
        "batch_secs": s.wake_batch_secs,
        "timeout_secs": s.wake_timeout_secs,
        "cross_tenant": s.wake_cross_tenant,
    })
}
