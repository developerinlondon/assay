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
    // Bucket before DB: every writer puts the DB row (pending) before the
    // bucket copy, so a bucket marker read here is always matched by a DB
    // row read after it, even while another replica is mid-write. The
    // converse also holds: a confirmed DB row is written after its bucket
    // copy, so a bucket miss followed by a confirmed row is a stale read
    // that one more bucket read settles.
    let bucket = read_small(store, &cfg.marker_key()).await?;
    let db = ctx.store.marker(&cfg.deployment_prefix).await?;
    let bucket = match (&db, bucket) {
        (Some(a), None) if !a.starts_with(PENDING) => read_small(store, &cfg.marker_key()).await?,
        (_, b) => b,
    };
    let ok = match (&db, &bucket) {
        (Some(a), b) if a.starts_with(PENDING) => {
            let id = &a[PENDING.len()..];
            match b {
                None => finish_or_repair(ctx, store, id).await?,
                Some(b) if b.as_str() == id => finish_or_repair(ctx, store, id).await?,
                Some(_) => false,
            }
        }
        (Some(a), Some(b)) => a == b,
        (None, None) if first_boot => first_marker(ctx, store).await?,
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

/// The re-arm's overwrite: DB first (as pending), then the bucket, then
/// confirm in the DB, so an interrupted write is finished by the next check.
async fn write_marker(ctx: &MailCtx, store: &dyn ObjectStore) -> anyhow::Result<()> {
    let id = new_ulid();
    ctx.store
        .put_marker(
            &ctx.files.cfg.deployment_prefix,
            &format!("{PENDING}{id}"),
            now_secs(),
        )
        .await?;
    if !finish_marker(ctx, store, &id).await? {
        anyhow::bail!("the deployment marker changed during the re-arm; run it again");
    }
    // A finisher that passed its row check before this re-arm may have put
    // its older id after ours; ours is confirmed, so put it back.
    let key = ctx.files.cfg.marker_key();
    if read_small(store, &key).await?.as_deref() != Some(id.as_str()) {
        store.put_small(&key, id.as_bytes().to_vec()).await?;
        if read_small(store, &key).await?.as_deref() != Some(id.as_str()) {
            anyhow::bail!("the bucket marker changed during the re-arm; run it again");
        }
    }
    Ok(())
}

/// First boot: claim the prefix with a pending marker. Replicas racing here
/// all read back the one claim that won and finish that id.
async fn first_marker(ctx: &MailCtx, store: &dyn ObjectStore) -> anyhow::Result<bool> {
    let mine = format!("{PENDING}{}", new_ulid());
    let won = ctx
        .store
        .claim_marker(&ctx.files.cfg.deployment_prefix, &mine, now_secs())
        .await?;
    match won.strip_prefix(PENDING) {
        Some(id) => finish_or_repair(ctx, store, id).await,
        None => Ok(read_small(store, &ctx.files.cfg.marker_key()).await? == Some(won)),
    }
}

/// Writes the bucket copy only while the DB row is still `pending:<id>` (or
/// already `<id>`), then confirms compare-and-set: true only when `<id>` is
/// the confirmed marker. Conditional S3 writes (If-Match / If-None-Match)
/// would close the gap between the row check and the PUT, but not every
/// S3-compatible backend supports them, so a stale PUT is repaired after
/// the fact instead: by the loser in [`finish_or_repair`] and by the re-arm
/// reading its bucket copy back. What is left is a replica dying, or a
/// second re-arm landing, between one of those checks and its PUT; the
/// copies then disagree and the next check fails closed until a re-arm.
#[doc(hidden)]
pub async fn finish_marker(
    ctx: &MailCtx,
    store: &dyn ObjectStore,
    id: &str,
) -> anyhow::Result<bool> {
    let cfg = &ctx.files.cfg;
    let pending = format!("{PENDING}{id}");
    match ctx.store.marker(&cfg.deployment_prefix).await? {
        Some(m) if m == pending || m == id => {}
        _ => return Ok(false),
    }
    store
        .put_small(&cfg.marker_key(), id.as_bytes().to_vec())
        .await?;
    ctx.store
        .confirm_marker(&cfg.deployment_prefix, id, now_secs())
        .await
}

/// A finisher that lost to a re-arm puts the confirmed id back in the bucket,
/// since its own PUT may have landed after the re-arm's. A row still pending
/// means the re-arm is mid-flight and will check its own copy.
async fn finish_or_repair(
    ctx: &MailCtx,
    store: &dyn ObjectStore,
    id: &str,
) -> anyhow::Result<bool> {
    if finish_marker(ctx, store, id).await? {
        return Ok(true);
    }
    let cfg = &ctx.files.cfg;
    match ctx.store.marker(&cfg.deployment_prefix).await? {
        Some(m) if !m.starts_with(PENDING) => {
            store
                .put_small(&cfg.marker_key(), m.as_bytes().to_vec())
                .await?;
            Ok(read_small(store, &cfg.marker_key()).await? == Some(m))
        }
        _ => Ok(false),
    }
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
