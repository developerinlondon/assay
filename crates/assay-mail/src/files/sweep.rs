//! Sweeps (§12.1) and the delete outbox (§12.2): the reaper over open
//! sessions, orphan uploads and orphan objects behind the marker breaker
//! and per-pass delete caps, probe leftovers, drift correction, and the
//! loops that run them all.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;

use super::object_store::{ObjectStore, StoreErrorKind};
use super::{audit, probe, uploads, verify};
use crate::ids::now_secs;
use crate::store::files_sql::{COMPLETING, UPLOADING};
use crate::types::MailCtx;

const STUCK_COMPLETING_SECS: f64 = 300.0;
const ORPHAN_UPLOAD_AGE: f64 = 3600.0;
const ORPHAN_OBJECT_AGE: f64 = 86_400.0;
const PROBE_LEFTOVER_AGE: f64 = 3600.0;
const LIVE_BATCH: usize = 1000;
/// Finished upload sessions are kept this long for support, then pruned.
pub const SESSION_RETENTION_SECS: f64 = 7.0 * 86_400.0;
/// Below this many listed objects the fraction cap does not apply; the
/// count cap still does.
const FRACTION_FLOOR: usize = 20;

pub fn breaker_key(ctx: &MailCtx) -> String {
    format!("breaker:{}", ctx.files.cfg.deployment_prefix)
}

/// One reaper pass: expired sessions, stuck completions, `ListParts`.
pub async fn reap(ctx: &MailCtx) -> anyhow::Result<()> {
    let Some(store) = ctx.files.s3().cloned() else {
        return Ok(());
    };
    let now = now_secs();
    for u in ctx.store.open_uploads(UPLOADING, now, 100).await? {
        let _ = uploads::abort_session(ctx, store.as_ref(), &u, UPLOADING, "expired").await;
    }
    for u in ctx
        .store
        .open_uploads(COMPLETING, now - STUCK_COMPLETING_SECS, 50)
        .await?
    {
        if let Err(e) = uploads::finish(ctx, store.as_ref(), &u).await {
            tracing::warn!(upload = %u.id, code = e.code, "files reaper: recovery deferred");
        }
    }
    let cfg = &ctx.files.cfg;
    let due = ctx
        .store
        .uploads_due_listparts(
            now - cfg.reaper_listparts_interval_secs as f64,
            cfg.reaper_listparts_per_pass,
        )
        .await?;
    for u in due {
        ctx.store.touch_listparts(&u.id, now).await?;
        match store.list_parts(&u.object_key, &u.s3_upload_id).await {
            Ok(parts) => {
                if let Some(why) = uploads::nonconformant(&u, &parts) {
                    tracing::error!(upload = %u.id, "files reaper: store accepted a part it should have refused");
                    let _ = uploads::abort_session(ctx, store.as_ref(), &u, UPLOADING, why).await;
                }
            }
            Err(e) if e.kind == StoreErrorKind::NoSuchUpload => {
                if ctx
                    .store
                    .abort_upload(&u.id, UPLOADING, "upload_missing", false, now)
                    .await?
                {
                    audit::record(
                        ctx,
                        &u.tenant_id,
                        "system",
                        "files.aborted",
                        json!({ "upload_id": u.id, "reason": "upload_missing" }),
                    )
                    .await;
                }
            }
            Err(_) => {}
        }
    }
    Ok(())
}

/// Multipart uploads under the object prefix with no live session, older
/// than an hour.
pub async fn orphan_uploads(ctx: &MailCtx) -> anyhow::Result<usize> {
    let Some(store) = armed(ctx).await? else {
        return Ok(0);
    };
    let now = now_secs();
    let old: Vec<_> = store
        .list_multipart(&ctx.files.cfg.object_prefix())
        .await?
        .into_iter()
        .filter(|u| u.initiated < now - ORPHAN_UPLOAD_AGE)
        .collect();
    let ids: Vec<String> = old.iter().map(|u| u.upload_id.clone()).collect();
    let live = ctx.store.live_upload_ids(&ids).await?;
    let mut aborted = 0;
    for u in old.iter().filter(|u| !live.contains(&u.upload_id)) {
        if store.abort(&u.key, &u.upload_id).await.is_ok() {
            aborted += 1;
        }
    }
    Ok(aborted)
}

