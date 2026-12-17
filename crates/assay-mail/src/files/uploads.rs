//! Upload sessions (§5): create, resume view, re-sign, complete, abort.
//! Shared by REST and MCP; every call acts as the authenticated principal
//! and loads sessions with `uploader_did = caller`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;
use serde_json::{Value, json};

use super::error::{FileError, FileResult};
use super::object_store::{ObjectStore, StoredPart};
use super::{Backend, MIB, audit};
use crate::blobs::{DEFAULT_MEDIA_TYPE, clean_filename};
use crate::ids::{new_ulid, now_secs};
use crate::principal::Principal;
use crate::store::files_sql::*;
use crate::store::usage_sql::{Charge, Reserve};
use crate::types::MailCtx;

pub const MAX_PARTS: i64 = 10_000;
pub const URLS_PER_CALL: usize = 100;
const STATUS_PER_MINUTE: i64 = 30;
const LISTPARTS_CACHE_SECS: f64 = 5.0;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    pub size: i64,
    pub sha256: String,
    pub media_type: Option<String>,
    pub filename: Option<String>,
    pub part_size: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignBody {
    pub parts: Vec<u32>,
}

fn store(ctx: &MailCtx) -> FileResult<&std::sync::Arc<dyn ObjectStore>> {
    let files = &ctx.files;
    let Some(store) = files.s3().filter(|_| files.cfg.backend == Backend::S3) else {
        return Err(FileError::new(
            501,
            "storage_backend_unavailable",
            "large uploads need the s3 file backend",
        ));
    };
    if !files.conformant() {
        return Err(FileError::new(
            503,
            "storage_unavailable",
            "the file store failed its conformance check",
        )
        .retry(60));
    }
    Ok(store)
}

pub fn part_size_of(u: &Upload, n: u32) -> i64 {
    if i64::from(n) < i64::from(u.part_count) {
        u.part_size
    } else {
        u.size_bytes - u.part_size * (i64::from(u.part_count) - 1)
    }
}

fn sign_parts(
    ctx: &MailCtx,
    store: &dyn ObjectStore,
    u: &Upload,
    numbers: impl Iterator<Item = u32>,
) -> FileResult<Vec<Value>> {
    let ttl = ctx.files.cfg.part_url_ttl_secs;
    let mut out = Vec::new();
    for n in numbers {
        let size = part_size_of(u, n);
        let signed = store.presign_part(&u.object_key, &u.s3_upload_id, n, size as u64, ttl)?;
        out.push(
            json!({ "n": n, "url": signed.url, "size": size, "expires_at": signed.expires_at }),
        );
    }
    Ok(out)
}

fn refusal(c: Create, requested: i64, owner: bool, usage: Option<Value>) -> FileError {
    match c {
        Create::Fenced => FileError::new(409, "tenant_closing", "the tenant is being deleted"),
        Create::TooManyOpen { tenant } => FileError::new(
            429,
            "too_many_open_uploads",
            "too many uploads are open; finish or abort one",
        )
        .with(json!({ "scope": if tenant { "tenant" } else { "agent" } })),
        Create::VerifyFailures { tenant } => FileError::new(
            429,
            "verify_failures",
            "too many uploads failed verification today",
        )
        .with(json!({ "scope": if tenant { "tenant" } else { "agent" } }))
        .retry(3600),
        Create::UploadBudget => FileError::new(
            429,
            "upload_budget",
            "the tenant's daily upload volume is used up",
        )
        .retry(3600),
        Create::Quota(r) => {
            let (scope, headroom) = match r {
                Reserve::Tenant { headroom } => ("tenant", headroom),
                Reserve::Agent { headroom } => ("agent", headroom),
                Reserve::Ok => ("tenant", 0),
            };
            let mut extra =
                json!({ "scope": scope, "headroom_bytes": headroom, "requested_bytes": requested });
            if owner && let (Some(Value::Object(u)), Some(obj)) = (usage, extra.as_object_mut()) {
                obj.extend(u);
            }
            FileError::new(
                413,
                "quota_exceeded",
                format!("the {scope} storage limit is full"),
            )
            .with(extra)
        }
        Create::Created => FileError::new(500, "server_error", "unexpected"),
    }
}

