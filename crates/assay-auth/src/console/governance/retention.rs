//! Audit retention. A longer window applies at once; a shorter one waits
//! out a delay, is emailed to the owners and can be cancelled. Pruning
//! removes only a contiguous prefix of the chain, never rows the export
//! sink has not delivered (unless they are older than the grace period),
//! and writes a chained `audit.retention.prune` row first.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use crate::console::audit_store::AuditSettings;
use crate::console::routes::audit::{Event, record};
use crate::console::routes::{
    Access, Reply, caller, console_store, fail, flatten, internal, new_id, now_secs,
};
use crate::console::store::{AuditRecord, ConsoleStore, OUTCOME_OK};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

pub const DEFAULT_DAYS: i64 = 365;
pub const MIN_DAYS: i64 = 30;
pub const MAX_DAYS: i64 = 3650;
/// A shorter retention waits this long, like the danger zone.
pub const DECREASE_DELAY_SECS: f64 = 7.0 * 86_400.0;
/// Rows the sink has not taken are kept this long past retention.
pub const SINK_GRACE_DAYS: i64 = 30;
const DAY: f64 = 86_400.0;
const PRUNE_SCAN: i64 = 1000;

fn defaults(tenant: &str) -> AuditSettings {
    AuditSettings {
        tenant_id: tenant.to_string(),
        retention_days: DEFAULT_DAYS,
        pending_days: None,
        pending_at: None,
        updated_at: 0.0,
    }
}

async fn current(store: &dyn ConsoleStore, tenant: &str) -> Result<AuditSettings, Box<Response>> {
    Ok(store
        .audit_settings(tenant)
        .await
        .map_err(|e| internal("audit settings", e))?
        .unwrap_or_else(|| defaults(tenant)))
}

pub async fn get(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Owner).await?;
            let s = current(console_store(&ctx)?.as_ref(), &owner.tenant_id).await?;
            Ok(Json(s).into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionBody {
    pub days: i64,
}

pub async fn put(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<RetentionBody>,
) -> Response {
    flatten(put_inner(&ctx, &keys, &headers, body.days).await)
}

async fn put_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap, days: i64) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Owner).await?;
    if !(MIN_DAYS..=MAX_DAYS).contains(&days) {
        return Err(fail(StatusCode::BAD_REQUEST, "days must be 30 to 3650"));
    }
    let store = console_store(ctx)?;
    let mut s = current(store.as_ref(), &owner.tenant_id).await?;
    let now = now_secs();
    let from = s.retention_days;
    let action = if days >= from {
        s.retention_days = days;
        s.pending_days = None;
        s.pending_at = None;
        "audit.retention.change"
    } else {
        s.pending_days = Some(days);
        s.pending_at = Some(now + DECREASE_DELAY_SECS);
        "audit.retention.scheduled"
    };
    s.updated_at = now;
    store
        .put_audit_settings(&s)
        .await
        .map_err(|e| internal("audit settings", e))?;
    record(
        ctx,
        Event::new(&owner.tenant_id, "audit", action, &owner.actor())
            .detail(json!({ "from_days": from, "to_days": days, "effective_at_us": s.pending_at.map(crate::console::chain::micros) })),
    )
    .await;
    if action == "audit.retention.scheduled" {
        crate::console::notify::owners_event(
            ctx,
            &owner.tenant_id,
            "NeutronID: audit retention will be shortened",
            &format!("Audit retention for your tenant drops from {from} to {days} days in 7 days. Older audit rows will then be deleted.\n\nIf you did not ask for this, cancel it under Audit in the NeutronID console."),
        )
        .await;
    }
    Ok(Json(s).into_response())
}

