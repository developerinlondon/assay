//! Per-service token audience (RFC 8707). An agent names a service DID as
//! `resource`; the token's `aud` is then that DID alone, and its lifetime
//! never outlasts the `consumer` grant that allowed it.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde_json::json;

use crate::store::{AgentIdentityStore, AgentInstance};

#[cfg(feature = "auth-zanzibar")]
pub type Grants<'a> = Option<&'a dyn crate::zanzibar::ZanzibarStore>;
#[cfg(not(feature = "auth-zanzibar"))]
pub type Grants<'a> = Option<&'a ()>;

pub const STATEMENT_V2_PREFIX: &str = "neutronid-token-exchange/v2";

/// Every refusal looks the same, so the answer never maps which services
/// exist or who consumes them.
pub fn invalid_target() -> Box<Response> {
    Box::new(
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "invalid_target",
                "error_description": "the resource is not a service this agent may use",
            })),
        )
            .into_response(),
    )
}

/// The latest instant a token for `resource` may live to: `None` when no
/// grant on the path expires. Refuses unless the caller holds `consumer`
/// on the active service and, across tenants, the caller's tenant holds an
/// owner-approved subscription.
#[cfg(not(feature = "auth-zanzibar"))]
pub async fn authorize(
    _store: &dyn AgentIdentityStore,
    _z: Grants<'_>,
    _caller: &AgentInstance,
    _resource: &str,
) -> Result<Option<f64>, Box<Response>> {
    Err(invalid_target())
}

#[cfg(feature = "auth-zanzibar")]
pub async fn authorize(
    store: &dyn AgentIdentityStore,
    z: Grants<'_>,
    caller: &AgentInstance,
    resource: &str,
) -> Result<Option<f64>, Box<Response>> {
    use crate::principal::{AGENT_TYPE, SERVICE_CONSUMER, SERVICE_TYPE};
    use crate::zanzibar::{CheckResult, Consistency, ObjectRef, SubjectRef, TupleFilter};
    let z = z.ok_or_else(invalid_target)?;
    let service = store
        .get_instance_by_did(resource)
        .await
        .ok()
        .flatten()
        .filter(|s| s.status == "active")
        .ok_or_else(invalid_target)?;
    let kind = store.get_profile(&service.id).await.ok().flatten();
    if crate::agent_lifecycle::profile::effective_kind(kind.as_ref())
        != crate::agent_lifecycle::profile::KIND_SERVICE
    {
        return Err(invalid_target());
    }
    if service.tenant_id != caller.tenant_id
        && !store
            .subscription_approved(&service.did, &caller.tenant_id)
            .await
            .unwrap_or(false)
    {
        return Err(invalid_target());
    }
    let check = z
        .check(
            &ObjectRef::new(SERVICE_TYPE, &service.did),
            SERVICE_CONSUMER,
            &SubjectRef::direct(AGENT_TYPE, &caller.did),
            Consistency::Minimum,
        )
        .await
        .map_err(|_| invalid_target())?;
    let CheckResult::Allowed { resolved_via } = check else {
        return Err(invalid_target());
    };
    let mut cap: Option<f64> = None;
    for t in &resolved_via {
        let filter = TupleFilter {
            object_type: Some(t.object_type.clone()),
            object_id: Some(t.object_id.clone()),
            relation: Some(t.relation.clone()),
            subject_type: Some(t.subject_type.clone()),
            subject_id: Some(t.subject_id.clone()),
            ..TupleFilter::default()
        };
        let rows = z.list_grants(&filter).await.map_err(|_| invalid_target())?;
        if let Some(e) = rows.iter().find(|(r, _)| r == t).and_then(|(_, e)| *e) {
            cap = Some(cap.map_or(e, |c| c.min(e)));
        }
    }
    Ok(cap)
}
