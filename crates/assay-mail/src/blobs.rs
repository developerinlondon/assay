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
    TooLarge,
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
    if bytes.len() > ctx.limits.max_file_bytes {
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
        content: None,
    };
    let insert = BlobInsert {
        blob: &blob,
        content: bytes,
        expires_at: now + ctx.limits.unreferenced_blob_ttl_secs as f64,
        tenant_quota: ctx.limits.tenant_blob_quota_bytes,
    };
    Ok(match ctx.store.insert_blob(&insert).await? {
        BlobOutcome::Created => Stored::Created(blob),
        BlobOutcome::Existing(prior) => Stored::Existing(prior),
        BlobOutcome::OverQuota => Stored::OverQuota,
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