/// Cancel a pending decrease.
pub async fn cancel(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Owner).await?;
            let store = console_store(&ctx)?;
            let mut s = current(store.as_ref(), &owner.tenant_id).await?;
            if s.pending_days.is_none() {
                return Err(fail(StatusCode::NOT_FOUND, "no pending change"));
            }
            s.pending_days = None;
            s.pending_at = None;
            s.updated_at = now_secs();
            store
                .put_audit_settings(&s)
                .await
                .map_err(|e| internal("audit settings", e))?;
            record(
                &ctx,
                Event::new(
                    &owner.tenant_id,
                    "audit",
                    "audit.retention.cancel",
                    &owner.actor(),
                ),
            )
            .await;
            Ok(Json(s).into_response())
        }
        .await,
    )
}

/// The last seq that may go: contiguous from the anchor, older than the
/// cutoff, and delivered to the sink unless past the grace period.
async fn prunable_through(
    store: &dyn ConsoleStore,
    tenant: &str,
    anchor: i64,
    cutoff: f64,
    sink_cursor: Option<i64>,
    hard_cutoff: f64,
) -> anyhow::Result<Option<(i64, String)>> {
    let mut last = None;
    let mut after = anchor;
    loop {
        let rows = store.audit_chain(tenant, after, PRUNE_SCAN).await?;
        for r in &rows {
            let seq = r.seq.unwrap_or(0);
            let delivered = sink_cursor.is_none_or(|c| seq <= c) || r.created_at < hard_cutoff;
            if seq != after + 1 || r.created_at >= cutoff || !delivered {
                return Ok(last);
            }
            last = Some((seq, r.hash.clone().unwrap_or_default()));
            after = seq;
        }
        if (rows.len() as i64) < PRUNE_SCAN {
            return Ok(last);
        }
    }
}

/// Apply due decreases and prune every tenant once.
pub async fn retention_pass(ctx: &AuthCtx) -> anyhow::Result<u64> {
    let Some(store) = ctx.console.as_ref() else {
        return Ok(0);
    };
    let now = now_secs();
    let mut deleted = 0;
    for tenant in store.audit_tenants().await? {
        let mut s = store
            .audit_settings(&tenant)
            .await?
            .unwrap_or_else(|| defaults(&tenant));
        if let (Some(days), Some(at)) = (s.pending_days, s.pending_at)
            && at <= now
        {
            let from = s.retention_days;
            s.retention_days = days;
            s.pending_days = None;
            s.pending_at = None;
            s.updated_at = now;
            store.put_audit_settings(&s).await?;
            record(
                ctx,
                Event::new(&tenant, "audit", "audit.retention.change", "system")
                    .source("system")
                    .detail(json!({ "from_days": from, "to_days": days })),
            )
            .await;
        }
        let Some(head) = store.audit_head(&tenant).await? else {
            continue;
        };
        let cutoff = now - s.retention_days as f64 * DAY;
        let hard = now - (s.retention_days + SINK_GRACE_DAYS) as f64 * DAY;
        let cursor = store.audit_sink(&tenant).await?.map(|k| k.cursor_seq);
        let Some((through, through_hash)) = prunable_through(
            store.as_ref(),
            &tenant,
            head.anchor_seq,
            cutoff,
            cursor,
            hard,
        )
        .await?
        else {
            continue;
        };
        let marker = AuditRecord {
            id: new_id("aud"),
            tenant_id: tenant.clone(),
            created_at: now,
            last_at: now,
            kind: "audit".to_string(),
            action: "audit.retention.prune".to_string(),
            outcome: OUTCOME_OK.to_string(),
            actor: "system".to_string(),
            agent_did: None,
            key_id: None,
            subject: None,
            detail: json!({
                "from_seq": head.anchor_seq + 1,
                "through_seq": through,
                "through_hash": through_hash,
                "retention_days": s.retention_days,
            }),
            count: 1,
            dedupe_key: None,
            source: "system".to_string(),
            seq: None,
            prev_hash: None,
            hash: None,
            delegation: None,
            commit: Default::default(),
        };
        deleted += store.prune_audit(&marker, through, cutoff).await?.deleted;
    }
    Ok(deleted)
}
