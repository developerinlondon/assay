//! One agent's grants as services by actions: the setting, what it
//! resolves to, scope, expiry and who granted it, with any staged change
//! shown beside the live value.

use std::collections::{BTreeSet, HashMap};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::model::{Directory, Fail, Via, perm};
use crate::console::perm_store::StagedChange;
use crate::console::routes::{Access, Reply, Scope, caller, fail, flatten};
use crate::console::services::{MESSAGE_SEND_ACTION, MESSAGING, SERVICES};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

#[derive(Debug, Default, Deserialize)]
pub struct ViewParams {
    /// List every possible recipient, not only the ones with an entry.
    pub all: Option<bool>,
}

pub fn via_json(via: &Option<Via>, dir: &Directory) -> Value {
    match via {
        None => json!({ "result": "deny", "via": null }),
        Some(Via::Direct) => json!({ "result": "allow", "via": null }),
        Some(Via::Team(slug)) => json!({
            "result": "allow",
            "via": dir.team_by_slug(slug).map(|t| t.name.clone()).unwrap_or_else(|| slug.clone()),
        }),
    }
}

fn pending_json(c: &StagedChange) -> Value {
    json!({
        "id": c.id,
        "after": c.change["after"],
        "scope": c.change["scope"],
        "expires_at": c.change["expires_at"],
    })
}

fn staged_for<'a>(staged: &'a [StagedChange], key: &str) -> Option<&'a StagedChange> {
    staged.iter().find(|c| c.key == key)
}

pub fn action_key(subject: &str, service: &str, action: &str) -> String {
    format!("action:{subject}|{service}|{action}")
}

pub fn message_key(sender: &str, recipient: &str) -> String {
    format!("message:{sender}>{recipient}")
}

pub async fn view(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<ViewParams>,
) -> Response {
    flatten(view_inner(&ctx, &keys, &headers, &id, params).await)
}

async fn view_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
    params: ViewParams,
) -> Reply {
    let o = caller(headers, ctx, keys, Access::Read(Scope::GrantsRead)).await?;
    let dir = Directory::load(ctx, &o.tenant_id).await?;
    let agent = dir
        .by_ref(id)
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "agent not found"))?;
    let did = agent.instance.did.clone();
    let team = dir.team_of(&did);
    let staged = perm(ctx)?
        .list_staged(&o.tenant_id)
        .await
        .map_err(|e| crate::console::routes::internal("list staged", e))?;

    let mut scopes: BTreeSet<String> = dir
        .action_grants
        .iter()
        .filter_map(|g| g.scope.clone())
        .collect();
    let subscribed: HashMap<String, String> = crate::agent_identity::identity_store(ctx)?
        .list_subscriptions(&o.tenant_id)
        .await
        .map_err(|e| crate::console::routes::internal("list subscriptions", e))?
        .into_iter()
        .filter(|s| s.status == "active")
        .map(|s| (s.service_slug, s.service_did))
        .collect();
    let mut services = Vec::new();
    for svc in SERVICES {
        let mut actions = Vec::new();
        if svc.slug == MESSAGING {
            actions = message_rows(&dir, &did, &staged, params.all.unwrap_or(false));
        } else {
            for def in svc.actions {
                let st = dir.action_row(&did, svc.slug, def.name);
                let setting = match (&st.own, team) {
                    (Some(_), _) => "allow",
                    (None, Some(_)) => "inherit",
                    (None, None) => "deny",
                };
                if let Some(s) = st.own.as_ref().and_then(|g| g.scope.clone()) {
                    scopes.insert(s);
                }
                let pending =
                    staged_for(&staged, &action_key(&did, svc.slug, def.name)).map(pending_json);
                actions.push(json!({
                    "name": def.name,
                    "scope_kind": def.scope_kind,
                    "setting": setting,
                    "effective": via_json(&st.effective, &dir),
                    "team_default": dir.team_default(&did, svc.slug, def.name).is_some(),
                    "scope": st.own.as_ref().and_then(|g| g.scope.clone()),
                    "expires_at": st.own.as_ref().and_then(|g| g.expires_at),
                    "granted_by": st.own.as_ref().map(|g| g.granted_by.clone()),
                    "granted_at": st.own.as_ref().map(|g| g.granted_at),
                    "pending": pending,
                }));
            }
        }
        services.push(json!({
            "slug": svc.slug,
            "title": svc.title,
            "status": svc.status,
            "blurb": svc.blurb,
            "scope_noun": svc.scope_noun,
            "service_did": subscribed.get(svc.slug),
            "actions": actions,
        }));
    }
    let shown = services
        .iter()
        .find(|s| s["slug"] == MESSAGING)
        .and_then(|s| s["actions"].as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let peers = dir
        .agents
        .iter()
        .filter(|a| a.active() && a.instance.did != did)
        .count();
    Ok(Json(json!({
        "agent": super::agents::agent_json(&dir, agent, None),
        "team": team.map(|t| json!({ "slug": t.slug, "name": t.name })),
        "services": services,
        "other_recipients": peers.saturating_sub(shown),
        "scopes": scopes,
        "pending_count": staged.len(),
    }))
    .into_response())
}

fn message_rows(dir: &Directory, did: &str, staged: &[StagedChange], all: bool) -> Vec<Value> {
    let mut rows = Vec::new();
    for r in dir.agents.iter().filter(|r| r.instance.did != did) {
        let edge = dir.edge(did, &r.instance.did).cloned();
        let pending = staged_for(staged, &message_key(did, &r.instance.did)).map(pending_json);
        if !all && edge.is_none() && pending.is_none() {
            continue;
        }
        if !r.active() && edge.is_none() && pending.is_none() {
            continue;
        }
        let setting = match &edge {
            Some(Via::Direct) => "allow",
            _ if dir.team_of(did).is_some() => "inherit",
            _ => "deny",
        };
        rows.push(json!({
            "name": MESSAGE_SEND_ACTION,
            "scope_kind": "recipient",
            "recipient": { "id": r.instance.id, "did": r.instance.did, "name": r.name() },
            "setting": setting,
            "effective": via_json(&edge, dir),
            "team_default": dir.team_edges.contains(&(did.to_string(), r.instance.did.clone())),
            "pending": pending,
        }));
    }
    rows
}

pub fn vocabulary_json() -> Value {
    json!({ "services": SERVICES })
}

pub async fn services_vocabulary(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            caller(&headers, &ctx, &keys, Access::Read(Scope::GrantsRead)).await?;
            Ok::<_, Fail>(Json(vocabulary_json()).into_response())
        }
        .await,
    )
}
