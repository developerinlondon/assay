//! The audit screen's query: filters by actor, action, result and target,
//! free-text search, numbered pages with a total, and the facet counts the
//! filter menus show. Entries carry a display label, a result word and the
//! full event as one JSON document.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::model::perm;
use crate::console::perm_store::AuditSearch;
use crate::console::routes::{Access, Reply, Scope, caller, fail, flatten, internal};
use crate::console::store::{AuditRecord, OUTCOME_DENIED};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

const DEFAULT_PAGE_SIZE: i64 = 12;
const MAX_PAGE_SIZE: i64 = 100;

/// Stored action to the name the screen shows.
const LABELS: &[(&str, &str)] = &[
    ("authz.grant.add", "grant.added"),
    ("authz.grant.remove", "grant.removed"),
    ("authz.grant.deny", "grant.denied"),
    ("authz.grant.request", "grant.requested"),
    ("mail.send", "message.send"),
    ("agent.token_exchange", "token.exchanged"),
];

pub fn label(action: &str) -> &str {
    LABELS
        .iter()
        .find(|(stored, _)| *stored == action)
        .map_or(action, |(_, l)| l)
}

fn stored_actions(labels: &str) -> Vec<String> {
    let mut out = Vec::new();
    for l in labels.split(',').map(str::trim).filter(|l| !l.is_empty()) {
        let mut hit = false;
        for (stored, shown) in LABELS {
            if *shown == l {
                out.push((*stored).to_string());
                hit = true;
            }
        }
        if !hit {
            out.push(l.to_string());
        }
    }
    out
}

fn result_word(r: &AuditRecord) -> &'static str {
    let denied = r.outcome == OUTCOME_DENIED;
    match (label(&r.action), denied) {
        ("message.send" | "token.exchanged", false) => "allow",
        ("message.send" | "token.exchanged", true) => "deny",
        (_, false) => "ok",
        (_, true) => "deny",
    }
}

