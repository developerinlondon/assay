//! Connected OAuth and MCP clients, and disconnecting one. Disconnecting
//! revokes the refresh tokens the client holds for the owner's agents and
//! frees its slot under the per-owner cap; an access token already issued
//! lives out its short lifetime.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde_json::{Value, json};

use super::audit::{Event, record};
use super::{Access, Reply, caller, fail, flatten, internal, now_secs};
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
    let owner = caller(headers, ctx, keys, Access::Admin).await?;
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
            let owner = caller(&headers, &ctx, &keys, Access::Admin).await?;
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

/// Device codes the signed-in owner opened and has not decided: what the
/// Connect page lists under "Waiting for consent". A code is claimed by the
/// first owner who opens it, so no other tenant sees it here.
pub async fn pending(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Admin).await?;
            let mcp = provider(&ctx)?;
            let clients = &ctx
                .oidc_provider
                .as_ref()
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "OAuth is not configured"))?
                .clients;
            let rows = mcp
                .store
                .claimed_devices(&owner.user_id, now_secs())
                .await
                .map_err(|e| internal("list pending connections", e))?;
            let mut out: Vec<Value> = Vec::with_capacity(rows.len());
            for (g, claimed_at) in rows {
                let name = clients
                    .get(&g.client_id)
                    .await
                    .map_err(|e| internal("look up client", e))?
                    .map(|c| c.name)
                    .unwrap_or_else(|| g.client_id.clone());
                out.push(json!({
                    "id": g.user_code,
                    "name": name,
                    "client_id": g.client_id,
                    "scopes": g.scopes,
                    "requested_at": g.created_at,
                    "opened_at": claimed_at,
                    "expires_at": g.expires_at,
                }));
            }
            Ok(Json(json!({ "pending": out })).into_response())
        }
        .await,
    )
}

/// Approve (stamping a new agent instance named after the client) or deny a
/// pending device code the owner opened.
pub async fn decide_pending(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path((id, verb)): Path<(String, String)>,
) -> Response {
    flatten(
        async {
            if verb != "approve" && verb != "deny" {
                return Err(fail(StatusCode::NOT_FOUND, "unknown decision"));
            }
            let owner = caller(&headers, &ctx, &keys, Access::Admin).await?;
            let mcp = provider(&ctx)?;
            let rows = mcp
                .store
                .claimed_devices(&owner.user_id, now_secs())
                .await
                .map_err(|e| internal("list pending connections", e))?;
            let Some((grant, _)) = rows.into_iter().find(|(g, _)| g.user_code == id) else {
                return Err(fail(StatusCode::NOT_FOUND, "no such pending connection"));
            };
            let clients = &ctx
                .oidc_provider
                .as_ref()
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "OAuth is not configured"))?
                .clients;
            let name = clients
                .get(&grant.client_id)
                .await
                .map_err(|e| internal("look up client", e))?
                .map(|c| c.name)
                .unwrap_or_else(|| "Agent".to_string());
            let allow = verb == "approve";
            let epoch = ctx
                .users
                .auth_epoch(&owner.user_id)
                .await
                .ok()
                .flatten()
                .ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "no active session"))?;
            let decided = crate::oidc_provider::mcp::device::decide_grant(
                &ctx,
                (
                    &owner.user_id,
                    ctx.organisation_only().then_some(owner.tenant_id.as_str()),
                ),
                epoch,
                &grant,
                &grant.user_code,
                allow,
                crate::oidc_provider::mcp::grant::AgentChoice::New { name },
            )
            .await
            .map_err(|(status, msg)| fail(status, &msg))?;
            record(
                &ctx,
                Event::new(
                    &owner.tenant_id,
                    "agent",
                    if allow {
                        "connect.approved"
                    } else {
                        "connect.denied"
                    },
                    &owner.actor(),
                )
                .subject(&grant.client_id),
            )
            .await;
            let did = match decided {
                crate::oidc_provider::mcp::device::Decided::Approved(did) => Some(did),
                crate::oidc_provider::mcp::device::Decided::Denied => None,
            };
            Ok(Json(json!({ "approved": allow, "did": did })).into_response())
        }
        .await,
    )
}
