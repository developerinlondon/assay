//! The conformance probe (§3), run at boot and then daily under
//! `{prefix}/_probe/`, and the DB↔bucket deployment marker (§12.1) that
//! arms the sweeps. Only a definitive answer from the store fails the
//! probe; a transient one leaves the backend as it was.

use serde_json::json;

use super::audit;
use super::object_store::{GetOverrides, ObjectStore, StoreError, StoreErrorKind, Versioning};
use crate::ids::{new_ulid, now_secs};
use crate::types::MailCtx;

#[derive(Debug, PartialEq, Eq)]
pub enum Probe {
    Conformant,
    Nonconformant(&'static str),
    /// No definitive answer; try again soon.
    Inconclusive,
}

async fn steps(ctx: &MailCtx, store: &dyn ObjectStore) -> Result<Probe, StoreError> {
    match store.get_versioning().await? {
        Versioning::Enabled | Versioning::Suspended => {
            return Ok(Probe::Nonconformant("versioning"));
        }
        Versioning::Unknown => tracing::warn!(
            "files probe: versioning unreadable with this key; infra read-back covers it"
        ),
        Versioning::Off => {}
    }
    let prefix = ctx.files.cfg.probe_prefix();
    let key = format!("{prefix}{}", new_ulid());
    let upload = store.create_multipart(&key).await?;
    let url = store.presign_part(&key, &upload, 1, 6, 300)?.url;
    let short = store.probe_put(&url, b"12345".to_vec()).await?;
    let exact = store.probe_put(&url, b"123456".to_vec()).await?;
    let _ = store.abort(&key, &upload).await;
    if (200..300).contains(&short) {
        return Ok(Probe::Nonconformant("signed_length_ignored"));
    }
    if short != 403 || !(200..300).contains(&exact) {
        return Ok(Probe::Nonconformant("presigned_part"));
    }
    let canary = format!("{prefix}canary-{}", new_ulid());
    store.put_small(&canary, b"canary".to_vec()).await?;
    let o = GetOverrides {
        content_type: "application/pdf".into(),
        content_disposition: "attachment; filename=\"probe.pdf\"".into(),
    };
    let url = store.presign_get(&canary, 300, Some(&o))?.url;
    let (status, ctype, disp) = store.probe_get(&url).await?;
    let _ = store.delete(&canary).await;
    let honoured = status == 200
        && ctype.as_deref() == Some("application/pdf")
        && disp.as_deref().is_some_and(|d| d.starts_with("attachment"));
    Ok(if honoured {
        Probe::Conformant
    } else {
        Probe::Nonconformant("get_overrides")
    })
}

/// Run the probe and set the backend's state from a definitive answer.
pub async fn run(ctx: &MailCtx) -> Probe {
    let Some(store) = ctx.files.s3().cloned() else {
        return Probe::Inconclusive;
    };
    let outcome = match steps(ctx, store.as_ref()).await {
        Ok(p) => p,
        Err(e) if e.kind == StoreErrorKind::Transient => Probe::Inconclusive,
        Err(e) => {
            tracing::error!(code = %e.code, "files probe: store refused a probe call");
            Probe::Nonconformant("store_error")
        }
    };
    match &outcome {
        Probe::Conformant => ctx.files.set_conformant(true),
        Probe::Nonconformant(why) => {
            ctx.files.set_conformant(false);
            tracing::error!(
                reason = why,
                "files_store_nonconformant: s3 uploads disabled"
            );
            audit::record(
                ctx,
                "",
                "system",
                "storage.store_nonconformant",
                json!({ "reason": why }),
            )
            .await;
        }
        Probe::Inconclusive => tracing::warn!("files probe: inconclusive; will retry"),
    }
    outcome
}

async fn read_small(store: &dyn ObjectStore, key: &str) -> Result<Option<String>, StoreError> {
    use futures_util::StreamExt;
    let mut stream = match store.get_stream(key, 0).await {
        Ok(s) => s,
        Err(e) if e.kind == StoreErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        body.extend_from_slice(&chunk?);
        if body.len() > 1024 {
            break;
        }
    }
    Ok(Some(String::from_utf8_lossy(&body).trim().to_string()))
}

/// Compare the marker in the DB with the one in the bucket. At first boot
/// (both missing) write both; any other disagreement opens the breaker, and
/// so does a check that fails to run.
pub async fn check_marker(ctx: &MailCtx, first_boot: bool) -> anyhow::Result<bool> {
    let Some(store) = ctx.files.s3().cloned() else {
        return Ok(false);
    };
    match compare_marker(ctx, store.as_ref(), first_boot).await {
        Ok(ok) => {
            ctx.files.set_marker_error(false);
            ctx.files.set_breaker(!ok);
            if first_boot {
                ctx.files.set_marker_checked();
            }
            Ok(ok)
        }
        Err(e) => {
            tracing::error!(error = %e, "files_sweep_breaker_open: deployment marker check failed");
            ctx.files.set_marker_error(true);
            ctx.files.set_breaker(true);
            Err(e)
        }
    }
}

async fn compare_marker(
    ctx: &MailCtx,
    store: &dyn ObjectStore,
    first_boot: bool,
) -> anyhow::Result<bool> {
    let cfg = &ctx.files.cfg;
    let db = ctx.store.marker(&cfg.deployment_prefix).await?;
    let bucket = read_small(store, &cfg.marker_key()).await?;
    let ok = match (&db, &bucket) {
        (Some(a), b) if a.starts_with(PENDING) => {
            let id = &a[PENDING.len()..];
            match b {
                None => finish_marker(ctx, store, id).await.map(|_| true)?,
                Some(b) if b.as_str() == id => finish_marker(ctx, store, id).await.map(|_| true)?,
                Some(_) => false,
            }
        }
        (Some(a), Some(b)) => a == b,
        (None, None) if first_boot => {
            write_marker(ctx, store).await?;
            true
        }
        _ => false,
    };
    if !ok {
        tracing::error!(
            db = db.is_some(),
            bucket = bucket.is_some(),
            "files_sweep_breaker_open: deployment marker mismatch"
        );
    }
    Ok(ok)
}

/// A DB marker this deployment wrote but has not yet confirmed in the
/// bucket. Only such a marker may be completed without the operator: a
/// bucket marker with no DB row (a fresh or restored database against a
/// populated bucket) stays a mismatch.
const PENDING: &str = "pending:";

/// DB first (as pending), then the bucket, then confirm in the DB, so an
/// interrupted write is finished by the next check instead of needing a
/// re-arm.
async fn write_marker(ctx: &MailCtx, store: &dyn ObjectStore) -> anyhow::Result<()> {
    let id = new_ulid();
    ctx.store
        .put_marker(
            &ctx.files.cfg.deployment_prefix,
            &format!("{PENDING}{id}"),
            now_secs(),
        )
        .await?;
    finish_marker(ctx, store, &id).await
}

async fn finish_marker(ctx: &MailCtx, store: &dyn ObjectStore, id: &str) -> anyhow::Result<()> {
    let cfg = &ctx.files.cfg;
    store
        .put_small(&cfg.marker_key(), id.as_bytes().to_vec())
        .await?;
    ctx.store
        .put_marker(&cfg.deployment_prefix, id, now_secs())
        .await
}

/// Operator re-arm (`assay engine files rearm-sweeps`): rewrite both copies.
pub async fn rearm(ctx: &MailCtx) -> anyhow::Result<()> {
    let store = ctx
        .files
        .s3()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("the s3 file backend is not configured"))?;
    write_marker(ctx, store.as_ref()).await?;
    ctx.store
        .set_alert_level(&super::sweep::breaker_key(ctx), 0, now_secs())
        .await?;
    ctx.files.set_marker_error(false);
    ctx.files.set_marker_checked();
    ctx.files.set_breaker(false);
    audit::record(ctx, "", "operator", "storage.sweeps_rearmed", json!({})).await;
    Ok(())
}
