//! Links between Orgs. Each side keeps its own terms: who in the peer may
//! message it, which of its agents or groups they reach, and what it asks
//! of them. One side alone is a proposal; both sides make the link active.
//! Members read; admins propose, accept, edit, remove and block.

use crate::console::orgs::OrgStore;
use crate::console::orgs::screens::OrgScreensStore;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::audit::{Event, record};
use super::super::{
    Access, Caller, Reply, caller, console_store, fail, flatten, internal, now_secs,
};
use super::orgs::{fallback_name, org_label};
use crate::agent_identity::AGENT_DID_DOMAIN;
use crate::console::orgs::screens::OrgLink;
use crate::console::store::ConsoleStore;
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

pub const POLICY_OFF: &str = "off";
pub const POLICY_ASK: &str = "ask";
pub const POLICY_LINKED_ONLY: &str = "linked_only";
const WHO: [&str; 3] = ["agents", "humans", "both"];
const MAX_REACHABLE: usize = 20;
const MAX_REACHABLE_CHARS: usize = 60;
const MAX_ASK_CHARS: usize = 200;
const REFUSED: &str = "that Org does not accept link requests";

#[derive(Debug, Deserialize)]
pub struct PolicyBody {
    pub policy: String,
}

#[derive(Debug, Deserialize)]
pub struct TermsBody {
    pub who: String,
    #[serde(default)]
    pub reachable: Vec<String>,
    #[serde(default)]
    pub ask: String,
}

fn terms(link: Option<&OrgLink>) -> Value {
    link.map_or(Value::Null, |l| {
        json!({ "who": l.who, "reachable": l.reachable, "ask": l.ask, "updated_at": l.updated_at })
    })
}

fn status(mine: Option<&OrgLink>, theirs: Option<&OrgLink>) -> &'static str {
    match (mine.is_some(), theirs.is_some()) {
        (true, true) => "active",
        (true, false) => "waiting_for_them",
        _ => "needs_your_answer",
    }
}

/// A peer named by Org id or by its DID.
fn peer_id(raw: &str) -> String {
    let prefix = format!("did:web:{AGENT_DID_DOMAIN}:");
    raw.strip_prefix(&prefix).unwrap_or(raw).to_string()
}

async fn peer_label(ctx: &AuthCtx, store: &dyn ConsoleStore, peer: &str) -> Value {
    match org_label(ctx, store, peer).await {
        Ok(Some(v)) => v,
        _ => json!({ "id": peer, "name": peer, "did": Value::Null }),
    }
}

async fn link_event(ctx: &AuthCtx, me: &Caller, action: &str, peer: &str, detail: Value) {
    record(
        ctx,
        Event::new(&me.tenant_id, "org_link", action, &me.actor())
            .subject(peer)
            .detail(detail),
    )
    .await;
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(list_inner(&ctx, &keys, &headers).await)
}

async fn list_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap) -> Reply {
    let me = caller(headers, ctx, keys, Access::Member).await?;
    let store = console_store(ctx)?;
    let tenant = &me.tenant_id;
    let policy = store
        .inbound_policy(tenant)
        .await
        .map_err(|e| internal("inbound policy", e))?
        .unwrap_or_else(|| POLICY_ASK.to_string());
    let rows = store
        .links_touching(tenant)
        .await
        .map_err(|e| internal("list links", e))?;
    let mut peers: Vec<&str> = Vec::new();
    for r in &rows {
        let peer = if &r.tenant_id == tenant {
            &r.peer_id
        } else {
            &r.tenant_id
        };
        if !peers.contains(&peer.as_str()) {
            peers.push(peer);
        }
    }
    let mut links = Vec::with_capacity(peers.len());
    for peer in peers {
        if crate::console::tenancy::lifecycle_block(store.as_ref(), peer)
            .await
            .map_err(|e| internal("peer state", e))?
            .is_some()
        {
            continue;
        }
        let mine = rows
            .iter()
            .find(|r| &r.tenant_id == tenant && r.peer_id == peer);
        let theirs = rows
            .iter()
            .find(|r| r.tenant_id == peer && &r.peer_id == tenant);
        links.push(json!({
            "peer": peer_label(ctx, store.as_ref(), peer).await,
            "status": status(mine, theirs),
            "they_may_message_you": terms(mine),
            "you_may_message_them": terms(theirs),
        }));
    }
    let mut blocked = Vec::new();
    for (peer, at) in store
        .list_blocks(tenant)
        .await
        .map_err(|e| internal("list blocks", e))?
    {
        blocked.push(json!({
            "peer": peer_label(ctx, store.as_ref(), &peer).await,
            "blocked_at": at,
        }));
    }
    Ok(Json(json!({ "policy": policy, "links": links, "blocked": blocked })).into_response())
}

