//! The messaging matrix: the `message_send` tuples between the tenant's
//! agents, with the audit trail's last grant per pair for the cell tooltip,
//! and `messaging`, what mail's own decision answers for every ordered pair
//! of active agents (the Org default and locks included).

use std::collections::{BTreeSet, HashMap};

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Json, Response};
use serde_json::{Value, json};

use super::model::{Directory, Via};
use crate::console::routes::{Access, Reply, Scope, caller, console_store, flatten, internal};
use crate::console::store::AuditQuery;
use crate::ctx::AuthCtx;
use crate::principal::messaging::{decide, org_default};
use crate::principal::{AGENT_TYPE, resolve_did};
use crate::state::AdminApiKeys;

const HISTORY_ROWS: i64 = 1000;

pub async fn view(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(view_inner(&ctx, &keys, &headers).await)
}

/// `(sender, recipient)` to the newest add event, as `(actor, at)`. A pair
/// whose newest event is a removal has no entry.
async fn history(
    ctx: &AuthCtx,
    tenant: &str,
) -> Result<HashMap<(String, String), (String, f64)>, Box<Response>> {
    let rows = console_store(ctx)?
        .list_audit(
            tenant,
            &AuditQuery {
                kind: Some("grant".to_string()),
                limit: HISTORY_ROWS,
                ..AuditQuery::default()
            },
        )
        .await
        .map_err(|e| internal("grant history", e))?;
    let prefix = format!("{AGENT_TYPE}:");
    let mut out: HashMap<(String, String), Option<(String, f64)>> = HashMap::new();
    for r in rows {
        if detail_str(&r.detail, "relation") != Some("message_send") {
            continue;
        }
        let (Some(object), Some(subject)) = (detail_str(&r.detail, "object"), r.subject.as_deref())
        else {
            continue;
        };
        let (Some(to), Some(from)) = (object.strip_prefix(&prefix), subject.strip_prefix(&prefix))
        else {
            continue;
        };
        out.entry((from.to_string(), to.to_string()))
            .or_insert_with(|| {
                (r.action == "authz.grant.add").then(|| (r.actor.clone(), r.created_at))
            });
    }
    Ok(out
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k, v)))
        .collect())
}

fn detail_str<'a>(detail: &'a Value, key: &str) -> Option<&'a str> {
    detail.get(key).and_then(Value::as_str)
}

async fn view_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap) -> Reply {
    let o = caller(headers, ctx, keys, Access::Read(Scope::GrantsRead)).await?;
    let dir = Directory::load(ctx, &o.tenant_id).await?;
    let history = history(ctx, &o.tenant_id).await?;
    let agents: Vec<Value> = dir
        .agents
        .iter()
        .map(|a| {
            let team = dir.team_of(&a.instance.did);
            json!({
                "id": a.instance.id,
                "did": a.instance.did,
                "name": a.name(),
                "status": a.instance.status,
                "team": team.map(|t| t.slug.clone()),
                "role": a.details.role,
            })
        })
        .collect();
    let teams: Vec<Value> = dir
        .teams
        .iter()
        .map(|t| {
            let count = dir
                .agents
                .iter()
                .filter(|a| t.members.contains(&a.instance.did))
                .count();
            json!({ "slug": t.slug, "name": t.name, "count": count })
        })
        .collect();
    let mut edges: Vec<Value> = Vec::new();
    let mut direct = 0usize;
    let mut team_pairs: BTreeSet<(&str, &str)> = BTreeSet::new();
    for ((from, to), via) in &dir.edges {
        let granted = history.get(&(from.clone(), to.clone()));
        let via_json = match via {
            Via::Direct => {
                direct += 1;
                Value::Null
            }
            Via::Team(slug) => {
                team_pairs.insert((slug.as_str(), to.as_str()));
                json!(slug)
            }
        };
        edges.push(json!({
            "from": from,
            "to": to,
            "via": via_json,
            "granted_by": granted.map(|g| g.0.clone()),
            "granted_at": granted.map(|g| g.1),
        }));
    }
    edges.sort_by_key(|e| {
        (
            e["from"].as_str().unwrap_or_default().to_string(),
            e["to"].as_str().unwrap_or_default().to_string(),
        )
    });
    let n = dir.agents.len();
    let messaging = effective(ctx, &o.tenant_id, &dir).await?;
    Ok(Json(json!({
        "agents": agents,
        "teams": teams,
        "edges": edges,
        "messaging": messaging,
        "stats": {
            "agents": n,
            "directed_pairs": n * n.saturating_sub(1),
            "allowed_pairs": dir.edges.len(),
            "tuples": direct + team_pairs.len(),
        },
    }))
    .into_response())
}

/// Mail's decision for every ordered pair of agents send would resolve.
async fn effective(ctx: &AuthCtx, tenant: &str, dir: &Directory) -> Result<Value, Box<Response>> {
    let default = org_default(ctx, tenant)
        .await
        .map_err(|e| internal("read messaging default", e))?;
    let mut principals = Vec::new();
    for a in dir.agents.iter().filter(|a| a.active()) {
        let live = resolve_did(ctx, &a.instance.did)
            .await
            .map_err(|e| internal("resolve agent", e))?;
        principals.extend(live);
    }
    let mut pairs = Vec::new();
    for from in &principals {
        for to in principals.iter().filter(|p| p.did != from.did) {
            let d = decide(ctx, from, to)
                .await
                .map_err(|e| internal("messaging decision", e))?;
            pairs.push(json!({
                "from": from.did,
                "to": to.did,
                "allowed": d.grant().is_some(),
                "path": d.as_str(),
            }));
        }
    }
    Ok(json!({ "agent_messaging_default": default.as_str(), "pairs": pairs }))
}
