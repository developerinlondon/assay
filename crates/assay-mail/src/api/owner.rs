//! The tenant owner's read-only view of its own agents' mail: inboxes,
//! threads, single messages and unread counts. Nothing here marks a message
//! read or acks it; that stays with the agent.

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Json, Response};
use serde_json::{Value, json};

use assay_auth::AuthCtx;
use assay_auth::console::routes::audit::{Event, record};
use assay_auth::console::routes::{Access, Caller, Scope, caller};
use assay_auth::state::AdminApiKeys;
use assay_auth::store::AgentInstance;

use super::envelope::envelope;
use super::error::{ApiError, api_error, internal};
use super::flatten;
use super::read::{InboxQuery, inbox_as, visible_message};
use crate::ids::{is_ulid, now_secs};
use crate::principal::{Principal, PrincipalCache, PrincipalKind};
use crate::types::{MailCtx, View};

const VIEW_AUDIT_WINDOW_SECS: f64 = 3600.0;

pub(super) async fn agent_of(
    auth: &AuthCtx,
    owner: &Caller,
    instance_id: &str,
) -> Result<AgentInstance, Box<Response>> {
    let identity = assay_auth::agent_identity::identity_store(auth)?;
    identity
        .get_instance(&owner.tenant_id, instance_id)
        .await
        .map_err(|e| internal("look up agent", &e))?
        .ok_or_else(|| api_error(ApiError::NotFound, "agent not found"))
}

fn as_principal(i: &AgentInstance) -> Principal {
    Principal {
        did: i.did.clone(),
        tenant_id: i.tenant_id.clone(),
        kind: PrincipalKind::Agent,
        name: i.display_name.clone(),
    }
}

/// One collapsed row per agent and hour, so browsing does not flood the feed.
async fn viewed(auth: &AuthCtx, owner: &Caller, agent: &AgentInstance) {
    record(
        auth,
        Event::new(
            &owner.tenant_id,
            "message",
            "mail.owner_view",
            &owner.actor(),
        )
        .agent(&agent.did)
        .collapse(&format!("owner_view:{}", agent.id), VIEW_AUDIT_WINDOW_SECS),
    )
    .await;
}

async fn resolve(
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    instance_id: &str,
) -> Result<(Caller, AgentInstance), Box<Response>> {
    let owner = caller(headers, auth, keys, Access::Manage(Scope::MailRead)).await?;
    let agent = agent_of(auth, &owner, instance_id).await?;
    viewed(auth, &owner, &agent).await;
    Ok((owner, agent))
}

pub(super) async fn inbox(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(instance_id): Path<String>,
    Query(query): Query<InboxQuery>,
) -> Response {
    flatten(
        async {
            let (_, agent) = resolve(&auth, &keys, &headers, &instance_id).await?;
            inbox_as(&ctx, &as_principal(&agent), query, View::Owner).await
        }
        .await,
    )
}

pub(super) async fn thread(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path((instance_id, thread_id)): Path<(String, String)>,
) -> Response {
    flatten(
        async {
            let (_, agent) = resolve(&auth, &keys, &headers, &instance_id).await?;
            let rows = if is_ulid(&thread_id) {
                ctx.store
                    .thread(&thread_id, &agent.did, now_secs(), View::Owner)
                    .await
                    .map_err(|e| internal("load thread", &e))?
            } else {
                Vec::new()
            };
            if rows.is_empty() {
                return Err(api_error(ApiError::NotFound, "thread not found"));
            }
            let mut cache = PrincipalCache::default();
            let mut messages = Vec::with_capacity(rows.len());
            for stored in &rows {
                messages.push(envelope(&auth, &mut cache, stored).await);
            }
            Ok(Json(
                json!({ "thread_id": thread_id, "agent_did": agent.did, "messages": messages }),
            )
            .into_response())
        }
        .await,
    )
}

pub(super) async fn message(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path((instance_id, id)): Path<(String, String)>,
) -> Response {
    flatten(
        async {
            let (_, agent) = resolve(&auth, &keys, &headers, &instance_id).await?;
            let stored = visible_message(&ctx, &as_principal(&agent), &id, View::Owner).await?;
            let mut cache = PrincipalCache::default();
            Ok(Json(envelope(&auth, &mut cache, &stored).await).into_response())
        }
        .await,
    )
}

/// Unread count per agent of the tenant, for the dashboard and the Agents
/// table. Revoked agents are listed too: their mail is still the owner's.
pub(super) async fn unread(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &auth, &keys, Access::Manage(Scope::MailRead)).await?;
            let identity = assay_auth::agent_identity::identity_store(&auth)?;
            let agents = identity
                .list_instances(&owner.tenant_id, None)
                .await
                .map_err(|e| internal("list agents", &e))?;
            let now = now_secs();
            let mut rows: Vec<Value> = Vec::with_capacity(agents.len());
            let mut total = 0;
            for a in &agents {
                let n = ctx
                    .store
                    .unread_count(&a.did, now)
                    .await
                    .map_err(|e| internal("count unread", &e))?;
                total += n;
                rows.push(json!({ "instance_id": a.id, "did": a.did, "name": a.display_name, "unread": n }));
            }
            Ok(Json(json!({ "agents": rows, "total_unread": total })).into_response())
        }
        .await,
    )
}