fn validate(ctx: &MailCtx, b: &CreateBody) -> FileResult<(String, i64, i64)> {
    if b.size <= 0 {
        return Err(FileError::new(
            400,
            "invalid_request",
            "size must be positive",
        ));
    }
    let sha = b.sha256.trim().to_ascii_lowercase();
    if sha.len() != 64 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(FileError::new(
            400,
            "invalid_request",
            "sha256 must be 64 hex characters",
        ));
    }
    let part = b
        .part_size
        .unwrap_or(ctx.files.cfg.part_size_bytes)
        .clamp(5 * MIB, 64 * MIB);
    let count = (b.size + part - 1) / part;
    if count > MAX_PARTS {
        return Err(FileError::new(
            422,
            "too_many_parts",
            "the file needs more than 10000 parts; raise part_size",
        ));
    }
    Ok((sha, part, count))
}

/// Owner callers also get the tenant totals on a quota refusal (N7).
async fn usage_extra(
    ctx: &MailCtx,
    me: &Principal,
    limits: &super::limits::Limits,
    owner: bool,
) -> FileResult<Option<Value>> {
    if !owner {
        return Ok(None);
    }
    let t = ctx.store.tenant_usage(&me.tenant_id).await?;
    Ok(Some(
        json!({ "used": t.used(), "reserved": t.reserved_bytes, "limit": limits.quota_bytes }),
    ))
}

pub async fn create(
    ctx: &MailCtx,
    me: &Principal,
    b: CreateBody,
    owner: bool,
) -> FileResult<Value> {
    let store = store(ctx)?.clone();
    let (sha, part_size, part_count) = validate(ctx, &b)?;
    let cfg = &ctx.files.cfg;
    let settings = ctx.store.tenant_settings(&me.tenant_id).await?;
    let limits = super::limits::effective(cfg, &settings);
    if b.size > limits.max_file_bytes {
        let layer = if settings
            .max_file_bytes
            .is_some_and(|m| m <= cfg.max_file_bytes_ceiling)
        {
            "tenant"
        } else {
            "operator"
        };
        return Err(FileError::new(
            413,
            "file_too_large",
            format!(
                "a file is at most {} bytes ({layer} limit)",
                limits.max_file_bytes
            ),
        )
        .with(json!({ "limit_bytes": limits.max_file_bytes, "layer": layer })));
    }
    let now = now_secs();
    let key = cfg.new_object_key();
    let mut u = Upload {
        id: new_ulid(),
        tenant_id: me.tenant_id.clone(),
        uploader_did: me.did.clone(),
        state: UPLOADING.into(),
        size_bytes: b.size,
        sha256: sha,
        media_type: b
            .media_type
            .filter(|m| !m.is_empty() && m.len() <= 255)
            .unwrap_or_else(|| DEFAULT_MEDIA_TYPE.into()),
        filename: clean_filename(b.filename),
        part_size,
        part_count: part_count as i32,
        object_key: key,
        s3_upload_id: String::new(),
        budget_window: day_window(now),
        created_at: now,
        updated_at: now,
        expires_at: now + cfg.upload_session_ttl_secs as f64,
        last_listparts_at: now,
        error: None,
    };
    let upload_budget = if cfg.upload_bytes_per_tenant_day > 0 {
        cfg.upload_bytes_per_tenant_day
    } else {
        limits.quota_bytes.saturating_mul(2)
    };
    let l = CreateLimits {
        charge: Charge {
            tenant_id: &u.tenant_id,
            did: &u.uploader_did,
            bytes: u.size_bytes,
            tenant_quota: limits.quota_bytes,
            default_cap: limits.default_agent_cap_bytes,
            now,
        },
        max_open_agent: cfg.max_open_uploads_per_agent,
        max_open_tenant: cfg.max_open_uploads_per_tenant,
        failed_verify_agent: cfg.failed_verify_budget_per_agent_day,
        failed_verify_tenant: cfg.failed_verify_budget_per_tenant_day,
        upload_bytes_tenant_day: upload_budget,
        dry_run: false,
    };
    let probe = CreateLimits { dry_run: true, ..l };
    let pre = ctx.store.create_upload(&u, &probe).await?;
    if pre != Create::Created {
        return Err(refusal(
            pre,
            u.size_bytes,
            owner,
            usage_extra(ctx, me, &limits, owner).await?,
        ));
    }
    u.s3_upload_id = store.create_multipart(&u.object_key).await?;
    let outcome = ctx.store.create_upload(&u, &l).await?;
    if outcome != Create::Created {
        let _ = store.abort(&u.object_key, &u.s3_upload_id).await;
        return Err(refusal(
            outcome,
            u.size_bytes,
            owner,
            usage_extra(ctx, me, &limits, owner).await?,
        ));
    }
    ctx.files
        .metrics
        .open_uploads
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    audit::record(
        ctx,
        &me.tenant_id,
        &me.did,
        "files.upload_created",
        json!({ "upload_id": u.id, "size": u.size_bytes }),
    )
    .await;
    let first = 1..=(part_count.min(URLS_PER_CALL as i64) as u32);
    let parts = sign_parts(ctx, store.as_ref(), &u, first)?;
    Ok(json!({
        "upload_id": u.id,
        "blob_id": u.id,
        "state": u.state,
        "part_size": u.part_size,
        "part_count": u.part_count,
        "expires_at": u.expires_at,
        "parts": parts,
    }))
}