/// The store, when the sweeps and the outbox may run: the boot marker
/// check has completed, no breaker is persisted, and the marker agrees now.
/// A breaker opened by a mismatch waits for the operator re-arm; one opened
/// by a check that failed to run is retried here.
async fn armed(ctx: &MailCtx) -> anyhow::Result<Option<std::sync::Arc<dyn ObjectStore>>> {
    let Some(store) = ctx.files.s3().cloned() else {
        return Ok(None);
    };
    if !ctx.files.marker_checked() || ctx.store.alert_level(&breaker_key(ctx)).await? > 0 {
        return Ok(None);
    }
    if ctx.files.breaker_open() && !ctx.files.marker_error() {
        return Ok(None);
    }
    if !probe::check_marker(ctx, false).await? {
        return Ok(None);
    }
    Ok(Some(store))
}

/// Objects under the object prefix that no blob row and no live session
/// names, older than 24 h. A pass over the delete caps deletes nothing and
/// opens the breaker.
pub async fn orphan_objects(ctx: &MailCtx) -> anyhow::Result<usize> {
    let Some(store) = armed(ctx).await? else {
        return Ok(0);
    };
    let cfg = &ctx.files.cfg;
    let now = now_secs();
    let listed = store.list_objects(&cfg.object_prefix()).await?;
    let mut stray = Vec::new();
    for batch in listed
        .iter()
        .filter(|o| o.last_modified < now - ORPHAN_OBJECT_AGE)
        .collect::<Vec<_>>()
        .chunks(LIVE_BATCH)
    {
        let keys: Vec<String> = batch.iter().map(|o| o.key.clone()).collect();
        let live = ctx.store.live_keys(&keys).await?;
        stray.extend(keys.into_iter().filter(|k| !live.contains(k)));
    }
    let fraction_cap = if listed.len() < FRACTION_FLOOR {
        usize::MAX
    } else {
        (listed.len() as f64 * cfg.sweep_max_delete_fraction).floor() as usize
    };
    if stray.len() > cfg.sweep_max_deletes_per_pass || stray.len() > fraction_cap {
        ctx.files.set_breaker(true);
        ctx.store.set_alert_level(&breaker_key(ctx), 1, now).await?;
        tracing::error!(
            stray = stray.len(),
            listed = listed.len(),
            "files_sweep_breaker_open: orphan pass over its delete cap"
        );
        audit::record(
            ctx,
            "",
            "system",
            "storage.sweep_breaker_open",
            json!({ "stray": stray.len(), "listed": listed.len() }),
        )
        .await;
        return Ok(0);
    }
    for key in &stray {
        store.delete(key).await?;
    }
    ctx.files
        .metrics
        .orphan_objects_total
        .fetch_add(stray.len() as u64, std::sync::atomic::Ordering::Relaxed);
    Ok(stray.len())
}

/// Anything under `_probe/` older than an hour, and its open multiparts.
pub async fn probe_leftovers(ctx: &MailCtx) -> anyhow::Result<usize> {
    let Some(store) = ctx.files.s3().cloned() else {
        return Ok(0);
    };
    let prefix = ctx.files.cfg.probe_prefix();
    let cutoff = now_secs() - PROBE_LEFTOVER_AGE;
    let mut n = 0;
    for o in store.list_objects(&prefix).await? {
        if o.last_modified < cutoff {
            store.delete(&o.key).await?;
            n += 1;
        }
    }
    for u in store.list_multipart(&prefix).await? {
        if u.initiated < cutoff {
            store.abort(&u.key, &u.upload_id).await?;
            n += 1;
        }
    }
    Ok(n)
}

/// A `prefix` delete names exactly `{deployment_prefix}/` or nothing (N1).
pub fn prefix_allowed(ctx: &MailCtx, target: &str) -> bool {
    let p = &ctx.files.cfg.deployment_prefix;
    !p.is_empty() && target == format!("{p}/")
}