pub async fn set_policy(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<PolicyBody>,
) -> Response {
    flatten(
        async {
            let me = caller(&headers, &ctx, &keys, Access::Admin).await?;
            if ![POLICY_OFF, POLICY_ASK, POLICY_LINKED_ONLY].contains(&body.policy.as_str()) {
                return Err(fail(
                    StatusCode::BAD_REQUEST,
                    "policy must be off, ask or linked_only",
                ));
            }
            let store = console_store(&ctx)?;
            let now = now_secs();
            if !store
                .set_inbound_policy(&me.tenant_id, &body.policy)
                .await
                .map_err(|e| internal("set inbound policy", e))?
            {
                let name = fallback_name(&ctx, &me.tenant_id).await;
                store
                    .rename_org(&me.tenant_id, &name, now)
                    .await
                    .map_err(|e| internal("name tenant", e))?;
                store
                    .set_inbound_policy(&me.tenant_id, &body.policy)
                    .await
                    .map_err(|e| internal("set inbound policy", e))?;
            }
            let detail = json!({ "policy": body.policy });
            link_event(&ctx, &me, "org_link.policy", &me.tenant_id, detail).await;
            Ok(Json(json!({ "policy": body.policy })).into_response())
        }
        .await,
    )
}

fn valid_terms(body: TermsBody) -> Result<(String, Vec<String>, String), Box<Response>> {
    if !WHO.contains(&body.who.as_str()) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "who must be agents, humans or both",
        ));
    }
    let reachable: Vec<String> = body
        .reachable
        .iter()
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .collect();
    if reachable.len() > MAX_REACHABLE
        || reachable
            .iter()
            .any(|r| r.chars().count() > MAX_REACHABLE_CHARS)
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "reachable takes up to 20 names of up to 60 characters",
        ));
    }
    let ask = body.ask.trim().to_string();
    if ask.chars().count() > MAX_ASK_CHARS {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "ask must be at most 200 characters",
        ));
    }
    Ok((body.who, reachable, ask))
}

/// The peer, checked to exist and not to be this tenant.
async fn known_peer(
    ctx: &AuthCtx,
    store: &dyn ConsoleStore,
    me: &Caller,
    raw: &str,
) -> Result<String, Box<Response>> {
    let peer = peer_id(raw);
    if peer == me.tenant_id {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "an Org cannot link to itself",
        ));
    }
    if !peer.starts_with(crate::console::orgs::ORG_PREFIX)
        || org_label(ctx, store, &peer).await?.is_none()
    {
        return Err(fail(StatusCode::NOT_FOUND, "no such Org"));
    }
    Ok(peer)
}

/// Propose a link, accept one with this side's terms, or edit them.
pub async fn put_terms(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(raw): Path<String>,
    Json(body): Json<TermsBody>,
) -> Response {
    flatten(put_terms_inner(&ctx, &keys, &headers, &raw, body).await)
}