async fn owned(ctx: &MailCtx, me: &Principal, id: &str) -> FileResult<Upload> {
    if !crate::ids::is_ulid(id) {
        return Err(FileError::not_found());
    }
    ctx.store
        .get_upload(id, &me.did)
        .await?
        .ok_or_else(FileError::not_found)
}

async fn rate_check(ctx: &MailCtx, key: &str) -> FileResult<()> {
    let now = now_secs();
    match ctx
        .store
        .rate_take(key, minute_window(now), 1, STATUS_PER_MINUTE)
        .await?
    {
        Some(_) => Ok(()),
        None => Err(FileError::new(
            429,
            "too_many_requests",
            "at most 30 status, sign or list calls a minute",
        )
        .retry(60)),
    }
}

type PartsCache = Mutex<HashMap<String, (f64, Vec<StoredPart>)>>;

fn cache() -> &'static PartsCache {
    static CACHE: OnceLock<PartsCache> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

async fn cached_parts(store: &dyn ObjectStore, u: &Upload) -> FileResult<Vec<StoredPart>> {
    let now = now_secs();
    {
        let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
        c.retain(|_, (at, _)| now - *at < LISTPARTS_CACHE_SECS);
        if let Some((_, parts)) = c.get(&u.id) {
            return Ok(parts.clone());
        }
    }
    let parts = store.list_parts(&u.object_key, &u.s3_upload_id).await?;
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(u.id.clone(), (now, parts.clone()));
    Ok(parts)
}

fn view(u: &Upload) -> Value {
    json!({
        "upload_id": u.id,
        "blob_id": u.id,
        "state": u.state,
        "size": u.size_bytes,
        "part_size": u.part_size,
        "part_count": u.part_count,
        "expires_at": u.expires_at,
    })
}

/// Uploading sessions are capped per agent; verifying ones are not, so a
/// stalled verifier can pile them up. They sort last and the page is cut.
#[doc(hidden)]
pub const LIST_LIMIT: usize = 100;

/// The caller's own unfinished sessions, uploading ones first, so one it
/// lost track of can be resumed or aborted.
pub async fn list(ctx: &MailCtx, me: &Principal) -> FileResult<Value> {
    rate_check(ctx, &format!("ul:{}", me.did)).await?;
    let mut uploads = ctx
        .store
        .unfinished_uploads(&me.did, LIST_LIMIT as i64 + 1)
        .await?;
    let truncated = uploads.len() > LIST_LIMIT;
    uploads.truncate(LIST_LIMIT);
    Ok(json!({
        "uploads": uploads.iter().map(view).collect::<Vec<_>>(),
        "truncated": truncated,
    }))
}

pub async fn status(ctx: &MailCtx, me: &Principal, id: &str) -> FileResult<Value> {
    let u = owned(ctx, me, id).await?;
    rate_check(ctx, &format!("us:{id}")).await?;
    let mut out = view(&u);
    if u.state == UPLOADING {
        let store = store(ctx)?;
        let parts = cached_parts(store.as_ref(), &u).await?;
        let good: Vec<u32> = parts
            .iter()
            .filter(|p| p.size as i64 == part_size_of(&u, p.number))
            .map(|p| p.number)
            .collect();
        let missing: Vec<u32> = (1..=u.part_count as u32)
            .filter(|n| !good.contains(n))
            .collect();
        out["stored_parts"] = json!(good);
        out["missing_parts"] = json!(missing);
    }
    if u.state == VERIFYING && ctx.store.is_stalled(&u.id).await? {
        out["stalled"] = json!(true);
    }
    Ok(out)
}

