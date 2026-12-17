//! Storage governance (§9, §10): usage views, settings, increase requests
//! and file listing/deletion, for the tenant owner and for agents. Agents
//! only ever see their own files and usage plus one headroom number.

use serde::Deserialize;
use serde_json::{Value, json};

use super::error::{FileError, FileResult};
use super::limits::{self, Limits};
use super::{audit, notify};
use crate::ids::{new_ulid, now_secs};
use crate::parts::BLOB_PATH;
use crate::principal::Principal;
use crate::store::file_sql::{FileDelete, Scope};
use crate::store::usage_sql::{AgentUsage, Approve, RequestCreate, StorageRequest, TenantSettings};
use crate::types::MailCtx;

pub const MAX_REASON_CHARS: usize = 500;
pub const REQUESTS_PER_DAY: i64 = 3;

pub fn iso(ts: Option<f64>) -> Value {
    ts.and_then(|t| chrono::DateTime::from_timestamp_millis((t * 1000.0) as i64))
        .map(|d| json!(d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)))
        .unwrap_or(Value::Null)
}

/// Plain text only (N9): no control, bidi or zero-width characters
/// (newlines kept), NFC, at most 500 characters.
pub fn sanitize_reason(raw: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    raw.chars()
        .filter(|c| {
            let u = *c as u32;
            let control = (c.is_control() && *c != '\n') || (0x80..=0x9F).contains(&u);
            let bidi = matches!(u, 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069);
            let zero_width = matches!(u, 0x200B..=0x200D | 0xFEFF);
            !(control || bidi || zero_width)
        })
        .nfc()
        .take(MAX_REASON_CHARS)
        .collect()
}

fn agent_json(a: &AgentUsage, name: Option<&str>, l: &Limits) -> Value {
    let (cap, source) = limits::agent_cap(a.cap_bytes, l);
    json!({
        "did": a.did, "name": name,
        "used_bytes": a.usage.used(), "files": a.usage.files(),
        "reserved_bytes": a.usage.reserved_bytes,
        "cap_bytes": cap, "cap_source": source,
        "last_upload_at": iso(a.last_upload_at),
    })
}

/// `GET /storage/usage` (§9.4); `did` narrows to one agent.
pub async fn usage(
    ctx: &MailCtx,
    tenant_id: &str,
    did: Option<&str>,
    limit: i64,
    cursor: Option<&str>,
) -> FileResult<Value> {
    let l = limits::for_tenant(ctx, tenant_id).await?;
    let t = ctx.store.tenant_usage(tenant_id).await?;
    let (vf, vb) = ctx.store.verifying_totals(tenant_id, None).await?;
    let names: std::collections::HashMap<String, String> = match ctx.auth.as_ref() {
        Some(auth) => crate::principal::tenant_principals(auth, tenant_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.did, p.name))
            .collect(),
        None => Default::default(),
    };
    let limit = limit.clamp(1, 200);
    let offset: i64 = cursor.and_then(|c| c.parse().ok()).unwrap_or(0).max(0);
    let rows = match did {
        Some(d) => vec![ctx.store.agent_usage(tenant_id, d).await?],
        None => ctx.store.agent_usages(tenant_id, limit + 1, offset).await?,
    };
    let more = did.is_none() && rows.len() as i64 > limit;
    let agents: Vec<Value> = rows
        .iter()
        .take(limit as usize)
        .map(|a| agent_json(a, names.get(&a.did).map(String::as_str), &l))
        .collect();
    let pending = ctx
        .store
        .list_requests(tenant_id, Some("pending"), 1000)
        .await?
        .len();
    Ok(json!({
        "tenant": {
            "used_bytes": t.used(), "quota_bytes": l.quota_bytes, "files": t.files(),
            "reserved_bytes": t.reserved_bytes,
            "by_backend": {
                "db": { "bytes": t.db_bytes, "files": t.db_files },
                "s3": { "bytes": t.s3_bytes, "files": t.s3_files },
            },
            "verifying": { "files": vf, "bytes": vb },
            "max_file_bytes": l.max_file_bytes,
            "default_agent_cap_bytes": l.default_agent_cap_bytes,
        },
        "agents": agents,
        "next_cursor": more.then(|| (offset + limit).to_string()),
        "pending_requests": pending,
    }))
}

