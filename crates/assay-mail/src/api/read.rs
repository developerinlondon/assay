//! Inbox, single-message read, ack, thread and directory.

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use assay_auth::AuthCtx;
use assay_auth::state::AdminApiKeys;

use super::envelope::{envelope, summary};
use super::error::{ApiError, api_error, internal};
use super::flatten;
use crate::events::{ACKED, READ, publish};
use crate::ids::{is_ulid, now_secs};
use crate::principal::{
    Principal, PrincipalCache, authorize_send, caller_principal, granted_dids, resolve_did,
    tenant_principals,
};
use crate::types::{AuditEntry, InboxCursor, MailCtx, STATE_ACKED, Stored, inbox_rank};

const DEFAULT_PAGE: i64 = 50;

/// The message if `viewer` sent or received it and it has not expired.
/// Anyone else gets the same 404 as a missing id, so ids leak nothing.
pub(super) async fn visible_message(
    ctx: &MailCtx,
    viewer: &Principal,
    id: &str,
) -> Result<Stored, Box<Response>> {
    let not_found = || api_error(ApiError::NotFound, "message not found");
    if !is_ulid(id) {
        return Err(not_found());
    }
    let stored = ctx
        .store
        .get_message(id)
        .await
        .map_err(|e| internal("load message", &e))?
        .ok_or_else(not_found)?;
    let m = &stored.message;
    let participant = m.sender_did == viewer.did || m.recipient_did == viewer.did;
    let expired = m.expires_at.is_some_and(|t| t <= now_secs());
    if participant && !expired {
        Ok(stored)
    } else {
        Err(not_found())
    }
}

async fn record(ctx: &MailCtx, actor: &Principal, action: &str, message_id: &str) {
    let entry = AuditEntry {
        actor_did: &actor.did,
        action,
        message_id: Some(message_id),
        detail: json!({}),
    };
    if let Err(e) = ctx.store.audit(&entry).await {
        tracing::warn!(error = %e, action, "mail: could not write audit row");
    }
}

pub(super) async fn get_message(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(get_message_inner(&ctx, &auth, &keys, &headers, &id).await)
}

async fn get_message_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
) -> Result<Response, Box<Response>> {
    let viewer = caller_principal(headers, auth, keys).await?;
    message_as(ctx, auth, &viewer, id).await
}

/// One message for `viewer`; the recipient's first read marks it read.
pub(crate) async fn message_as(
    ctx: &MailCtx,
    auth: &AuthCtx,
    viewer: &Principal,
    id: &str,
) -> Result<Response, Box<Response>> {
    let mut stored = visible_message(ctx, viewer, id).await?;
    if stored.message.recipient_did == viewer.did {
        let now = now_secs();
        let moved = ctx
            .store
            .mark_read(id, &viewer.did, now)
            .await
            .map_err(|e| internal("mark read", &e))?;
        if moved {
            stored.delivery.state = crate::types::STATE_READ.to_string();
            stored.delivery.read_at = Some(now);
            record(ctx, viewer, "read", id).await;
            publish(ctx, READ, &stored.message).await;
        }
    }
    Ok(Json(envelope(auth, &mut PrincipalCache::default(), &stored).await).into_response())
}

pub(super) async fn ack(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(ack_inner(&ctx, &auth, &keys, &headers, &id).await)
}

async fn ack_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
) -> Result<Response, Box<Response>> {
    let caller = caller_principal(headers, auth, keys).await?;
    ack_as(ctx, &caller, id).await
}

