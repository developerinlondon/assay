//! Storing and reading file blobs, shared by REST and MCP.

use serde_json::{Value, json};

use crate::ids::{new_ulid, now_secs};
use crate::parts::{BLOB_PATH, hex_sha256};
use crate::principal::Principal;
use crate::store::{Blob, BlobInsert, BlobOutcome};
use crate::types::MailCtx;

pub const MAX_FILENAME_CHARS: usize = 255;
pub const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";

pub enum Stored {
    Created(Blob),
    Existing(Blob),
    OverQuota,
    /// The uploader's own cap is full; the headroom left.
    OverAgentCap(i64),
    TooLarge,
}

/// Largest file the database tier takes for this tenant: the effective
/// `max_file_bytes`, the legacy `[messages] max_file_bytes`, and with the
/// s3 backend the inline threshold.
pub fn db_tier_max(ctx: &MailCtx, limits: &crate::files::limits::Limits) -> usize {
    let mut max = limits.max_file_bytes.min(ctx.limits.max_file_bytes as i64);
    if ctx.files.cfg.backend == crate::files::Backend::S3 {
        max = max.min(ctx.files.cfg.inline_threshold_bytes);
    }
    max.max(0) as usize
}

pub fn clean_filename(raw: Option<String>) -> Option<String> {
    raw.map(|f| {
        f.chars()
            .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | '"'))
            .take(MAX_FILENAME_CHARS)
            .collect::<String>()
    })
    .filter(|f| !f.is_empty())
}

pub fn view(ctx: &MailCtx, b: &Blob) -> Value {
    json!({
        "blob_id": b.id,
        "url": format!("{}{BLOB_PATH}{}", ctx.base(), b.id),
        "sha256": b.sha256,
        "size": b.size_bytes,
        "media_type": b.media_type,
        "filename": b.filename,
    })
}

pub async fn store(
    ctx: &MailCtx,
    uploader: &Principal,
    bytes: &[u8],
    media_type: Option<&str>,
    filename: Option<String>,
) -> anyhow::Result<Stored> {
    let limits = crate::files::limits::for_tenant(ctx, &uploader.tenant_id).await?;
    if bytes.len() > db_tier_max(ctx, &limits) {
        return Ok(Stored::TooLarge);
    }
    let now = now_secs();
    let blob = Blob {
        id: new_ulid(),
        tenant_id: uploader.tenant_id.clone(),
        uploader_did: uploader.did.clone(),
        sha256: hex_sha256(bytes),
        size_bytes: bytes.len() as i64,
        media_type: media_type
            .filter(|m| !m.is_empty() && m.len() <= 255)
            .unwrap_or(DEFAULT_MEDIA_TYPE)
            .to_string(),
        filename: clean_filename(filename),
        created_at: now,
        storage: "db".into(),
        object_key: None,
        content: None,
    };
    let insert = BlobInsert {
        blob: &blob,
        content: bytes,
        expires_at: now + ctx.limits.unreferenced_blob_ttl_secs as f64,
        tenant_quota: limits.quota_bytes,
        default_cap: limits.default_agent_cap_bytes,
        db_quota: ctx.limits.tenant_blob_quota_bytes,
    };
    Ok(match ctx.store.insert_blob(&insert).await? {
        BlobOutcome::Created => {
            crate::files::notify::after_change(ctx, &uploader.tenant_id, &uploader.did).await;
            Stored::Created(blob)
        }
        BlobOutcome::Existing(prior) => Stored::Existing(*prior),
        BlobOutcome::OverQuota => Stored::OverQuota,
        BlobOutcome::OverAgentCap(headroom) => Stored::OverAgentCap(headroom),
    })
}

/// The blob with its bytes, if `viewer` uploaded it or is a party to a live
/// message that references it. Anything else is `None`, like a missing id.
pub async fn readable(ctx: &MailCtx, viewer: &Principal, id: &str) -> anyhow::Result<Option<Blob>> {
    if !crate::ids::is_ulid(id) {
        return Ok(None);
    }
    let Some(blob) = ctx.store.get_blob(id, true).await? else {
        return Ok(None);
    };
    let allowed = blob.uploader_did == viewer.did
        || ctx
            .store
            .blob_referenced_for(id, &viewer.did, now_secs())
            .await?;
    Ok(allowed.then_some(blob))
}
