//! Periodic purge: expired messages (after a grace period) and old audit
//! rows; also starts the files tier's probe, reaper, sweeps and verify workers.

use std::time::Duration;

use crate::ids::now_secs;
use crate::types::MailCtx;

/// Start the purge loop and the files tier's workers. A missed tick is
/// harmless because the purge is idempotent. Aborting the handle stops them
/// all.
pub fn spawn_maintenance(ctx: &MailCtx) -> tokio::task::JoinHandle<()> {
    let files = crate::files::sweep::spawn(ctx);
    let store = ctx.store.clone();
    let limits = ctx.limits.clone();
    let purge = assay_domain::supervise::spawn_supervised("mail-maintenance", move || {
        let store = store.clone();
        let limits = limits.clone();
        async move {
            let mut tick =
                tokio::time::interval(Duration::from_secs(limits.purge_interval_secs.max(1)));
            loop {
                tick.tick().await;
                match store
                    .purge(
                        now_secs(),
                        limits.purge_grace_secs,
                        limits.audit_retention_secs,
                    )
                    .await
                {
                    Ok(stats) if stats.messages + stats.audit + stats.blobs > 0 => {
                        tracing::info!(
                            messages = stats.messages,
                            audit = stats.audit,
                            blobs = stats.blobs,
                            "mail: purged expired rows"
                        );
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "mail: purge failed"),
                }
            }
        }
    });
    assay_domain::supervise::with_children(purge, files)
}