pub(crate) async fn ack_as(
    ctx: &MailCtx,
    caller: &Principal,
    id: &str,
) -> Result<Response, Box<Response>> {
    let stored = visible_message(ctx, caller, id).await?;
    if stored.message.recipient_did != caller.did {
        return Err(api_error(
            ApiError::Forbidden,
            "only the recipient can ack a message",
        ));
    }
    let now = now_secs();
    let moved = ctx
        .store
        .ack(id, &caller.did, now)
        .await
        .map_err(|e| internal("ack", &e))?;
    if moved {
        record(ctx, caller, "ack", id).await;
        publish(ctx, ACKED, &stored.message).await;
    }
    let acked_at = if moved {
        Some(now)
    } else {
        stored.delivery.acked_at
    };
    Ok(Json(json!({ "id": id, "state": STATE_ACKED, "acked_at": acked_at })).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub struct InboxQuery {
    pub(crate) limit: Option<i64>,
    pub(crate) cursor: Option<String>,
}

pub(super) async fn inbox(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(query): Query<InboxQuery>,
) -> Response {
    flatten(inbox_inner(&ctx, &auth, &keys, &headers, query).await)
}

async fn inbox_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    query: InboxQuery,
) -> Result<Response, Box<Response>> {
    let caller = caller_principal(headers, auth, keys).await?;
    inbox_as(ctx, &caller, query).await
}

pub(crate) async fn inbox_as(
    ctx: &MailCtx,
    caller: &Principal,
    query: InboxQuery,
) -> Result<Response, Box<Response>> {
    let cursor = match query.cursor.as_deref() {
        Some(raw) => Some(
            InboxCursor::decode(raw)
                .ok_or_else(|| api_error(ApiError::BadRequest, "malformed cursor"))?,
        ),
        None => None,
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_PAGE)
        .clamp(1, ctx.limits.max_page_size);
    // One extra row tells us whether another page exists.
    let mut rows = ctx
        .store
        .inbox(&caller.did, cursor.as_ref(), limit + 1, now_secs())
        .await
        .map_err(|e| internal("load inbox", &e))?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next_cursor = rows.last().filter(|_| has_more).map(|last| {
        InboxCursor {
            rank: inbox_rank(&last.delivery.state),
            id: last.message.id.clone(),
        }
        .encode()
    });
    let unread_count = ctx
        .store
        .unread_count(&caller.did, now_secs())
        .await
        .map_err(|e| internal("count unread", &e))?;
    let messages: Vec<Value> = rows.iter().map(summary).collect();
    Ok(Json(json!({
        "messages": messages,
        "next_cursor": next_cursor,
        "unread_count": unread_count,
    }))
    .into_response())
}

pub(super) async fn thread(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(thread_inner(&ctx, &auth, &keys, &headers, &id).await)
}

async fn thread_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
) -> Result<Response, Box<Response>> {
    let caller = caller_principal(headers, auth, keys).await?;
    let rows = if is_ulid(id) {
        ctx.store
            .thread(id, &caller.did, now_secs())
            .await
            .map_err(|e| internal("load thread", &e))?
    } else {
        Vec::new()
    };
    if rows.is_empty() {
        return Err(api_error(ApiError::NotFound, "thread not found"));
    }
    let mut messages = Vec::with_capacity(rows.len());
    let mut cache = PrincipalCache::default();
    for stored in &rows {
        messages.push(envelope(auth, &mut cache, stored).await);
    }
    Ok(Json(json!({ "thread_id": id, "messages": messages })).into_response())
}

pub(super) async fn directory(
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(directory_inner(&auth, &keys, &headers).await)
}

fn entry(principal: &Principal, via: &str) -> Value {
    json!({
        "did": principal.did,
        "name": principal.name,
        "kind": principal.kind_str(),
        "tenant_id": principal.tenant_id,
        "via": via,
    })
}

async fn directory_inner(
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
) -> Result<Response, Box<Response>> {
    let caller = caller_principal(headers, auth, keys).await?;
    directory_as(auth, &caller).await
}

pub(crate) async fn directory_as(
    auth: &AuthCtx,
    caller: &Principal,
) -> Result<Response, Box<Response>> {
    let mut principals = Vec::new();
    let mut seen = vec![caller.did.clone()];
    for peer in tenant_principals(auth, &caller.tenant_id)
        .await
        .map_err(|e| internal("list tenant principals", &e))?
    {
        if peer.did == caller.did {
            continue;
        }
        match authorize_send(auth, caller, &peer).await {
            Ok(Some(grant)) => {
                seen.push(peer.did.clone());
                principals.push(entry(&peer, grant.as_str()));
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(error = %e, "mail directory: grant check failed; peer skipped")
            }
        }
    }
    for did in granted_dids(auth, caller).await {
        if seen.contains(&did) {
            continue;
        }
        if let Ok(Some(peer)) = resolve_did(auth, &did).await {
            seen.push(peer.did.clone());
            principals.push(entry(&peer, "tuple"));
        }
    }
    Ok(Json(json!({ "principals": principals })).into_response())
}