pub async fn sign(ctx: &MailCtx, me: &Principal, id: &str, b: SignBody) -> FileResult<Value> {
    let u = owned(ctx, me, id).await?;
    rate_check(ctx, &format!("us:{id}")).await?;
    if u.state != UPLOADING {
        return Err(
            FileError::new(409, "not_uploading", "the session is not accepting parts")
                .with(json!({ "state": u.state })),
        );
    }
    if ctx.store.is_fenced(&u.tenant_id).await? {
        return Err(FileError::new(
            409,
            "tenant_closing",
            "the tenant is being deleted",
        ));
    }
    if b.parts.is_empty()
        || b.parts.len() > URLS_PER_CALL
        || b.parts
            .iter()
            .any(|n| *n == 0 || i64::from(*n) > i64::from(u.part_count))
    {
        return Err(FileError::new(
            400,
            "invalid_request",
            "parts must name 1-100 part numbers of this upload",
        ));
    }
    let store = store(ctx)?;
    let parts = sign_parts(ctx, store.as_ref(), &u, b.parts.into_iter())?;
    Ok(json!({ "upload_id": u.id, "parts": parts }))
}

/// Idempotent: a retry answers from the state the first call reached.
pub async fn complete(ctx: &MailCtx, me: &Principal, id: &str) -> FileResult<(u16, Value)> {
    let u = owned(ctx, me, id).await?;
    rate_check(ctx, &format!("us:{id}")).await?;
    match u.state.as_str() {
        UPLOADING => {}
        COMPLETING | VERIFYING => return Ok((202, view(&u))),
        READY => return Ok((200, view(&u))),
        _ => {
            return Err(
                FileError::new(409, "upload_closed", "the upload was aborted or failed")
                    .with(json!({ "state": u.state, "reason": u.error })),
            );
        }
    }
    let store = store(ctx)?.clone();
    if ctx.store.is_fenced(&u.tenant_id).await? {
        return Err(FileError::new(
            409,
            "tenant_closing",
            "the tenant is being deleted",
        ));
    }
    let now = now_secs();
    if !ctx
        .store
        .cas_upload(&u.id, UPLOADING, COMPLETING, now)
        .await?
    {
        let current = owned(ctx, me, id).await?;
        return Ok((202, view(&current)));
    }
    finish(ctx, store.as_ref(), &u).await?;
    let current = owned(ctx, me, id).await?;
    match current.state.as_str() {
        VERIFYING | READY => Ok((202, view(&current))),
        UPLOADING => Err(
            FileError::new(409, "parts_missing", "some parts are not stored yet")
                .with(json!({ "missing_parts": missing(store.as_ref(), &current).await? })),
        ),
        _ => Err(
            FileError::new(409, "upload_closed", "the upload was aborted")
                .with(json!({ "state": current.state, "reason": current.error })),
        ),
    }
}

async fn missing(store: &dyn ObjectStore, u: &Upload) -> FileResult<Vec<u32>> {
    let parts = store.list_parts(&u.object_key, &u.s3_upload_id).await?;
    Ok((1..=u.part_count as u32)
        .filter(|n| !parts.iter().any(|p| p.number == *n))
        .collect())
}

