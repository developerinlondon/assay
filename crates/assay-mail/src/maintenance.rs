//! Periodic purge: expired messages (after a grace period) and old audit
//! rows; also starts the files tier's probe, reaper, sweeps and verify workers.

use std::time::Duration;

use crate::ids::now_secs;
use crate::types::MailCtx;

/// Start the purge loop. The handle lives for the process; a missed tick is
/// harmless because the purge is idempotent.
pub fn spawn_maintenance(ctx: &MailCtx) -> tokio::task::JoinHandle<()> {
    crate::files::sweep::spawn(ctx);
    let store = ctx.store.clone();
    let limits = ctx.limits.clone();
    tokio::spawn(async move {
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
    })
}
