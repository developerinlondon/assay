//! Owner approvals of OAuth clients and the per-owner cap on connected
//! metadata-document clients, which share one refresh budget. The cap
//! counts only the owner's live rows, insert first and count second, so
//! concurrent approvals may be refused together but never overshoot.

use axum::http::HeaderMap;

use super::grant::{
    AgentChoice, BindError, Binding, ConnectableAgent, connectable_instances, stamp_or_reuse,
};
use super::store::{KIND_CIMD, KIND_DCR};
use super::{McpProvider, audit, cimd, now_secs};
use crate::console::orgs::OrgStore;
use crate::console::tenancy::{TENANT_HEADER, managed_tenant};
use crate::ctx::AuthCtx;
use crate::oidc_provider::types::OidcClient;
use crate::store::{AgentIdentityStore, CUSTODY_ENGINE};

pub const CIMD_CONNECTIONS_PER_OWNER: i64 = 20;
pub const KIND_STATIC: &str = "static";

pub fn connection_kind(client_id: &str) -> &'static str {
    if cimd::looks_like_metadata_url(client_id) {
        KIND_CIMD
    } else if client_id.starts_with(super::DCR_PREFIX) {
        KIND_DCR
    } else {
        KIND_STATIC
    }
}

fn failed(context: &str, e: impl std::fmt::Display) -> BindError {
    tracing::error!(error = %e, "{context}");
    BindError::Refused("something went wrong connecting the agent; try again".to_string())
}

/// Reserve a connection slot, then stamp or bind the agent through
/// [`stamp_or_reuse`] and record `actor` as accountable for it. A refusal
/// before the bind releases a slot this call reserved.
#[allow(clippy::too_many_arguments)]
pub async fn connect_agent(
    mcp: &McpProvider,
    store: &dyn AgentIdentityStore,
    tenant: &str,
    actor: &str,
    epoch: i64,
    client: &OidcClient,
    choice: AgentChoice,
    grants: &[String],
    transfers_allowed: bool,
) -> Result<Binding, BindError> {
    let kind = connection_kind(&client.client_id);
    let now = now_secs();
    mcp.store
        .reserve_connection(tenant, &client.client_id, kind, now)
        .await
        .map_err(|e| failed("reserve connection", e))?;
    if kind == KIND_CIMD {
        let live = mcp
            .store
            .count_live_connections(tenant, KIND_CIMD, now)
            .await
            .map_err(|e| failed("count connections", e))?;
        if live > CIMD_CONNECTIONS_PER_OWNER {
            let _ = mcp
                .store
                .release_connection(tenant, &client.client_id)
                .await;
            audit(
                "oauth.mcp.connection_cap",
                &[("tenant", tenant), ("client_id", &client.client_id)],
            );
            return Err(BindError::Refused(format!(
                "You already have {CIMD_CONNECTIONS_PER_OWNER} connected apps. Disconnect one under Settings, API & tokens, then try again."
            )));
        }
    }
    match stamp_or_reuse(
        store,
        tenant,
        actor,
        epoch,
        client,
        choice,
        grants,
        transfers_allowed,
    )
    .await
    {
        Ok(binding) => {
            mcp.store
                .bind_connection(tenant, &client.client_id, &binding.instance.id, now_secs())
                .await
                .map_err(|e| failed("bind connection", e))?;
            if !binding.pending_transfer
                && !store
                    .set_enrolled_by(tenant, &binding.instance.id, actor, epoch)
                    .await
                    .map_err(|e| failed("record enroller", e))?
            {
                return Err("that agent does not exist".to_string().into());
            }
            Ok(binding)
        }
        Err(e) => {
            let _ = mcp
                .store
                .release_connection(tenant, &client.client_id)
                .await;
            Err(e)
        }
    }
}

/// A request without an explicit organisation cannot approve in organisation-only mode.
pub async fn approval_tenant(ctx: &AuthCtx, user: &str) -> Result<String, String> {
    selected_tenant(ctx, user, None).await
}

pub(super) async fn selected_tenant(
    ctx: &AuthCtx,
    user: &str,
    selected: Option<&str>,
) -> Result<String, String> {
    if let Some(console) = ctx.console.as_deref()
        && !matches!(console.account_state(user).await, Ok(None))
    {
        return Err(
            "This account is scheduled for deletion; cancel that to use it again.".to_string(),
        );
    }
    let mut headers = HeaderMap::new();
    if ctx.organisation_only() {
        let invalid = "Choose an organisation where you are an owner or admin.";
        let id = selected.filter(|id| ctx.permits_org(id)).ok_or(invalid)?;
        let store = ctx.console.as_deref().ok_or(invalid)?;
        if !matches!(store.get_org(id).await, Ok(Some(_))) {
            return Err(invalid.into());
        }
        headers.insert(TENANT_HEADER, id.parse().map_err(|_| invalid)?);
    }
    managed_tenant(ctx.console.as_deref(), &headers, user)
        .await
        .map_err(|_| {
            "Your role in this tenant cannot connect agents. Ask an owner or admin.".to_string()
        })
}

/// A custody transfer takes a key-held agent from its machine, so it needs
/// the owner role, checked at approval and again when the code is redeemed.
pub async fn may_transfer(ctx: &AuthCtx, tenant: &str, user: &str) -> bool {
    if !ctx.permits_org(tenant) {
        return false;
    }
    let Some(store) = ctx.console.as_deref() else {
        return tenant == user;
    };
    let owner = matches!(
        crate::console::tenancy::effective_role(store, tenant, user).await,
        Ok(Some(crate::console::tenancy::Role::Owner))
    );
    owner
        && matches!(
            crate::console::tenancy::lifecycle_block(store, tenant).await,
            Ok(None)
        )
}

/// Agents the approval page may offer: none without the approval role,
/// and key-held agents only to an owner (picking one is a transfer).
pub async fn offered_agents(
    ctx: &AuthCtx,
    store: &dyn AgentIdentityStore,
    user: &str,
) -> Vec<ConnectableAgent> {
    let Ok(tenant) = approval_tenant(ctx, user).await else {
        return Vec::new();
    };
    agents_in(ctx, store, user, &tenant).await
}

pub(super) async fn agents_in(
    ctx: &AuthCtx,
    store: &dyn AgentIdentityStore,
    user: &str,
    tenant: &str,
) -> Vec<ConnectableAgent> {
    let owner = may_transfer(ctx, tenant, user).await;
    connectable_instances(store, tenant)
        .await
        .into_iter()
        .filter(|a| owner || a.instance.custody == CUSTODY_ENGINE)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_follow_the_client_id_shape() {
        assert_eq!(
            connection_kind("https://app.example.com/client.json"),
            KIND_CIMD
        );
        assert_eq!(connection_kind("dcr_abc"), KIND_DCR);
        assert_eq!(connection_kind("example-app"), KIND_STATIC);
    }
}
