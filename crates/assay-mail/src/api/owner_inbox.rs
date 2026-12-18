//! The tenant-wide inbox: every message sent to an agent or person of the
//! tenant, with how it is delivered, plus one message and one thread with
//! their delivery attempts. Read-only; nothing here marks mail read.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use assay_auth::AuthCtx;
use assay_auth::console::routes::audit::{Event, record};
use assay_auth::console::routes::{Access, Scope, caller};
use assay_auth::state::AdminApiKeys;

use super::envelope::envelope;
use super::error::{ApiError, api_error, internal};
use super::flatten;
use super::owner_common::{MODES, Party, party_of, tenant_parties};
use super::read::{AckBody, ack_as};
use crate::ids::{is_ulid, now_secs};
use crate::principal::{PrincipalCache, authorize_send, resolve_did};
use crate::store::{Folder, InboxFilter, JobAttempt, OwnerRow};
use crate::types::MailCtx;

const DEFAULT_LIMIT: i64 = 25;
const MAX_LIMIT: i64 = 100;
const MAX_QUERY_CHARS: usize = 200;

#[derive(Debug, Default, Deserialize)]
pub struct Params {
    folder: Option<String>,
    recipient: Option<String>,
    mode: Option<String>,
    q: Option<String>,
    before: Option<String>,
    limit: Option<i64>,
}

fn bad(message: &str) -> Box<Response> {
    api_error(ApiError::BadRequest, message)
}

fn like_pattern(q: &str) -> String {
    format!("%{}%", q.trim().to_lowercase())
}

fn party_json(p: &Party, tenant_id: &str, party_tenant: &str) -> Value {
    let mut v = p.json();
    v["tenant_id"] = json!(party_tenant);
    v["same_tenant"] = json!(party_tenant == tenant_id);
    v
}

fn row_json(
    row: &OwnerRow,
    tenant_id: &str,
    sender: &Party,
    recipient: &Party,
    mode: &str,
) -> Value {
    json!({
        "id": row.id,
        "thread_id": row.thread_id,
        "subject": row.subject,
        "snippet": row.snippet,
        "created_at": row.created_at,
        "unread": row.read_state == "unread",
        "read_state": row.read_state,
        "sender": party_json(sender, tenant_id, &row.sender_tenant_id),
        "recipient": party_json(recipient, tenant_id, &row.recipient_tenant_id),
        "delivery": { "mode": mode, "state": row.delivery_state, "held": row.held },
    })
}

pub(super) async fn inbox(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(params): Query<Params>,
) -> Response {
    flatten(inbox_inner(&ctx, &auth, &keys, &headers, params).await)
}

async fn inbox_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    params: Params,
) -> Result<Response, Box<Response>> {
    let owner = caller(headers, auth, keys, Access::Manage(Scope::MailRead)).await?;
    let folder = match params.folder.as_deref() {
        None | Some("") => Folder::All,
        Some(raw) => Folder::parse(raw).ok_or_else(|| bad("unknown folder"))?,
    };
    if let Some(m) = params.mode.as_deref()
        && !MODES.contains(&m)
    {
        return Err(bad("mode must be push, wake or pull"));
    }
    let q = params.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
    if q.is_some_and(|q| q.chars().count() > MAX_QUERY_CHARS) {
        return Err(bad("search is too long"));
    }
    if params.before.as_deref().is_some_and(|b| !is_ulid(b)) {
        return Err(bad("malformed before"));
    }
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let now = now_secs();
    let filter = InboxFilter {
        tenant_id: &owner.tenant_id,
        folder,
        recipient_did: params.recipient.as_deref().filter(|r| !r.is_empty()),
        mode: params.mode.as_deref().filter(|m| !m.is_empty()),
        pattern: q.map(like_pattern),
        before: params.before.as_deref().filter(|b| !b.is_empty()),
        limit: limit + 1,
        now,
    };
    let mut rows = ctx
        .store
        .owner_inbox(&filter)
        .await
        .map_err(|e| internal("load inbox", &e))?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let counts = ctx
        .store
        .owner_counts(&owner.tenant_id, now)
        .await
        .map_err(|e| internal("count inbox", &e))?;
    let unread: HashMap<String, i64> = ctx
        .store
        .owner_unread_by_recipient(&owner.tenant_id)
        .await
        .map_err(|e| internal("count unread", &e))?
        .into_iter()
        .collect();
    let (_, parties) = tenant_parties(auth, &owner).await?;
    let known: HashMap<String, Party> =
        parties.iter().map(|p| (p.did.clone(), p.clone())).collect();
    let settings = ctx
        .store
        .list_delivery_settings(&owner.tenant_id)
        .await
        .map_err(|e| internal("list delivery settings", &e))?;
    let mut cache = PrincipalCache::default();
    let mut messages = Vec::with_capacity(rows.len());
    for row in &rows {
        let sender = party_of(auth, &mut cache, &known, &row.sender_did).await;
        let recipient = party_of(auth, &mut cache, &known, &row.recipient_did).await;
        let mode = row.mode.clone().unwrap_or_else(|| {
            settings
                .iter()
                .find(|s| s.did == row.recipient_did)
                .map_or("pull", |s| s.mode.as_str())
                .to_string()
        });
        messages.push(row_json(row, &owner.tenant_id, &sender, &recipient, &mode));
    }
    let recipients: Vec<Value> = parties
        .iter()
        .filter(|p| p.status == "active")
        .map(|p| {
            let mut v = p.json();
            v["unread"] = json!(unread.get(&p.did).copied().unwrap_or(0));
            v
        })
        .collect();
    Ok(Json(json!({
        "messages": messages,
        "next_before": more.then(|| rows.last().map(|r| r.id.clone())).flatten(),
        "counts": {
            "all": counts.all,
            "unread": counts.unread,
            "waiting": counts.waiting,
            "failed": counts.failed,
            "cross_tenant": counts.cross_tenant,
        },
        "recipients": recipients,
    }))
    .into_response())
}

