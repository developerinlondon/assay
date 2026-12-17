//! Threshold notifications (§9.6): 80% and 100% of the tenant quota and of
//! each agent cap, once per upward crossing, re-armed below 75%, and at
//! most `threshold_notifications_per_scope_day` per scope per day. Every
//! crossing is audited; notified ones also go out as a `storage.threshold`
//! engine event (category `storage`) for the owner, and the agent for its
//! own cap.

use assay_domain::events::{NewEvent, Subsystem};
use serde_json::json;

use super::{audit, limits};
use crate::events::EVENT_NAMESPACE;
use crate::ids::now_secs;
use crate::store::files_sql::day_window;
use crate::types::MailCtx;

pub const THRESHOLD_EVENT: &str = "storage.threshold";
const LEVELS: [i32; 2] = [100, 80];
const REARM_BELOW: f64 = 0.75;

/// The level `used` sits at now, given the level already fired.
pub fn next_level(used: i64, limit: i64, fired: i32) -> i32 {
    if limit <= 0 {
        return 0;
    }
    let ratio = used as f64 / limit as f64;
    if ratio < REARM_BELOW {
        return 0;
    }
    let reached = LEVELS
        .into_iter()
        .find(|l| ratio * 100.0 >= f64::from(*l))
        .unwrap_or(0);
    reached.max(fired)
}

async fn check(ctx: &MailCtx, tenant_id: &str, did: Option<&str>, used: i64, limit: i64) {
    let scope_key = match did {
        Some(d) => format!("a:{d}"),
        None => format!("t:{tenant_id}"),
    };
    let result: anyhow::Result<()> = async {
        let fired = ctx.store.alert_level(&scope_key).await?;
        let level = next_level(used, limit, fired);
        if level == fired {
            return Ok(());
        }
        ctx.store
            .set_alert_level(&scope_key, level, now_secs())
            .await?;
        if level <= fired {
            return Ok(());
        }
        let detail = json!({
            "scope": if did.is_some() { "agent" } else { "tenant" },
            "did": did, "level": level, "used": used, "limit": limit,
        });
        let cap = ctx.files.cfg.threshold_notifications_per_scope_day;
        let allowed = ctx
            .store
            .rate_take(&format!("nt:{scope_key}"), day_window(now_secs()), 1, cap)
            .await?
            .is_some();
        let mut audited = detail.clone();
        audited["notified"] = json!(allowed);
        audit::record(
            ctx,
            tenant_id,
            did.unwrap_or(tenant_id),
            THRESHOLD_EVENT,
            audited,
        )
        .await;
        if allowed {
            let mut payload = detail;
            payload["tenant_id"] = json!(tenant_id);
            payload["category"] = json!("storage");
            payload["audience"] = json!(if did.is_some() {
                ["owner", "agent"].as_slice()
            } else {
                ["owner"].as_slice()
            });
            publish(ctx, THRESHOLD_EVENT, payload).await;
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::warn!(error = %e, "files: threshold check failed");
    }
}

pub const REQUEST_CREATED_EVENT: &str = "storage.request_created";
pub const REQUEST_DECIDED_EVENT: &str = "storage.request_decided";

/// One `storage` engine event. Email delivery of these events arrives with
/// the 0.7.9 NotificationMailer; until then they are events and audit rows.
pub async fn publish(ctx: &MailCtx, kind: &str, payload: serde_json::Value) {
    let event = NewEvent {
        namespace: EVENT_NAMESPACE,
        subsystem: Subsystem::System,
        kind,
        payload,
    };
    if let Err(e) = ctx.bus.publish_committed(event).await {
        tracing::warn!(error = %e, kind, "files: storage event publish failed");
    }
}

/// Re-evaluate the tenant and the agent after usage moved.
pub async fn after_change(ctx: &MailCtx, tenant_id: &str, did: &str) {
    let Ok(l) = limits::for_tenant(ctx, tenant_id).await else {
        return;
    };
    if let Ok(t) = ctx.store.tenant_usage(tenant_id).await {
        check(ctx, tenant_id, None, t.used(), l.quota_bytes).await;
    }
    if let Ok(a) = ctx.store.agent_usage(tenant_id, did).await
        && let (Some(cap), _) = limits::agent_cap(a.cap_bytes, &l)
    {
        check(ctx, tenant_id, Some(did), a.usage.used(), cap).await;
    }
}

#[cfg(test)]
mod tests {
    use super::next_level;

    #[test]
    fn levels_fire_on_the_way_up_and_rearm_below_75() {
        assert_eq!(next_level(79, 100, 0), 0);
        assert_eq!(next_level(80, 100, 0), 80);
        assert_eq!(next_level(90, 100, 80), 80);
        assert_eq!(next_level(100, 100, 80), 100);
        assert_eq!(next_level(85, 100, 100), 100);
        assert_eq!(next_level(76, 100, 80), 80);
        assert_eq!(next_level(74, 100, 80), 0);
        assert_eq!(next_level(5, 0, 0), 0);
    }
}