async fn put_terms_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    raw: &str,
    body: TermsBody,
) -> Reply {
    let me = caller(headers, ctx, keys, Access::Admin).await?;
    let (who, reachable, ask) = valid_terms(body)?;
    let store = console_store(ctx)?;
    let peer = known_peer(ctx, store.as_ref(), &me, raw).await?;
    let tenant = &me.tenant_id;
    let read = |e| internal("request block", e);
    if store.request_blocked(tenant, &peer).await.map_err(read)? {
        return Err(fail(StatusCode::CONFLICT, "unblock that Org first"));
    }
    if store.request_blocked(&peer, tenant).await.map_err(read)? {
        return Err(fail(StatusCode::FORBIDDEN, REFUSED));
    }
    let rows = store
        .links_touching(tenant)
        .await
        .map_err(|e| internal("list links", e))?;
    let mine = rows
        .iter()
        .find(|r| &r.tenant_id == tenant && r.peer_id == peer);
    let theirs = rows
        .iter()
        .find(|r| r.tenant_id == peer && &r.peer_id == tenant);
    if mine.is_none() && theirs.is_none() {
        let policy = store
            .inbound_policy(&peer)
            .await
            .map_err(|e| internal("inbound policy", e))?;
        if policy.as_deref().is_some_and(|p| p != POLICY_ASK) {
            return Err(fail(StatusCode::FORBIDDEN, REFUSED));
        }
    }
    let now = now_secs();
    let link = OrgLink {
        tenant_id: tenant.clone(),
        peer_id: peer.clone(),
        who,
        reachable,
        ask,
        created_by: me.user_id.clone(),
        created_at: mine.map_or(now, |m| m.created_at),
        updated_at: now,
    };
    store
        .put_link(&link)
        .await
        .map_err(|e| internal("put link", e))?;
    let action = match (mine.is_some(), theirs.is_some()) {
        (true, _) => "org_link.edit",
        (false, true) => "org_link.accept",
        (false, false) => "org_link.propose",
    };
    let detail = json!({ "who": link.who, "reachable": link.reachable, "ask": link.ask });
    link_event(ctx, &me, action, &peer, detail).await;
    let code = if mine.is_some() {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    let out = json!({
        "peer": peer_label(ctx, store.as_ref(), &peer).await,
        "status": status(Some(&link), theirs),
        "they_may_message_you": terms(Some(&link)),
        "you_may_message_them": terms(theirs),
    });
    Ok((code, Json(out)).into_response())
}

/// Withdraw a proposal, decline one, or revoke a link: both sides go.
pub async fn remove(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(raw): Path<String>,
) -> Response {
    flatten(undo(&ctx, &keys, &headers, &raw, "org_link.remove").await)
}

pub async fn unblock(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(raw): Path<String>,
) -> Response {
    flatten(undo(&ctx, &keys, &headers, &raw, "org_link.unblock").await)
}

async fn undo(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    raw: &str,
    action: &str,
) -> Reply {
    let me = caller(headers, ctx, keys, Access::Admin).await?;
    let peer = peer_id(raw);
    let store = console_store(ctx)?;
    if action == "org_link.unblock" {
        store
            .set_request_block(&me.tenant_id, &peer, false, now_secs())
            .await
            .map_err(|e| internal("unblock", e))?;
    } else if store
        .delete_link(&me.tenant_id, &peer)
        .await
        .map_err(|e| internal("delete link", e))?
        == 0
    {
        return Err(fail(StatusCode::NOT_FOUND, "no link with that Org"));
    }
    link_event(ctx, &me, action, &peer, Value::Null).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Block a peer: its link goes and it can no longer propose one.
pub async fn block(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(raw): Path<String>,
) -> Response {
    flatten(
        async {
            let me = caller(&headers, &ctx, &keys, Access::Admin).await?;
            let store = console_store(&ctx)?;
            let peer = known_peer(&ctx, store.as_ref(), &me, &raw).await?;
            store
                .set_request_block(&me.tenant_id, &peer, true, now_secs())
                .await
                .map_err(|e| internal("block", e))?;
            store
                .delete_link(&me.tenant_id, &peer)
                .await
                .map_err(|e| internal("delete link", e))?;
            link_event(&ctx, &me, "org_link.block", &peer, Value::Null).await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}