/// Queue the deployment decommission; refused for any other target.
pub async fn enqueue_prefix_delete(ctx: &MailCtx, target: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        prefix_allowed(ctx, target),
        "a prefix delete must name exactly the deployment prefix"
    );
    ctx.store
        .enqueue_delete("prefix", target, "decommission", now_secs())
        .await
}

/// Drain due deletes. A prefix job for anything but the exact deployment
/// prefix is dropped unexecuted.
pub async fn drain_outbox(ctx: &MailCtx) -> anyhow::Result<usize> {
    let Some(store) = armed(ctx).await? else {
        return Ok(0);
    };
    let own = format!("{}/", ctx.files.cfg.deployment_prefix);
    let now = now_secs();
    let mut done = 0;
    for job in ctx.store.due_deletes(now, 100).await? {
        let result = match job.kind.as_str() {
            "key" if !job.target.starts_with(&own) || own == "/" => {
                tracing::error!(target = %job.target, "files outbox: refused a key outside the deployment prefix");
                ctx.store.delete_done(&job.id).await?;
                continue;
            }
            "key" => store.delete(&job.target).await.map(|_| ()),
            _ if !prefix_allowed(ctx, &job.target) => {
                tracing::error!(target = %job.target, "files outbox: refused a prefix delete outside the deployment prefix");
                ctx.store.delete_done(&job.id).await?;
                continue;
            }
            _ => {
                let mut r = Ok(());
                for o in store.list_objects(&job.target).await? {
                    if let Err(e) = store.delete(&o.key).await {
                        r = Err(e);
                        break;
                    }
                }
                r
            }
        };
        match result {
            Ok(()) => {
                ctx.store.delete_done(&job.id).await?;
                done += 1;
            }
            Err(_) => {
                let delay = (60.0 * 2f64.powi(job.attempts.min(10) as i32)).min(21_600.0);
                ctx.store.delete_retry(&job.id, now + delay).await?;
            }
        }
    }
    let depth = ctx.store.outbox_depth().await?;
    ctx.files
        .metrics
        .outbox_depth
        .store(depth, std::sync::atomic::Ordering::Relaxed);
    Ok(done)
}

/// Tenants being purged (§12.2): fence first, so no completion lands after
/// it, abort their open multiparts, queue every object, drop the rows.
pub async fn close_deleted_tenants(ctx: &MailCtx) -> anyhow::Result<usize> {
    use assay_auth::console::{TENANT_DELETED, TENANT_PURGING};
    let Some(console) = ctx.auth.as_ref().and_then(|a| a.console.clone()) else {
        return Ok(0);
    };
    let mut closed = 0;
    for tenant in ctx.store.usage_tenants().await? {
        let state = console.tenant_state(&tenant).await?.map(|s| s.status);
        if !matches!(state.as_deref(), Some(TENANT_PURGING | TENANT_DELETED)) {
            continue;
        }
        close_tenant(ctx, &tenant).await?;
        closed += 1;
    }
    Ok(closed)
}

pub async fn close_tenant(ctx: &MailCtx, tenant_id: &str) -> anyhow::Result<()> {
    let now = now_secs();
    ctx.store.fence_tenant(tenant_id, now).await?;
    let sessions = ctx.store.tenant_teardown(tenant_id, now).await?;
    if let Some(store) = ctx.files.s3() {
        for u in sessions
            .iter()
            .filter(|u| u.state == UPLOADING || u.state == COMPLETING)
        {
            let _ = store.abort(&u.object_key, &u.s3_upload_id).await;
        }
    }
    audit::record(
        ctx,
        tenant_id,
        "system",
        "storage.tenant_closed",
        json!({ "sessions": sessions.len() }),
    )
    .await;
    Ok(())
}

/// Overwrite every tenant's counters from the rows (§9.2).
pub async fn correct_drift(ctx: &MailCtx) -> anyhow::Result<i64> {
    let mut total = 0;
    for tenant in ctx.store.usage_tenants().await? {
        let changed = ctx.store.recompute_usage(&tenant).await?;
        if changed > 0 {
            tracing::warn!(tenant = %tenant, changed, "files: usage drift corrected");
        }
        total += changed;
    }
    ctx.files
        .metrics
        .usage_drift_total
        .fetch_add(total.max(0) as u64, std::sync::atomic::Ordering::Relaxed);
    Ok(total)
}

