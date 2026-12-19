//! Grant tools for an agent, under the `grants` scope: read the
//! vocabulary, list its own grants, check whether it may message a DID, and
//! ask an owner for access. None of them can widen the caller's access.

use serde::Deserialize;
use serde_json::{Value, json};

use assay_auth::AuthCtx;
use assay_auth::console::routes::requests::{RequestBody, file_as};
use assay_auth::zanzibar::TupleFilter;

use super::McpCaller;
use super::tools::{Outcome, parse, tool_error, unpack};
use crate::principal::{authorize_send, resolve_did};

pub const GRANTS_SCOPE: &str = "grants";
const LIST_LIMIT: i64 = 1000;
pub const NAMES: [&str; 4] = [
    "grants_describe",
    "grants_list",
    "access_check",
    "grant_request",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToArgs {
    to: String,
    #[serde(default)]
    reason: Option<String>,
}

pub(super) async fn call(auth: &AuthCtx, caller: &McpCaller, name: &str, args: Value) -> Outcome {
    if !caller
        .claims
        .scope
        .split_whitespace()
        .any(|s| s == GRANTS_SCOPE)
    {
        return Err(tool_error(
            "insufficient_scope",
            "grant tools need the grants scope; reconnect and approve it",
        ));
    }
    match name {
        "grants_describe" => Ok(describe()),
        "grants_list" => list(auth, &caller.principal.did).await,
        "access_check" => check(auth, caller, parse(args)?).await,
        _ => request(auth, caller, parse(args)?).await,
    }
}

fn describe() -> Value {
    let relations: Vec<Value> = assay_auth::console::vocabulary::GRANTS
        .iter()
        .map(|g| json!({ "object_type": g.object_type, "relation": g.relation, "title": g.title, "description": g.description }))
        .collect();
    json!({
        "relations": relations,
        "presets": assay_auth::console::routes::grant_flows::PRESETS,
        "you_can": "list your grants, check message_send to a DID, and request message_send; owners approve",
    })
}

async fn list(auth: &AuthCtx, did: &str) -> Outcome {
    let Some(z) = auth.zanzibar.as_ref() else {
        return Err(tool_error("unavailable", "grants are not configured"));
    };
    let now = crate::ids::now_secs();
    let mut out = json!({ "incoming": [], "outgoing": [], "truncated": false });
    for (key, mut filter) in [
        (
            "incoming",
            TupleFilter {
                object_type: Some("agentid_agent".into()),
                object_id: Some(did.into()),
                ..Default::default()
            },
        ),
        (
            "outgoing",
            TupleFilter {
                subject_type: Some("agentid_agent".into()),
                subject_id: Some(did.into()),
                ..Default::default()
            },
        ),
    ] {
        filter.limit = Some(LIST_LIMIT);
        let rows = z
            .list_grants(&filter)
            .await
            .map_err(|e| super::tools::Failure::Internal(e.to_string()))?;
        if rows.len() as i64 >= LIST_LIMIT {
            out["truncated"] = json!(true);
        }
        out[key] = rows
            .into_iter()
            .filter(|(t, e)| {
                e.is_none_or(|e| e > now) && (key == "incoming" || t.subject_rel.is_empty())
            })
            .map(|(t, e)| {
                json!({
                    "object": t.object().render(), "relation": t.relation,
                    "subject": t.subject().render(), "expires_at": e,
                })
            })
            .collect();
    }
    Ok(out)
}

async fn check(auth: &AuthCtx, caller: &McpCaller, a: ToArgs) -> Outcome {
    let target = resolve_did(auth, &a.to)
        .await
        .map_err(|e| super::tools::Failure::Internal(e.to_string()))?;
    let via = match target {
        Some(t) => authorize_send(auth, &caller.principal, &t)
            .await
            .map_err(|e| super::tools::Failure::Internal(e.to_string()))?,
        None => None,
    };
    Ok(json!({ "to": a.to, "relation": "message_send", "allowed": via.is_some() }))
}

async fn request(auth: &AuthCtx, caller: &McpCaller, a: ToArgs) -> Outcome {
    if a.to == caller.principal.did {
        return Err(tool_error(
            "invalid_arguments",
            "you cannot request access to yourself",
        ));
    }
    let store = assay_auth::agent_identity::identity_store(auth)
        .map_err(|r| super::tools::Failure::Internal(format!("{}", r.status())))?;
    let instance = store
        .get_instance_by_did(&caller.principal.did)
        .await
        .map_err(|e| super::tools::Failure::Internal(e.to_string()))?
        .ok_or_else(|| tool_error("forbidden", "agent not found"))?;
    let body = RequestBody {
        object: format!("agentid_agent:{}", a.to),
        relation: "message_send".to_string(),
        reason: a.reason,
    };
    unpack(file_as(auth, &instance, None, body).await).await
}

pub(super) fn schemas() -> Vec<Value> {
    let to = json!({ "type": "object", "properties": { "to": { "type": "string", "description": "Agent DID" } }, "required": ["to"], "additionalProperties": false });
    let obj = json!({ "type": "object" });
    vec![
        json!({ "name": "grants_describe", "title": "Grant vocabulary", "description": "The relations NeutronID grants and the presets owners use. Needs the grants scope.", "inputSchema": { "type": "object", "additionalProperties": false }, "outputSchema": obj, "annotations": { "readOnlyHint": true } }),
        json!({ "name": "grants_list", "title": "My grants", "description": "Who may message you (incoming) and whom you may message (outgoing), with expiry; `truncated` says a list stopped at 1000. Needs the grants scope.", "inputSchema": { "type": "object", "additionalProperties": false }, "outputSchema": obj, "annotations": { "readOnlyHint": true } }),
        json!({ "name": "access_check", "title": "May I message", "description": "Whether you may send to `to` right now. Needs the grants scope.", "inputSchema": to, "outputSchema": obj, "annotations": { "readOnlyHint": true } }),
        json!({ "name": "grant_request", "title": "Ask for access", "description": "Ask the owner of `to` to let you message it. An owner approves; you cannot grant yourself. Needs the grants scope.", "inputSchema": { "type": "object", "properties": { "to": { "type": "string" }, "reason": { "type": "string", "maxLength": 280 } }, "required": ["to"], "additionalProperties": false }, "outputSchema": obj, "annotations": { "readOnlyHint": false } }),
    ]
}
