//! The upgrade that added `enrolled_by` and `added_by` attributes
//! pre-upgrade agents and their keys to their tenant's founder where nobody
//! else could have enrolled them or added a key.

use crate::console::account::{ACCOUNT_DELETED, ACCOUNT_PENDING, ACCOUNT_PURGING};
use crate::console::store::{AuditRecord, OUTCOME_OK};

/// `engine.migrations` module recording that the backfill ran.
pub const BACKFILL_MARKER: &str = "auth.enrolled_by_backfill";
pub const ENROLLED_BY_BACKFILLED: &str = "agent.enrolled_by_backfilled";
pub(crate) const DEAD_ACCOUNT: [&str; 3] = [ACCOUNT_PENDING, ACCOUNT_PURGING, ACCOUNT_DELETED];

/// Instances with no recorded enroller in tenants only the founder ever
/// held: no other member row, no invite, no member or danger-zone audit
/// row, and a founder account that exists and is not being deleted.
pub(crate) const CANDIDATES: &str = "SELECT i.id, i.tenant_id, i.did FROM auth.agent_instances i
     WHERE i.enrolled_by IS NULL
       AND EXISTS (SELECT 1 FROM auth.users u WHERE u.id = i.tenant_id)
       AND NOT EXISTS (SELECT 1 FROM auth.tenant_members m WHERE m.tenant_id = i.tenant_id
            AND NOT (m.user_id = i.tenant_id AND m.role IN ('owner', 'none')))
       AND NOT EXISTS (SELECT 1 FROM auth.tenant_invites v WHERE v.tenant_id = i.tenant_id)
       AND NOT EXISTS (SELECT 1 FROM auth.tenant_audit a WHERE a.tenant_id = i.tenant_id
            AND (a.kind = 'member' OR a.action LIKE 'danger.%'))
       AND NOT EXISTS (SELECT 1 FROM auth.account_state s WHERE s.user_id = i.tenant_id
            AND s.status IN (?, ?, ?))
     ORDER BY i.tenant_id, i.created_at, i.id";

pub(crate) fn record(tenant: &str, instance: &str, did: &str, now: f64) -> AuditRecord {
    AuditRecord {
        id: crate::console::routes::new_id("aud"),
        tenant_id: tenant.to_string(),
        created_at: now,
        last_at: now,
        kind: "agent".to_string(),
        action: ENROLLED_BY_BACKFILLED.to_string(),
        outcome: OUTCOME_OK.to_string(),
        actor: "system".to_string(),
        agent_did: Some(did.to_string()),
        key_id: None,
        subject: Some(did.to_string()),
        detail: serde_json::json!({
            "instance_id": instance,
            "enrolled_by_backfilled_at_upgrade": true,
        }),
        count: 1,
        dedupe_key: None,
        source: "system".to_string(),
        seq: None,
        prev_hash: None,
        hash: None,
        delegation: None,
        commit: Default::default(),
    }
}