/// `GET /storage/me`: the caller's own usage and one headroom number.
pub async fn me(ctx: &MailCtx, me: &Principal) -> FileResult<Value> {
    let l = limits::for_tenant(ctx, &me.tenant_id).await?;
    let a = ctx.store.agent_usage(&me.tenant_id, &me.did).await?;
    let t = ctx.store.tenant_usage(&me.tenant_id).await?;
    let (vf, vb) = ctx
        .store
        .verifying_totals(&me.tenant_id, Some(&me.did))
        .await?;
    let (cap, source) = limits::agent_cap(a.cap_bytes, &l);
    Ok(json!({
        "used_bytes": a.usage.used(), "files": a.usage.files(),
        "reserved_bytes": a.usage.reserved_bytes,
        "verifying": { "files": vf, "bytes": vb },
        "cap_bytes": cap, "cap_source": source,
        "max_file_bytes": l.max_file_bytes,
        "tenant_headroom_bytes": (l.quota_bytes - t.used() - t.reserved_bytes).max(0),
    }))
}

pub async fn settings_view(ctx: &MailCtx, tenant_id: &str) -> FileResult<Value> {
    let s = ctx.store.tenant_settings(tenant_id).await?;
    let l = limits::effective(&ctx.files.cfg, &s);
    let caps: Vec<Value> = ctx
        .store
        .agent_usages(tenant_id, 1000, 0)
        .await?
        .into_iter()
        .filter(|a| a.cap_bytes.is_some())
        .map(|a| json!({ "did": a.did, "cap_bytes": a.cap_bytes }))
        .collect();
    let cfg = &ctx.files.cfg;
    Ok(json!({
        "max_file_bytes": s.max_file_bytes,
        "quota_bytes": s.quota_bytes,
        "default_agent_cap_bytes": s.default_agent_cap_bytes,
        "agent_caps": caps,
        "effective": l,
        "ceilings": {
            "max_file_bytes": cfg.max_file_bytes_ceiling,
            "quota_bytes": cfg.max_quota_bytes_ceiling,
        },
        "defaults": {
            "max_file_bytes": cfg.default_max_file_bytes,
            "quota_bytes": cfg.default_quota_bytes,
        },
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsBody {
    pub max_file_bytes: Option<i64>,
    pub quota_bytes: Option<i64>,
    pub default_agent_cap_bytes: Option<i64>,
    #[serde(default)]
    pub agent_caps: Vec<AgentCap>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCap {
    pub did: String,
    pub cap_bytes: Option<i64>,
}

fn over(field: &str, ceiling: i64) -> FileError {
    FileError::new(
        422,
        "above_ceiling",
        format!("{field} is above the operator ceiling of {ceiling} bytes"),
    )
    .with(json!({ "field": field, "ceiling": ceiling }))
}

/// `PUT /storage/settings` (§9.5), for an already authorized owner.
pub async fn put_settings(
    ctx: &MailCtx,
    tenant_id: &str,
    actor: &str,
    b: SettingsBody,
) -> FileResult<Value> {
    let cfg = &ctx.files.cfg;
    for v in [b.max_file_bytes, b.quota_bytes, b.default_agent_cap_bytes]
        .into_iter()
        .chain(b.agent_caps.iter().map(|c| c.cap_bytes))
        .flatten()
    {
        if v < 0 {
            return Err(FileError::new(
                422,
                "invalid_value",
                "limits must not be negative",
            ));
        }
    }
    if b.max_file_bytes
        .is_some_and(|v| v > cfg.max_file_bytes_ceiling)
    {
        return Err(over("max_file_bytes", cfg.max_file_bytes_ceiling));
    }
    if b.quota_bytes
        .is_some_and(|v| v > cfg.max_quota_bytes_ceiling)
    {
        return Err(over("quota_bytes", cfg.max_quota_bytes_ceiling));
    }
    let new = TenantSettings {
        max_file_bytes: b.max_file_bytes,
        quota_bytes: b.quota_bytes,
        default_agent_cap_bytes: b.default_agent_cap_bytes,
    };
    let quota = limits::effective(cfg, &new).quota_bytes;
    if b.default_agent_cap_bytes.is_some_and(|c| c > quota)
        || b.agent_caps
            .iter()
            .any(|c| c.cap_bytes.is_some_and(|v| v > quota))
    {
        return Err(over("cap_bytes", quota));
    }
    let members: Vec<String> = match ctx.auth.as_ref() {
        Some(auth) => crate::principal::tenant_principals(auth, tenant_id)
            .await?
            .into_iter()
            .map(|p| p.did)
            .collect(),
        None => Vec::new(),
    };
    if let Some(c) = b.agent_caps.iter().find(|c| !members.contains(&c.did)) {
        return Err(FileError::new(
            422,
            "unknown_agent",
            "every agent must belong to this tenant",
        )
        .with(json!({ "did": c.did })));
    }
    let caps: Vec<(String, Option<i64>)> = b
        .agent_caps
        .iter()
        .map(|c| (c.did.clone(), c.cap_bytes))
        .collect();
    let before = ctx
        .store
        .put_settings(&crate::store::usage_sql::SettingsWrite {
            tenant_id,
            settings: &new,
            agent_caps: &caps,
            by: actor,
            now: now_secs(),
        })
        .await?;
    let changes: Vec<Value> = before
        .agent_caps
        .iter()
        .zip(caps.iter())
        .map(|((did, old), (_, new))| json!({ "did": did, "old": old, "new": new }))
        .collect();
    audit::record(ctx, tenant_id, actor, "storage.settings_changed", json!({
        "max_file_bytes": { "old": before.settings.max_file_bytes, "new": new.max_file_bytes },
        "quota_bytes": { "old": before.settings.quota_bytes, "new": new.quota_bytes },
        "default_agent_cap_bytes": { "old": before.settings.default_agent_cap_bytes, "new": new.default_agent_cap_bytes },
        "agent_caps": changes,
    }))
    .await;
    settings_view(ctx, tenant_id).await
}

/// `with_refs`: include `referenced_by` (message, task and counterparty
/// ids are mail metadata: agents see their own; owners need a session or
/// a token that also carries `mail:read`).
pub async fn list_files(
    ctx: &MailCtx,
    scope: Scope<'_>,
    state: Option<&str>,
    cursor: Option<&str>,
    limit: i64,
    with_refs: bool,
) -> FileResult<Value> {
    let limit = limit.clamp(1, 100);
    if state.is_some_and(|s| s != "ready" && s != "verifying") {
        return Err(FileError::new(
            400,
            "invalid_request",
            "state must be ready or verifying",
        ));
    }
    let items = ctx
        .store
        .list_files(
            scope,
            state,
            cursor.filter(|c| crate::ids::is_ulid(c)),
            limit,
        )
        .await?;
    let now = now_secs();
    let mut out = Vec::with_capacity(items.len());
    for f in &items {
        let found = if with_refs {
            ctx.store.file_refs(&f.blob_id, now).await?
        } else {
            Vec::new()
        };
        let refs: Vec<Value> = found
            .into_iter()
            .map(|r| {
                let other = if r.sender_did == f.uploader_did {
                    r.recipient_did
                } else {
                    r.sender_did
                };
                json!({ "message_id": r.message_id, "task_id": r.task_id,
                        "counterparty_did": other, "expires_at": r.expires_at })
            })
            .collect();
        out.push(json!({
            "blob_id": f.blob_id, "uploader_did": f.uploader_did, "filename": f.filename,
            "media_type": f.media_type, "size": f.size, "state": f.state, "backend": f.backend,
            "created_at": iso(Some(f.created_at)),
            "url": format!("{}{BLOB_PATH}{}", ctx.base(), f.blob_id),
            "referenced_by": refs,
        }));
    }
    let next = (items.len() as i64 == limit).then(|| items.last().map(|f| f.blob_id.clone()));
    Ok(json!({ "files": out, "next_cursor": next.flatten() }))
}

/// `with_refs` as for [`list_files`]: without it the caller sees counts,
/// not message ids.
pub async fn delete_file(
    ctx: &MailCtx,
    scope: Scope<'_>,
    actor: &str,
    id: &str,
    force: bool,
    with_refs: bool,
) -> FileResult<Value> {
    if !crate::ids::is_ulid(id) {
        return Err(FileError::not_found());
    }
    match ctx.store.delete_file(id, scope, force, now_secs()).await? {
        FileDelete::NotFound => Err(FileError::not_found()),
        FileDelete::InUse(ids) => Err(FileError::new(
            409,
            "file_in_use",
            "live messages reference this file; pass force=true",
        )
        .with(if with_refs {
            json!({ "message_ids": ids })
        } else {
            json!({ "message_count": ids.len() })
        })),
        FileDelete::Deleted {
            tenant_id,
            uploader_did,
            removed_from,
        } => {
            audit::record(
                ctx,
                &tenant_id,
                actor,
                "files.deleted",
                json!({ "blob_id": id, "force": force, "removed_from": removed_from }),
            )
            .await;
            notify::after_change(ctx, &tenant_id, &uploader_did).await;
            Ok(if with_refs {
                json!({ "deleted": id, "removed_from": removed_from })
            } else {
                json!({ "deleted": id, "removed_from_count": removed_from.len() })
            })
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestBody {
    pub requested_cap_bytes: i64,
    pub reason: String,
}

pub async fn create_request(ctx: &MailCtx, me: &Principal, b: RequestBody) -> FileResult<Value> {
    let l = limits::for_tenant(ctx, &me.tenant_id).await?;
    let a = ctx.store.agent_usage(&me.tenant_id, &me.did).await?;
    let (current, _) = limits::agent_cap(a.cap_bytes, &l);
    let ceiling = ctx.files.cfg.max_quota_bytes_ceiling;
    if b.requested_cap_bytes <= 0
        || b.requested_cap_bytes > ceiling
        || current.is_some_and(|c| b.requested_cap_bytes <= c)
    {
        return Err(FileError::new(
            422,
            "invalid_request",
            "requested_cap_bytes must be above the current cap and at most the operator ceiling",
        ));
    }
    let req = StorageRequest {
        id: new_ulid(),
        tenant_id: me.tenant_id.clone(),
        did: me.did.clone(),
        current_cap_bytes: a.cap_bytes,
        requested_cap_bytes: b.requested_cap_bytes,
        reason: sanitize_reason(&b.reason),
        state: "pending".into(),
        decided_by: None,
        decided_cap_bytes: None,
        decided_at: None,
        created_at: now_secs(),
    };
    match ctx.store.create_request(&req, REQUESTS_PER_DAY).await? {
        RequestCreate::PendingExists => Err(FileError::new(
            409,
            "request_pending",
            "a request is already pending",
        )),
        RequestCreate::DailyLimit => {
            Err(FileError::new(429, "too_many_requests", "at most 3 requests a day").retry(86_400))
        }
        RequestCreate::Created => {
            audit::record(
                ctx,
                &me.tenant_id,
                &me.did,
                "storage.request_created",
                json!({ "request_id": req.id, "requested_cap_bytes": req.requested_cap_bytes }),
            )
            .await;
            notify::publish(
                ctx,
                notify::REQUEST_CREATED_EVENT,
                json!({
                    "tenant_id": req.tenant_id, "request_id": req.id, "did": req.did,
                    "requested_cap_bytes": req.requested_cap_bytes,
                    "category": "storage", "audience": ["owner"],
                }),
            )
            .await;
            Ok(json!({ "request": req, "untrusted_fields": ["request.reason"] }))
        }
    }
}

pub async fn list_requests(
    ctx: &MailCtx,
    tenant_id: &str,
    state: Option<&str>,
) -> FileResult<Value> {
    let rows = ctx.store.list_requests(tenant_id, state, 200).await?;
    Ok(json!({ "requests": rows, "untrusted_fields": ["requests[].reason"] }))
}

pub async fn get_request(ctx: &MailCtx, tenant_id: &str, id: &str) -> FileResult<StorageRequest> {
    ctx.store
        .get_request(id, tenant_id)
        .await?
        .ok_or_else(|| FileError::new(404, "not_found", "request not found"))
}

pub async fn approve(
    ctx: &MailCtx,
    tenant_id: &str,
    actor: &str,
    id: &str,
    cap: Option<i64>,
) -> FileResult<Value> {
    let req = get_request(ctx, tenant_id, id).await?;
    if cap.is_some_and(|c| c < 1) {
        return Err(FileError::new(
            422,
            "invalid_value",
            "cap_bytes must be at least 1",
        ));
    }
    let l = limits::for_tenant(ctx, tenant_id).await?;
    let cap = cap
        .unwrap_or(req.requested_cap_bytes)
        .min(l.quota_bytes)
        .min(ctx.files.cfg.max_quota_bytes_ceiling)
        .max(0);
    match ctx
        .store
        .approve_request(id, tenant_id, cap, actor, now_secs())
        .await?
    {
        Approve::Approved(r) => {
            audit::record(
                ctx,
                tenant_id,
                actor,
                "storage.request_approved",
                json!({ "request_id": id, "did": r.did, "cap_bytes": cap }),
            )
            .await;
            decided(ctx, tenant_id, id, &r.did, "approved", Some(cap)).await;
            Ok(json!({ "request": r }))
        }
        Approve::Stale => {
            audit::record(
                ctx,
                tenant_id,
                actor,
                "storage.request_withdrawn",
                json!({ "request_id": id, "did": req.did, "reason": "stale" }),
            )
            .await;
            decided(ctx, tenant_id, id, &req.did, "withdrawn", None).await;
            Err(FileError::new(
                409,
                "request_stale",
                "the agent's cap changed since the request; it was withdrawn",
            ))
        }
        Approve::NotPending => Err(FileError::new(
            409,
            "not_pending",
            "the request was already decided",
        )),
    }
}

/// The agent learns the outcome of its request (audience `agent`).
async fn decided(
    ctx: &MailCtx,
    tenant_id: &str,
    id: &str,
    did: &str,
    decision: &str,
    cap: Option<i64>,
) {
    notify::publish(
        ctx,
        notify::REQUEST_DECIDED_EVENT,
        json!({
            "tenant_id": tenant_id, "request_id": id, "did": did, "decision": decision,
            "cap_bytes": cap, "category": "storage", "audience": ["agent"],
        }),
    )
    .await;
}

pub async fn deny(ctx: &MailCtx, tenant_id: &str, actor: &str, id: &str) -> FileResult<Value> {
    get_request(ctx, tenant_id, id).await?;
    match ctx
        .store
        .deny_request(id, tenant_id, actor, now_secs())
        .await?
    {
        Some(r) => {
            audit::record(
                ctx,
                tenant_id,
                actor,
                "storage.request_denied",
                json!({ "request_id": id, "did": r.did }),
            )
            .await;
            decided(ctx, tenant_id, id, &r.did, "denied", None).await;
            Ok(json!({ "request": r }))
        }
        None => Err(FileError::new(
            409,
            "not_pending",
            "the request was already decided",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_reason;

    #[test]
    fn reasons_lose_control_bidi_and_zero_width_characters() {
        let raw = "need\u{202E}more\u{200B} space\u{0007}\nplease\u{FEFF}\u{0085}e\u{0301}";
        assert_eq!(sanitize_reason(raw), "needmore space\nplease\u{e9}");
        assert_eq!(sanitize_reason(&"x".repeat(900)).chars().count(), 500);
    }
}
