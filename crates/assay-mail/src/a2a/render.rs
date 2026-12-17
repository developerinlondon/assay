//! Stored messages and tasks as A2A v1.0 JSON (camelCase, ProtoJSON enums).

use serde_json::{Map, Value, json};

use crate::ids::now_secs;
use crate::parts::RESERVED_PREFIX;
use crate::types::{Stored, TASK_FAILED, TaskInfo, is_terminal};

pub fn role(task: &TaskInfo, sender_did: &str) -> &'static str {
    if sender_did == task.sender_did {
        "ROLE_USER"
    } else {
        "ROLE_AGENT"
    }
}

pub fn task_state(state: &str) -> String {
    format!("TASK_STATE_{}", state.to_ascii_uppercase())
}

/// `TASK_STATE_*` back to the stored name; `None` for anything else.
pub fn parse_task_state(raw: &str) -> Option<&'static str> {
    let name = raw.strip_prefix("TASK_STATE_")?.to_ascii_lowercase();
    [
        "submitted",
        "working",
        "completed",
        "failed",
        "canceled",
        "input_required",
        "rejected",
        "auth_required",
    ]
    .into_iter()
    .find(|s| *s == name)
}

/// RFC 3339 UTC with millisecond precision.
pub fn timestamp(secs: f64) -> String {
    let millis = (secs * 1000.0).round() as i64;
    let (days, ms_of_day) = (millis.div_euclid(86_400_000), millis.rem_euclid(86_400_000));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, rest) = (ms_of_day / 3_600_000, ms_of_day % 3_600_000);
    let (min, rest) = (rest / 60_000, rest % 60_000);
    let (s, ms) = (rest / 1000, rest % 1000);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{min:02}:{s:02}.{ms:03}Z")
}

fn sender_meta(stored: &Stored) -> Value {
    let m = &stored.message;
    json!({
        "did": m.sender_did,
        "verified": true,
        "tenantId": m.tenant_id,
    })
}

pub fn message(stored: &Stored) -> Value {
    message_with(stored, true)
}

/// `inline_raw = false` leaves raw file bytes out (listings).
pub fn message_with(stored: &Stored, inline_raw: bool) -> Value {
    let m = &stored.message;
    let mut metadata = Map::new();
    let mut put = |k: &str, v: Value| {
        metadata.insert(format!("{RESERVED_PREFIX}{k}"), v);
    };
    put("sender", sender_meta(stored));
    put("recipient", json!(m.recipient_did));
    put("messageId", json!(m.id));
    put("kind", json!(m.kind));
    put("hopCount", json!(m.hop_count));
    put("trust", json!("untrusted_data"));
    if !m.subject.is_empty() {
        put("subject", json!(m.subject));
    }
    json!({
        "messageId": m.message_ref,
        "contextId": m.thread_id,
        "taskId": m.task_id,
        "role": role(&stored.task, &m.sender_did),
        "parts": stored
            .parts
            .iter()
            .map(|p| if inline_raw { p.to_a2a() } else { p.to_a2a_without_raw() })
            .collect::<Vec<_>>(),
        "metadata": metadata,
    })
}

/// The task's displayed state: a task whose root expired before settling
/// reads as failed.
fn effective_state(task: &TaskInfo, root_expired: bool) -> &str {
    if root_expired && !is_terminal(&task.state) {
        TASK_FAILED
    } else {
        task.state.as_str()
    }
}

/// `messages` are the task's messages, oldest first, with parts.
pub fn task(
    task: &TaskInfo,
    messages: &[Stored],
    history_length: Option<usize>,
    inline_raw: bool,
) -> Value {
    let root = messages.iter().find(|s| s.message.id == task.id);
    let root_expired = root
        .and_then(|r| r.message.expires_at)
        .is_some_and(|t| t <= now_secs());
    let mut status = json!({
        "state": task_state(effective_state(task, root_expired)),
        "timestamp": timestamp(task.updated_at),
    });
    if let Some(id) = &task.status_message
        && let Some(s) = messages.iter().find(|s| &s.message.id == id)
    {
        status["message"] = message_with(s, inline_raw);
    }
    let keep = history_length.unwrap_or(usize::MAX);
    let skip = messages.len().saturating_sub(keep);
    let history: Vec<Value> = messages
        .iter()
        .skip(skip)
        .map(|m| message_with(m, inline_raw))
        .collect();
    let context_id = root.map_or_else(
        || {
            messages
                .first()
                .map(|s| s.message.thread_id.clone())
                .unwrap_or_default()
        },
        |r| r.message.thread_id.clone(),
    );
    let mut metadata = Map::new();
    metadata.insert(format!("{RESERVED_PREFIX}sender"), json!(task.sender_did));
    metadata.insert(
        format!("{RESERVED_PREFIX}recipient"),
        json!(task.recipient_did),
    );
    if let Some(reason) = &task.status_reason {
        metadata.insert(format!("{RESERVED_PREFIX}reason"), json!(reason));
    }
    let mut out = json!({
        "id": task.id,
        "contextId": context_id,
        "status": status,
        "metadata": metadata,
    });
    if keep > 0 {
        out["history"] = json!(history);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_rfc3339_utc() {
        assert_eq!(timestamp(0.0), "1970-01-01T00:00:00.000Z");
        assert_eq!(timestamp(1_766_000_000.5), "2025-12-17T19:33:20.500Z");
        assert_eq!(timestamp(951_782_400.0), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn task_states_round_trip_through_protojson_names() {
        for s in ["submitted", "input_required", "canceled"] {
            assert_eq!(parse_task_state(&task_state(s)), Some(s));
        }
        assert_eq!(parse_task_state("TASK_STATE_UNSPECIFIED"), None);
        assert_eq!(parse_task_state("completed"), None);
    }
}
