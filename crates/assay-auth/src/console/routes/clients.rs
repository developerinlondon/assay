//! Connected OAuth and MCP clients, and disconnecting one. Disconnecting
//! revokes the refresh tokens the client holds for the owner's agents and
//! frees its slot under the per-owner cap; an access token already issued
//! lives out its short lifetime.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde_json::{Value, json};

use super::audit::{Event, record};
use super::{Access, Reply, fail, flatten, internal, now_secs, owner};
use crate::ctx::AuthCtx;
use crate::oidc_provider::mcp::McpProvider;
use crate::oidc_provider::mcp::connections::CIMD_CONNECTIONS_PER_OWNER;
use crate::state::AdminApiKeys;

fn provider(ctx: &AuthCtx) -> Result<&McpProvider, Box<Response>> {
    ctx.oidc_provider
        .as_ref()
        .and_then(|p| p.mcp.as_ref())
        .ok_or_else(|| {
            fail(
                StatusCode::NOT_FOUND,
                "OAuth for MCP clients is not configured",
            )
        })
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(list_inner(&ctx, &keys, &headers).await)
}

async fn list_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap) -> Reply {
    let owner = owner(headers, ctx, keys, Access::Admin).await?;
    let mcp = provider(ctx)?;
    let identity = crate::agent_identity::identity_store(ctx)?;
    let rows = mcp
        .store
        .list_connections(&owner.tenant_id, now_secs())
        .await
        .map_err(|e| internal("list connections", e))?;
    let clients = &ctx
        .oidc_provider
        .as_ref()
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "OAuth is not configured"))?
        .clients;
    let seen = match ctx.console.as_ref() {
        Some(store) => store
            .last_seen(&owner.tenant_id)
            .await
            .map_err(|e| internal("last seen", e))?,
        None => Vec::new(),
    };
    let mut out: Vec<Value> = Vec::with_capacity(rows.len());
    for c in &rows {
        let client = clients
            .get(&c.client_id)
            .await
            .map_err(|e| internal("look up client", e))?;
        let scopes = client
            .as_ref()
            .map(|cl| cl.default_scopes.clone())
            .unwrap_or_default();
        let name = client.map(|client| client.name);
        let last_used_at = c
            .instance_id
            .as_deref()
            .and_then(|id| seen.iter().find(|s| s.instance_id == id))
            .map(|s| s.last_seen_at);
        let agent = match c.instance_id.as_deref() {
            Some(id) => identity
                .get_instance(&owner.tenant_id, id)
                .await
                .map_err(|e| internal("look up agent", e))?
                .map(|i| json!({ "id": i.id, "did": i.did, "name": i.display_name, "status": i.status })),
            None => None,
        };
        out.push(json!({
            "client_id": c.client_id,
            "name": name,
            "kind": c.kind,
            "agent": agent,
            "live": c.live,
            "connected_at": c.created_at,
            "updated_at": c.updated_at,
            "scopes": scopes,
            "last_used_at": last_used_at,
        }));
    }
    let live_metadata_clients = rows.iter().filter(|c| c.live && c.kind == "cimd").count();
    Ok(Json(json!({
        "clients": out,
        "metadata_document_clients": { "live": live_metadata_clients, "cap": CIMD_CONNECTIONS_PER_OWNER },
    }))
    .into_response())
}

/// `client_id` is percent-encoded in the path: metadata-document clients
/// are URLs.
pub async fn disconnect(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(client_id): Path<String>,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Admin).await?;
            let mcp = provider(&ctx)?;
            let found = mcp
                .store
                .disconnect(&owner.tenant_id, &client_id)
                .await
                .map_err(|e| internal("disconnect client", e))?;
            if !found {
                return Err(fail(StatusCode::NOT_FOUND, "client not connected"));
            }
            record(
                &ctx,
                Event::new(
                    &owner.tenant_id,
                    "client",
                    "oauth.client.disconnect",
                    &owner.actor(),
                )
                .subject(&client_id),
            )
            .await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}
