//! `last_seen_at` on agent records: when the agent last exchanged a token.

use serde_json::Value;

use crate::ctx::AuthCtx;

/// Add `last_seen_at` (and the key it used) to one agent record or an
/// array of them. Records without a successful exchange get `null`.
pub async fn annotate(ctx: &AuthCtx, tenant: &str, records: &mut Value) {
    let Some(store) = ctx.console.as_ref() else {
        return;
    };
    let seen = match store.last_seen(tenant).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "console: could not load last-seen");
            return;
        }
    };
    let mut apply = |record: &mut Value| {
        let id = record.get("id").and_then(Value::as_str).unwrap_or_default();
        let hit = seen.iter().find(|s| s.instance_id == id);
        if let Some(obj) = record.as_object_mut() {
            obj.insert(
                "last_seen_at".to_string(),
                hit.map_or(Value::Null, |s| s.last_seen_at.into()),
            );
            obj.insert(
                "last_seen_key_id".to_string(),
                hit.and_then(|s| s.key_id.clone())
                    .map_or(Value::Null, Value::from),
            );
        }
    };
    match records {
        Value::Array(items) => items.iter_mut().for_each(&mut apply),
        other => apply(other),
    }
}