/// The steps a message went through on its way to the recipient, as the
/// message page lists them.
fn attempts(row: &OwnerRow, recipient: &Party, mode: &str, jobs: &[JobAttempt]) -> Vec<Value> {
    let same_tenant = row.sender_tenant_id == row.recipient_tenant_id;
    let mut out: Vec<(&str, &str, String, f64)> = Vec::new();
    match mode {
        "wake" => {
            let (result, detail) = match (row.held, same_tenant) {
                (true, true) => ("held", "Wake is off for this contact"),
                (true, false) => ("held", "Other tenant, wake is off for this contact"),
                (false, true) => ("ok", "Same tenant, wake allowed"),
                (false, false) => ("ok", "Other tenant, wake allowed for this contact"),
            };
            out.push(("wake", result, detail.to_string(), row.created_at));
        }
        "push" => out.push((
            "push",
            "ok",
            "Queued for the endpoint".into(),
            row.created_at,
        )),
        _ => out.push((
            "store",
            "ok",
            format!("Stored; {} pulls it", recipient.name),
            row.created_at,
        )),
    }
    for job in jobs {
        let (result, detail) = match (job.state.as_str(), job.attempts) {
            ("delivered", _) => ("ok", "Endpoint accepted it".to_string()),
            ("dead", _) => (
                "failed",
                job.last_error.clone().unwrap_or_else(|| "Gave up".into()),
            ),
            (_, 0) => ("waiting", "Waiting to be sent".to_string()),
            _ => (
                "retrying",
                job.last_error.clone().unwrap_or_else(|| "Retrying".into()),
            ),
        };
        let step = if job.event == "wake.requested" {
            "run"
        } else {
            "send"
        };
        out.push((step, result, detail, job.updated_at));
    }
    if let Some(at) = row.read_at {
        out.push(("read", "ok", format!("{} read it", recipient.name), at));
    }
    if let Some(at) = row.acked_at {
        out.push((
            "ack",
            "ok",
            format!("{} acknowledged it", recipient.name),
            at,
        ));
    }
    out.into_iter()
        .enumerate()
        .map(|(i, (step, result, detail, at))| {
            json!({ "step": i + 1, "kind": step, "result": result, "detail": detail, "at": at })
        })
        .collect()
}

pub(super) async fn message(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(message_inner(&ctx, &auth, &keys, &headers, &id).await)
}