fn iso(secs: f64) -> String {
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

fn actor_json(r: &AuditRecord) -> Value {
    match r.actor.strip_prefix("user:") {
        Some(user) => json!({ "type": "human", "user": user.split('/').next().unwrap_or(user) }),
        None => json!({ "type": "agent", "did": r.actor }),
    }
}

fn event_json(r: &AuditRecord) -> Value {
    let mut doc = json!({
        "ref": r.id,
        "time": iso(r.created_at),
        "action": label(&r.action),
        "actor": actor_json(r),
        "tenant": r.tenant_id,
    });
    let grant = r.kind == "grant";
    let mut target = serde_json::Map::new();
    if let Some(s) = &r.subject {
        let bare = s
            .split_once(':')
            .filter(|(t, _)| t.starts_with("agentid_"))
            .map_or(s.as_str(), |(_, id)| id);
        target.insert("subject".into(), json!(bare));
    }
    let mut scope = Value::Null;
    let mut expires = Value::Null;
    if let Some(d) = r.detail.as_object() {
        for (k, v) in d {
            match k.as_str() {
                "note" | "via" | "before" | "after" => doc[k] = v.clone(),
                "scope" if grant => scope = v.clone(),
                "expires_at" if grant => expires = v.clone(),
                "object" | "relation" if grant => {}
                _ => {
                    target.insert(k.clone(), v.clone());
                }
            }
        }
    }
    doc["target"] = Value::Object(target);
    if grant {
        if doc.get("before").is_none() {
            doc["before"] = Value::Null;
        }
        let effect = if r.action == "authz.grant.add" {
            "allow"
        } else {
            "remove"
        };
        doc["grant"] = json!({ "effect": effect, "scope": scope, "expires_at": expires });
    }
    doc["result"] = json!(result_word(r));
    doc
}

fn page_json(r: &AuditRecord) -> Value {
    json!({
        "ref": r.id,
        "time": r.created_at,
        "actor": r.actor,
        "actor_type": if r.actor.starts_with("user:") { "human" } else { "agent" },
        "agent_did": r.agent_did,
        "action": label(&r.action),
        "stored_action": r.action,
        "kind": r.kind,
        "subject": r.subject,
        "detail": r.detail,
        "result": result_word(r),
        "count": r.count,
        "event": event_json(r),
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct SearchParams {
    pub since: Option<f64>,
    pub until: Option<f64>,
    pub actor: Option<String>,
    pub actor_type: Option<String>,
    /// Comma-separated display names (`grant.added,key.rotated`).
    pub actions: Option<String>,
    /// `allow`, `deny` or `ok`.
    pub result: Option<String>,
    pub target: Option<String>,
    pub q: Option<String>,
    pub page: Option<i64>,
    pub page_size: Option<i64>,
}

fn nonempty(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

pub async fn search(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(p): Query<SearchParams>,
) -> Response {
    flatten(search_inner(&ctx, &keys, &headers, p).await)
}

async fn search_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    p: SearchParams,
) -> Reply {
    let o = caller(headers, ctx, keys, Access::Read(Scope::AuditRead)).await?;
    let actor_kind = match nonempty(p.actor_type).as_deref() {
        None | Some("all") => None,
        Some(k @ ("human" | "agent")) => Some(k.to_string()),
        Some(_) => {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "actor_type is human or agent",
            ));
        }
    };
    let outcome = match nonempty(p.result).as_deref() {
        None | Some("any") => None,
        Some("deny" | "denied") => Some(OUTCOME_DENIED.to_string()),
        Some("allow" | "ok") => Some(crate::console::store::OUTCOME_OK.to_string()),
        Some(_) => return Err(fail(StatusCode::BAD_REQUEST, "result is allow, deny or ok")),
    };
    let search = AuditSearch {
        since: p.since,
        until: p.until,
        actor: nonempty(p.actor),
        actor_kind,
        actions: p.actions.as_deref().map(stored_actions).unwrap_or_default(),
        outcome,
        target: nonempty(p.target),
        text: nonempty(p.q),
        viewer: Some(o.user_id.clone()),
    };
    let size = p
        .page_size
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .clamp(1, MAX_PAGE_SIZE);
    let page = p.page.unwrap_or(1).max(1);
    let store = perm(ctx)?;
    let (rows, total) = store
        .search_audit(&o.tenant_id, &search, size, (page - 1) * size)
        .await
        .map_err(|e| internal("search audit", e))?;
    let all = store
        .search_audit(
            &o.tenant_id,
            &AuditSearch {
                viewer: Some(o.user_id.clone()),
                ..AuditSearch::default()
            },
            1,
            0,
        )
        .await
        .map_err(|e| internal("count audit", e))?
        .1;
    let pages = ((total + size - 1) / size).max(1);
    Ok(Json(json!({
        "events": rows.iter().map(page_json).collect::<Vec<_>>(),
        "total": total,
        "all": all,
        "page": page,
        "pages": pages,
        "page_size": size,
    }))
    .into_response())
}

pub async fn facets(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let o = caller(&headers, &ctx, &keys, Access::Read(Scope::AuditRead)).await?;
            let counts = perm(&ctx)?
                .audit_action_counts(&o.tenant_id)
                .await
                .map_err(|e| internal("audit facets", e))?;
            let mut actions: Vec<(String, i64)> = Vec::new();
            for (stored, n) in counts {
                let shown = label(&stored).to_string();
                match actions.iter_mut().find(|(l, _)| *l == shown) {
                    Some(e) => e.1 += n,
                    None => actions.push((shown, n)),
                }
            }
            actions.sort();
            Ok(Json(json!({
                "actions": actions.iter().map(|(a, n)| json!({ "action": a, "count": n })).collect::<Vec<_>>(),
            }))
            .into_response())
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_map_both_ways() {
        assert_eq!(label("authz.grant.add"), "grant.added");
        assert_eq!(label("agent.edited"), "agent.edited");
        assert_eq!(
            stored_actions("grant.added, agent.edited"),
            vec!["authz.grant.add".to_string(), "agent.edited".to_string()]
        );
    }
}
