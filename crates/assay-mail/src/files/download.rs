//! Downloads (§7): authorize first, then state, then budget, then a 302 to
//! a short-lived presigned GET for s3 blobs or the bytes for DB blobs.

use serde_json::json;

use super::error::{FileError, FileResult};
use super::{GIB, audit, content, limits};
use crate::ids::{is_ulid, now_secs};
use crate::principal::Principal;
use crate::store::Blob;
use crate::store::files_sql::{VERIFYING, day_window, hour_window};
use crate::types::MailCtx;

pub enum Download {
    Db(Blob),
    S3 {
        blob: Blob,
        url: String,
        expires_at: f64,
    },
}

/// The viewer tenant's daily download allowance (§7.4).
pub fn download_budget(ctx: &MailCtx, quota: i64) -> i64 {
    let cfg = &ctx.files.cfg;
    if cfg.download_bytes_per_tenant_day > 0 {
        cfg.download_bytes_per_tenant_day
    } else {
        (quota.saturating_mul(3) / 30).max(20 * GIB)
    }
}

fn until_next_hour(now: f64) -> u64 {
    (hour_window(now) + 3600.0 - now).ceil().max(1.0) as u64
}

/// Renewal cap, then the once-per-hour byte charge to the viewer's tenant.
async fn charge(ctx: &MailCtx, viewer: &Principal, blob: &Blob) -> FileResult<()> {
    let now = now_secs();
    let hour = hour_window(now);
    let pair = format!("{}:{}", blob.id, viewer.did);
    let cap = ctx.files.cfg.renewals_per_blob_viewer_hour;
    if ctx
        .store
        .rate_take(&format!("rn:{pair}"), hour, 1, cap)
        .await?
        .is_none()
    {
        return Err(FileError::new(
            429,
            "too_many_renewals",
            "too many download links for this file this hour",
        )
        .retry(until_next_hour(now)));
    }
    if ctx.store.rate_get(&format!("dc:{pair}"), hour).await? > 0 {
        return Ok(());
    }
    let l = limits::for_tenant(ctx, &viewer.tenant_id).await?;
    let budget = download_budget(ctx, l.quota_bytes);
    if ctx
        .store
        .rate_take(
            &format!("db:t:{}", viewer.tenant_id),
            day_window(now),
            blob.size_bytes,
            budget,
        )
        .await?
        .is_none()
    {
        return Err(FileError::new(
            429,
            "download_budget",
            "the daily download volume is used up",
        )
        .retry(86_400));
    }
    ctx.store.rate_add(&format!("dc:{pair}"), hour, 1).await?;
    ctx.files
        .metrics
        .egress_bytes
        .fetch_add(blob.size_bytes as u64, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

pub async fn authorize(ctx: &MailCtx, viewer: &Principal, id: &str) -> FileResult<Download> {
    if !is_ulid(id) {
        return Err(FileError::not_found());
    }
    let Some(blob) = crate::blobs::readable(ctx, viewer, id).await? else {
        let pending = ctx.store.get_upload(id, &viewer.did).await?;
        return Err(match pending {
            Some(u) if u.state == VERIFYING => {
                FileError::new(409, "not_ready", "the file is still being verified").retry(30)
            }
            _ => FileError::not_found(),
        });
    };
    if blob.storage != "s3" {
        // DB blobs have no renewal cap, so the audit row is written once per
        // file, viewer and hour rather than per request.
        let pair = format!("da:{}:{}", blob.id, viewer.did);
        let first = match ctx
            .store
            .rate_take(&pair, hour_window(now_secs()), 1, 1)
            .await
        {
            Ok(slot) => slot.is_some(),
            Err(e) => {
                tracing::warn!(error = %e, blob = %blob.id, "files: download audit window unavailable; auditing");
                true
            }
        };
        if !first {
            return Ok(Download::Db(blob));
        }
        audit::record(
            ctx,
            &viewer.tenant_id,
            &viewer.did,
            "files.download",
            json!({ "blob_id": blob.id, "viewer": viewer.did, "backend": "db" }),
        )
        .await;
        return Ok(Download::Db(blob));
    }
    let store = ctx.files.s3().ok_or_else(|| {
        FileError::new(
            503,
            "storage_unavailable",
            "the file store is not configured",
        )
        .retry(60)
    })?;
    charge(ctx, viewer, &blob).await?;
    let key = blob.object_key.clone().unwrap_or_default();
    let name = blob.filename.clone().unwrap_or_else(|| blob.id.clone());
    let overrides = content::overrides(&blob.media_type, &name);
    let signed = store.presign_get(&key, ctx.files.cfg.download_url_ttl_secs, Some(&overrides))?;
    audit::record(
        ctx,
        &viewer.tenant_id,
        &viewer.did,
        "files.download",
        json!({ "blob_id": blob.id, "viewer": viewer.did }),
    )
    .await;
    Ok(Download::S3 {
        blob,
        url: signed.url,
        expires_at: signed.expires_at,
    })
}