fn every(secs: u64) -> tokio::time::Interval {
    let mut i = tokio::time::interval(Duration::from_secs(secs.max(1)));
    i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    i
}

/// Run `body(tick)` once a minute under supervision. The count outlives a
/// restart, so a loop that panics often still reaches its rarer jobs instead
/// of starting the count over each time.
fn spawn_minutely<F, Fut>(name: &'static str, body: F) -> tokio::task::JoinHandle<()>
where
    F: Fn(u64) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let ticks = Arc::new(AtomicU64::new(0));
    let body = Arc::new(body);
    assay_domain::supervise::spawn_supervised(name, move || {
        let ticks = Arc::clone(&ticks);
        let body = Arc::clone(&body);
        async move {
            let mut minute = every(60);
            loop {
                minute.tick().await;
                body(ticks.fetch_add(1, Ordering::Relaxed)).await;
            }
        }
    })
}

fn log(what: &str, r: anyhow::Result<impl std::fmt::Debug>) {
    if let Err(e) = r {
        tracing::warn!(error = %e, "files: {what} failed");
    }
}

/// Probe at boot, then the reaper, outbox, sweeps, drift job and verify
/// workers. The db backend runs only the drift job.
pub fn spawn(ctx: &MailCtx) -> Vec<tokio::task::JoinHandle<()>> {
    let mut handles = Vec::new();
    let c = ctx.clone();
    handles.push(assay_domain::supervise::spawn_supervised(
        "files-drift",
        move || {
            let c = c.clone();
            async move {
                let mut daily = every(86_400);
                loop {
                    daily.tick().await;
                    log("drift correction", correct_drift(&c).await);
                    log(
                        "rate prune",
                        c.store.prune_rates(now_secs() - 2.0 * 86_400.0).await,
                    );
                    log(
                        "session prune",
                        c.store
                            .prune_uploads(now_secs() - SESSION_RETENTION_SECS)
                            .await,
                    );
                }
            }
        },
    ));
    if ctx.files.s3().is_none() {
        return handles;
    }
    let c = ctx.clone();
    handles.push(assay_domain::supervise::spawn_supervised(
        "files-probe",
        move || {
            let c = c.clone();
            async move {
                while let Err(e) = probe::check_marker(&c, true).await {
                    tracing::warn!(error = %e, "files: boot marker check failed; retrying in 60 s");
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                let interval = c.files.cfg.probe_interval_secs;
                loop {
                    let wait = match probe::run(&c).await {
                        probe::Probe::Inconclusive => 300,
                        _ => interval,
                    };
                    tokio::time::sleep(Duration::from_secs(wait.max(60))).await;
                }
            }
        },
    ));
    let c = ctx.clone();
    handles.push(spawn_minutely("files-sweeps", move |ticks| {
        let c = c.clone();
        async move {
            log("reaper", reap(&c).await);
            log("tenant close", close_deleted_tenants(&c).await);
            log("outbox", drain_outbox(&c).await);
            if ticks.is_multiple_of(60) {
                log("orphan uploads", orphan_uploads(&c).await);
            }
            if ticks % 1440 == 720 {
                log("orphan objects", orphan_objects(&c).await);
                log("probe leftovers", probe_leftovers(&c).await);
            }
        }
    }));
    handles.extend(verify::spawn_verify(ctx));
    handles
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_restart_keeps_the_minute_count_so_rare_jobs_still_come_round() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let handle = spawn_minutely("test-sweeps", move |tick| {
            let record = Arc::clone(&record);
            async move {
                record.lock().unwrap().push(tick);
                if tick % 2 == 1 {
                    panic!("sweep bug");
                }
            }
        });
        tokio::time::sleep(Duration::from_secs(600)).await;
        handle.abort();
        let _ = handle.await;
        let seen = seen.lock().unwrap().clone();
        assert!(seen.len() > 4, "{seen:?}");
        assert!(
            seen.windows(2).all(|w| w[1] == w[0] + 1),
            "every restart must continue the count: {seen:?}"
        );
    }
}
