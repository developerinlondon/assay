//! What can change about an agent without changing its DID: its runtime,
//! transport, description, kind, model backends, private service
//! endpoints, and its verification keys. Agent-facing reference:
//! `docs/agent-lifecycle.md`.

pub mod accountable;
#[cfg(feature = "auth-jwt")]
pub mod audience;
pub mod backfill;
pub mod card;
#[cfg(feature = "auth-jwt")]
mod lookup;
pub mod persona;
pub mod profile;

#[cfg(feature = "auth-jwt")]
pub(crate) mod exchange_audit;
#[cfg(feature = "auth-jwt")]
mod keys;
#[cfg(feature = "auth-jwt")]
pub mod proof;
#[cfg(feature = "auth-jwt")]
mod updates;

#[cfg(feature = "auth-jwt")]
pub use updates::{BearerIdentity, bearer_identity};

#[cfg(feature = "auth-jwt")]
pub(crate) use events::record_event;

#[cfg(feature = "auth-jwt")]
fn internal(context: &str, e: anyhow::Error) -> Box<axum::response::Response> {
    crate::agent_identity::err(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        &format!("{context}: {e}"),
    )
}

#[cfg(feature = "auth-jwt")]
fn respond(
    result: Result<serde_json::Value, Box<axum::response::Response>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    match result {
        Ok(v) => axum::Json(v).into_response(),
        Err(r) => *r,
    }
}

#[cfg(feature = "auth-jwt")]
mod events {
    use serde_json::Value;

    use crate::store::{AgentEvent, AgentIdentityStore, AgentInstance};

    /// Append to the identity audit trail. The change it describes has
    /// already committed, so a failed write is logged, not returned.
    pub(crate) async fn record_event(
        store: &dyn AgentIdentityStore,
        instance: &AgentInstance,
        event: &str,
        actor: &str,
        detail: Value,
    ) {
        tracing::info!(
            target: "assay_auth::audit",
            event,
            did = %instance.did,
            actor,
            "{detail}"
        );
        let entry = AgentEvent {
            id: format!(
                "evt_{}",
                data_encoding::BASE64URL_NOPAD.encode(&crate::agent_identity::random_bytes::<12>())
            ),
            tenant_id: instance.tenant_id.clone(),
            instance_id: instance.id.clone(),
            did: instance.did.clone(),
            event: event.to_string(),
            actor: actor.to_string(),
            detail,
            created_at: crate::agent_identity::now_secs(),
        };
        if let Err(e) = store.record_event(&entry).await {
            tracing::error!(?e, event, did = %instance.did, "agent identity event not stored");
            crate::console::chain::note_dropped();
            let _ = store.record_dropped(&instance.tenant_id).await;
        }
    }
}

#[cfg(feature = "auth-jwt")]
pub fn router<S>() -> axum::Router<S>
where
    S: Clone + Send + Sync + 'static,
    crate::ctx::AuthCtx: axum::extract::FromRef<S>,
    crate::state::AdminApiKeys: axum::extract::FromRef<S>,
{
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/agent-self",
            get(updates::get_self).patch(updates::patch_self),
        )
        .route(
            "/agent-instances/{id}",
            axum::routing::patch(updates::patch_instance),
        )
        .route("/agent-instances/{id}/events", get(updates::list_events))
        .route(
            "/agent-self/icon",
            axum::routing::put(persona::put_self_icon).delete(persona::delete_self_icon),
        )
        .route(
            "/agent-instances/{id}/icon",
            axum::routing::put(persona::put_instance_icon).delete(persona::delete_instance_icon),
        )
        .route("/agents/{did}/persona", get(persona::get_persona))
        .route("/agents/{did}/presence", get(lookup::presence))
        .route("/agent-lookup", get(lookup::by_did))
        .route("/agent-instances/{id}/keys", get(lookup::key_history))
        .route(
            "/agent-instances/{id}/reenrol-code",
            post(keys::issue_reenrol_code).delete(keys::void_reenrol_code),
        )
        .route(
            "/service-subscriptions/{id}/approval",
            post(updates::set_subscription_approval),
        )
        .route(
            "/agent-instances/{id}/keys/{key_id}/revoke",
            post(keys::revoke_key),
        )
        .route("/agent-key-rotation", post(keys::rotate))
        .route("/agent-reenrol", post(keys::reenrol))
        .route(
            "/services/{service_tenant}/{service_slug}/endpoints",
            get(updates::service_endpoints),
        )
}
