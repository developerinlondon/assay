//! Remove a revoked agent for good: `POST /agent-instances/{id}/remove`
//! returns a confirm token, `.../remove/confirm` spends it. The instance
//! stays as a `removed` tombstone so its slug and DID are never issued
//! again; everything else about it is purged.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde_json::json;

use super::super::tenant::danger::{CONFIRM_PREFIX, CONFIRM_TTL_SECS, ConfirmBody};
use super::super::{Access, Reply, console_store, fail, flatten, internal, now_secs, owner};
use crate::agent_lifecycle::proof::sha256_hex;
use crate::console::tenancy_store::Confirmation;
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

pub const REMOVE_AGENT: &str = "remove-agent";

pub async fn request(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(request_inner(&ctx, &keys, &headers, &id).await)
}

async fn revoked_instance(
    ctx: &AuthCtx,
    tenant: &str,
    id: &str,
) -> Result<crate::store::AgentInstance, Box<Response>> {
    let store = crate::agent_identity::identity_store(ctx)?;
    let inst = store
        .get_instance(tenant, id)
        .await
        .map_err(|e| internal("get instance", e))?
        .filter(|i| i.status != crate::store::STATUS_REMOVED)
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "instance not found"))?;
    if inst.status != "revoked" {
        return Err(fail(
            StatusCode::CONFLICT,
            "only a revoked agent can be removed; revoke it first",
        ));
    }
    Ok(inst)
}

async fn request_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap, id: &str) -> Reply {
    let owner = owner(headers, ctx, keys, Access::Owner).await?;
    let inst = revoked_instance(ctx, &owner.tenant_id, id).await?;
    let token = format!(
        "{CONFIRM_PREFIX}{}",
        data_encoding::BASE64URL_NOPAD.encode(&crate::agent_identity::random_bytes::<24>())
    );
    let now = now_secs();
    console_store(ctx)?
        .create_confirmation(&Confirmation {
            token_hash: sha256_hex(&token),
            tenant_id: owner.tenant_id.clone(),
            user_id: owner.user_id.clone(),
            action: REMOVE_AGENT.to_string(),
            params: json!({ "instance_id": inst.id }),
            created_at: now,
            expires_at: now + CONFIRM_TTL_SECS,
        })
        .await
        .map_err(|e| internal("store confirmation", e))?;
    let mut r = Json(json!({
        "action": REMOVE_AGENT,
        "instance_id": inst.id,
        "did": inst.did,
        "confirm_token": token,
        "expires_at": now + CONFIRM_TTL_SECS,
    }))
    .into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(r)
}

pub async fn confirm(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ConfirmBody>,
) -> Response {
    flatten(confirm_inner(&ctx, &keys, &headers, &id, body).await)
}

async fn confirm_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
    body: ConfirmBody,
) -> Reply {
    let owner = owner(headers, ctx, keys, Access::Owner).await?;
    let refused = || {
        fail(
            StatusCode::FORBIDDEN,
            "confirm token invalid, expired, used, or issued for another agent",
        )
    };
    let spent = console_store(ctx)?
        .consume_confirmation(
            &sha256_hex(body.confirm_token.trim()),
            &owner.tenant_id,
            &owner.user_id,
            REMOVE_AGENT,
            now_secs(),
        )
        .await
        .map_err(|e| internal("consume confirmation", e))?
        .ok_or_else(refused)?;
    if spent.params["instance_id"].as_str() != Some(id) {
        return Err(refused());
    }
    let store = crate::agent_identity::identity_store(ctx)?;
    let removed = store
        .remove_instance(&owner.tenant_id, id, now_secs())
        .await
        .map_err(|e| internal("remove instance", e))?
        .ok_or_else(|| {
            fail(
                StatusCode::CONFLICT,
                "only a revoked agent can be removed; revoke it first",
            )
        })?;
    crate::agent_lifecycle::record_event(
        store.as_ref(),
        &removed,
        "agent.removed",
        &owner.actor(),
        json!({}),
    )
    .await;
    console_store(ctx)?
        .delete_member(&owner.tenant_id, &removed.did)
        .await
        .map_err(|e| internal("drop agent role", e))?;
    crate::console::routes::perm::reports::reparent_on_removal(ctx, &owner.tenant_id, &removed.did)
        .await?;
    let cleanup = match clean_up(ctx, store.as_ref(), &removed).await {
        Ok(()) => "done",
        Err(e) => {
            tracing::warn!(?e, did = %removed.did, "agent data cleanup failed; retried hourly");
            "pending"
        }
    };
    Ok(
        Json(json!({ "did": removed.did, "status": removed.status, "data_cleanup": cleanup }))
            .into_response(),
    )
}

const DATA_PURGED: &str = "agent.data_purged";
/// Keep in step with the ordering in `REMOVED_WITHOUT_EVENT`.
const DATA_PURGE_FAILED: &str = "agent.data_purge_failed";

/// Run every data hook for a removed agent and mark it done. The hooks are
/// idempotent, so a retry after a lost mark only repeats the work.
async fn clean_up(
    ctx: &AuthCtx,
    store: &dyn crate::store::AgentIdentityStore,
    removed: &crate::store::AgentInstance,
) -> anyhow::Result<()> {
    if let Err(e) = ctx
        .data_hooks
        .agent_removed(&removed.tenant_id, &removed.did)
        .await
    {
        crate::agent_lifecycle::record_event(
            store,
            removed,
            DATA_PURGE_FAILED,
            "system",
            json!({}),
        )
        .await;
        return Err(e);
    }
    crate::agent_lifecycle::record_event(store, removed, DATA_PURGED, "system", json!({})).await;
    Ok(())
}

/// Clean up removed agents whose data hooks have not yet succeeded.
/// Returns how many were cleaned; every one is tried before the first
/// failure is returned.
pub async fn retry_cleanup(ctx: &AuthCtx) -> anyhow::Result<usize> {
    retry_cleanup_limited(ctx, 500).await
}

/// [`retry_cleanup`] over at most `limit` removals per call, those
/// attempted least recently first.
pub async fn retry_cleanup_limited(ctx: &AuthCtx, limit: i64) -> anyhow::Result<usize> {
    let Some(store) = ctx.agent_identity.clone() else {
        return Ok(0);
    };
    let mut cleaned = 0;
    let mut failed = None;
    for did in store.removed_without_event(DATA_PURGED, limit).await? {
        let Some(removed) = store.get_instance_by_did(&did).await? else {
            continue;
        };
        match clean_up(ctx, store.as_ref(), &removed).await {
            Ok(()) => cleaned += 1,
            Err(e) => failed = Some(e),
        }
    }
    failed.map_or(Ok(cleaned), Err)
}
