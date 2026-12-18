//! Token exchanges in the tenant audit feed, and the agent's last-seen
//! time. A refusal is recorded only for an agent that exists, against its
//! own tenant, and repeats collapse into one row per agent and reason. A
//! claimed key id is recorded only when the agent has such a key: the
//! caller is unauthenticated and must not write text into the feed.

use axum::http::StatusCode;

use crate::ctx::AuthCtx;
use crate::store::AgentIdentityStore;

const REFUSAL_WINDOW_SECS: f64 = 300.0;

pub(crate) async fn succeeded(
    ctx: &AuthCtx,
    did: &str,
    tenant: &str,
    instance_id: &str,
    key_id: &str,
) {
    let Some(console) = ctx.console.as_ref() else {
        return;
    };
    let now = crate::agent_identity::now_secs();
    if let Err(e) = console
        .touch_last_seen(tenant, instance_id, Some(key_id), now)
        .await
    {
        tracing::warn!(error = %e, did, "could not record agent last-seen");
    }
    #[cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]
    crate::console::routes::audit::record(
        ctx,
        crate::console::routes::audit::Event::new(tenant, "token", "agent.token_exchange", did)
            .source("rest")
            .agent(did)
            .key(Some(key_id)),
    )
    .await;
}

pub(crate) async fn refused(
    ctx: &AuthCtx,
    store: &dyn AgentIdentityStore,
    did: &str,
    key_id: Option<&str>,
    status: StatusCode,
) {
    let Ok(Some(instance)) = store.get_instance_by_did(did).await else {
        return;
    };
    let key_id = match key_id {
        Some(claimed) => store
            .list_keys(&instance.id)
            .await
            .ok()
            .and_then(|keys| keys.into_iter().find(|k| k.key_id == claimed))
            .map(|k| k.key_id),
        None => None,
    };
    let reason = match status {
        StatusCode::FORBIDDEN => "agent_not_active",
        StatusCode::BAD_REQUEST => "proof_failed",
        _ => "error",
    };
    #[cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]
    crate::console::routes::audit::record(
        ctx,
        crate::console::routes::audit::Event::new(
            &instance.tenant_id,
            "token",
            "agent.token_exchange",
            did,
        )
        .source("rest")
        .denied()
        .agent(did)
        .key(key_id.as_deref())
        .detail(serde_json::json!({ "reason": reason }))
        .collapse(&format!("exchange:{did}:{reason}"), REFUSAL_WINDOW_SECS),
    )
    .await;
    #[cfg(not(all(feature = "auth-oidc-provider", feature = "auth-zanzibar")))]
    let _ = (ctx, instance, key_id, reason);
}