/// `completing`: check the parts, complete, check the size, move to
/// `verifying`. Also the reaper's recovery path for stuck sessions.
pub async fn finish(ctx: &MailCtx, store: &dyn ObjectStore, u: &Upload) -> FileResult<()> {
    let now = now_secs();
    let parts = match store.list_parts(&u.object_key, &u.s3_upload_id).await {
        Ok(p) => p,
        Err(e) if e.kind == super::object_store::StoreErrorKind::NoSuchUpload => {
            return recover_completed(ctx, store, u).await;
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(bad) = nonconformant(u, &parts) {
        abort_session(ctx, store, u, COMPLETING, bad).await?;
        return Ok(());
    }
    if parts.len() < u.part_count as usize {
        ctx.store
            .cas_upload(&u.id, COMPLETING, UPLOADING, now)
            .await?;
        return Ok(());
    }
    store
        .complete(&u.object_key, &u.s3_upload_id, &parts)
        .await?;
    recover_completed(ctx, store, u).await
}

/// A session that died while `CompleteMultipartUpload` ran (tenant teardown
/// deletes the row; an abort ends it) may have queued its key's delete
/// before the object existed. Queue it again so the object goes now rather
/// than with the 24 h orphan sweep. A session another worker moved on is
/// left alone.
async fn requeue_if_dead(ctx: &MailCtx, u: &Upload, now: f64) -> FileResult<()> {
    let dead = match ctx.store.get_upload_any(&u.id).await? {
        None => true,
        Some(cur) => cur.state == ABORTED || cur.state == FAILED,
    };
    if dead {
        ctx.store
            .enqueue_delete("key", &u.object_key, "session_gone", now)
            .await?;
    }
    Ok(())
}

/// The object exists (or should): check its size and move on.
async fn recover_completed(ctx: &MailCtx, store: &dyn ObjectStore, u: &Upload) -> FileResult<()> {
    let now = now_secs();
    match store.head(&u.object_key).await {
        Ok(h) if h.size as i64 == u.size_bytes => {
            let settled = ctx.store.to_verifying(&u.id, now).await?;
            if settled == Settle::Fenced {
                fenced(ctx, u).await;
            }
            if settled == Settle::Lost {
                requeue_if_dead(ctx, u, now).await?;
            }
            if settled == Settle::Moved {
                audit::record(
                    ctx,
                    &u.tenant_id,
                    &u.uploader_did,
                    "files.upload_completed",
                    json!({ "upload_id": u.id }),
                )
                .await;
                ctx.files
                    .metrics
                    .open_uploads
                    .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(())
        }
        Ok(_) => {
            let aborted = ctx
                .store
                .abort_upload(&u.id, COMPLETING, "size_mismatch", true, now)
                .await?;
            if !aborted {
                requeue_if_dead(ctx, u, now).await?;
            }
            Ok(())
        }
        Err(e) if e.kind == super::object_store::StoreErrorKind::NotFound => {
            ctx.store
                .abort_upload(&u.id, COMPLETING, "upload_missing", false, now)
                .await?;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// The fence turned a completion into an abort (§5.2).
pub async fn fenced(ctx: &MailCtx, u: &Upload) {
    audit::record(
        ctx,
        &u.tenant_id,
        "system",
        "files.aborted",
        json!({ "upload_id": u.id, "reason": "tenant_closing" }),
    )
    .await;
}

/// A part number above N, or a part whose size differs from its expected
/// size: the store stopped enforcing the signed length (M1).
pub fn nonconformant(u: &Upload, parts: &[StoredPart]) -> Option<&'static str> {
    parts
        .iter()
        .any(|p| {
            p.number == 0
                || i64::from(p.number) > i64::from(u.part_count)
                || p.size as i64 != part_size_of(u, p.number)
        })
        .then_some("nonconformant_part")
}

pub async fn abort_session(
    ctx: &MailCtx,
    store: &dyn ObjectStore,
    u: &Upload,
    from: &str,
    reason: &str,
) -> FileResult<bool> {
    let _ = store.abort(&u.object_key, &u.s3_upload_id).await;
    let moved = ctx
        .store
        .abort_upload(&u.id, from, reason, false, now_secs())
        .await?;
    if moved {
        ctx.files
            .metrics
            .open_uploads
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        audit::record(
            ctx,
            &u.tenant_id,
            &u.uploader_did,
            "files.aborted",
            json!({ "upload_id": u.id, "reason": reason }),
        )
        .await;
    }
    Ok(moved)
}

pub async fn abort(ctx: &MailCtx, me: &Principal, id: &str) -> FileResult<()> {
    let u = owned(ctx, me, id).await?;
    if u.state == ABORTED {
        return Ok(());
    }
    if u.state != UPLOADING {
        return Err(
            FileError::new(409, "not_uploading", "only an open upload can be aborted")
                .with(json!({ "state": u.state })),
        );
    }
    let store = store(ctx)?.clone();
    abort_session(ctx, store.as_ref(), &u, UPLOADING, "client_abort").await?;
    Ok(())
}