async fn message_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
) -> Result<Response, Box<Response>> {
    let owner = caller(headers, auth, keys, Access::Manage(Scope::MailRead)).await?;
    let not_found = || api_error(ApiError::NotFound, "message not found");
    if !is_ulid(id) {
        return Err(not_found());
    }
    let now = now_secs();
    let row = ctx
        .store
        .owner_row(&owner.tenant_id, id, now)
        .await
        .map_err(|e| internal("load message", &e))?
        .ok_or_else(not_found)?;
    let stored = ctx
        .store
        .get_message(id)
        .await
        .map_err(|e| internal("load message", &e))?
        .ok_or_else(not_found)?;
    let (instances, parties) = tenant_parties(auth, &owner).await?;
    let known: HashMap<String, Party> =
        parties.iter().map(|p| (p.did.clone(), p.clone())).collect();
    let mut cache = PrincipalCache::default();
    let sender = party_of(auth, &mut cache, &known, &row.sender_did).await;
    let recipient = party_of(auth, &mut cache, &known, &row.recipient_did).await;
    let mode = match row.mode.clone() {
        Some(m) => m,
        None => ctx
            .store
            .get_delivery_settings(&row.recipient_did)
            .await
            .map_err(|e| internal("load delivery settings", &e))?
            .map_or("pull".to_string(), |s| s.mode),
    };
    let jobs = ctx
        .store
        .message_jobs(id)
        .await
        .map_err(|e| internal("load delivery jobs", &e))?;
    let grant = match (
        cache.principal(auth, &row.sender_did).await,
        cache.principal(auth, &row.recipient_did).await,
    ) {
        (Some(s), Some(r)) => authorize_send(auth, &s, &r)
            .await
            .map_err(|e| internal("check message grant", &e))?
            .map(|g| g.as_str()),
        _ => None,
    };
    let sender_key = instances
        .iter()
        .find(|i| i.did == row.sender_did)
        .map(|i| i.public_key.clone());
    let envelope = envelope(auth, &mut cache, &stored).await;
    Ok(Json(json!({
        "message": envelope,
        "sender": party_json(&sender, &owner.tenant_id, &row.sender_tenant_id),
        "recipient": party_json(&recipient, &owner.tenant_id, &row.recipient_tenant_id),
        "grant": { "relation": "message.send", "result": if grant.is_some() { "allow" } else { "deny" }, "via": grant },
        "signature": {
            "verified": true,
            "algorithm": "Ed25519",
            "public_key": sender_key,
            "verified_at": row.created_at,
        },
        "delivery": {
            "mode": mode,
            "state": row.delivery_state,
            "held": row.held,
            "read_at": row.read_at,
            "acked_at": row.acked_at,
            "attempts": attempts(&row, &recipient, &mode, &jobs),
        },
    }))
    .into_response())
}

pub(super) async fn thread(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(thread_id): Path<String>,
) -> Response {
    flatten(thread_inner(&ctx, &auth, &keys, &headers, &thread_id).await)
}

async fn thread_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    thread_id: &str,
) -> Result<Response, Box<Response>> {
    let owner = caller(headers, auth, keys, Access::Manage(Scope::MailRead)).await?;
    let now = now_secs();
    let ids = if is_ulid(thread_id) {
        ctx.store
            .tenant_thread_ids(&owner.tenant_id, thread_id, now)
            .await
            .map_err(|e| internal("load thread", &e))?
    } else {
        Vec::new()
    };
    if ids.is_empty() {
        return Err(api_error(ApiError::NotFound, "thread not found"));
    }
    let (_, parties) = tenant_parties(auth, &owner).await?;
    let known: HashMap<String, Party> =
        parties.iter().map(|p| (p.did.clone(), p.clone())).collect();
    let mut cache = PrincipalCache::default();
    let mut messages = Vec::with_capacity(ids.len());
    for id in &ids {
        let Some(stored) = ctx
            .store
            .get_message(id)
            .await
            .map_err(|e| internal("load thread message", &e))?
        else {
            continue;
        };
        let row = ctx
            .store
            .owner_row(&owner.tenant_id, id, now)
            .await
            .map_err(|e| internal("load thread message", &e))?;
        let sender = party_of(auth, &mut cache, &known, &stored.message.sender_did).await;
        let recipient = party_of(auth, &mut cache, &known, &stored.message.recipient_did).await;
        let mut env = envelope(auth, &mut cache, &stored).await;
        env["sender_party"] = party_json(&sender, &owner.tenant_id, &stored.message.tenant_id);
        env["recipient_party"] = party_json(
            &recipient,
            &owner.tenant_id,
            &stored.message.recipient_tenant_id,
        );
        env["delivery_mode"] = json!(row.as_ref().and_then(|r| r.mode.clone()));
        messages.push(env);
    }
    Ok(Json(json!({ "thread_id": thread_id, "messages": messages })).into_response())
}

/// The tenant owner acknowledges a message on behalf of its recipient, an
/// agent or the owner's own mailbox. Recorded in the tenant audit feed under
/// the owner's name; the message itself is not re-signed or re-sent.
pub(super) async fn ack(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<AckBody>>,
) -> Response {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    flatten(
        async {
            let owner = caller(&headers, &auth, &keys, Access::Admin).await?;
            let not_found = || api_error(ApiError::NotFound, "message not found");
            if !is_ulid(&id) {
                return Err(not_found());
            }
            let row = ctx
                .store
                .owner_row(&owner.tenant_id, &id, now_secs())
                .await
                .map_err(|e| internal("load message", &e))?
                .ok_or_else(not_found)?;
            let recipient = resolve_did(&auth, &row.recipient_did)
                .await
                .map_err(|e| internal("resolve recipient", &e))?
                .ok_or_else(not_found)?;
            let response = ack_as(&ctx, &recipient, &id, body).await?;
            record(
                &auth,
                Event::new(
                    &owner.tenant_id,
                    "message",
                    "mail.owner_ack",
                    &owner.actor(),
                )
                .agent(&recipient.did)
                .detail(json!({ "message_id": id })),
            )
            .await;
            Ok(response)
        }
        .await,
    )
}
