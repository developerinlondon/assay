//! Files and storage audit events (§10.6): one row in `mail.audit`, and in
//! the tenant's console feed when the engine runs with a console.

use serde_json::Value;

use crate::types::{AuditEntry, MailCtx};

pub async fn record(ctx: &MailCtx, tenant_id: &str, actor: &str, action: &str, detail: Value) {
    let entry = AuditEntry {
        actor_did: actor,
        action,
        message_id: None,
        detail: detail.clone(),
    };
    if let Err(e) = ctx.store.audit(&entry).await {
        tracing::warn!(error = %e, action, "files: audit write failed");
    }
    if let Some(auth) = ctx.auth.as_ref() {
        use assay_auth::console::routes::audit::{Event, record};
        record(
            auth,
            Event::new(tenant_id, "storage", action, actor).detail(detail),
        )
        .await;
    }
}
