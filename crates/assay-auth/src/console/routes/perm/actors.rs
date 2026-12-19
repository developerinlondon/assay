//! Actors: the principals of an Org. Every actor has a kind — `org`
//! (the Org itself), `service` or `agent` (instances), or `human`
//! (members) — and many-to-many relations between them (memberships,
//! subscriptions, messaging grants, team memberships) are ordinary
//! assay tuples, managed through the grants endpoints. This module
//! only lists the actors and describes the caller.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::model::{Agent, Directory};
use crate::console::orgs::ORG_PREFIX;
use crate::console::orgs::schema::org_did;
use crate::console::routes::{
    Access, Caller, ConsoleCaller, Reply, Scope, agent_instance, caller, console_store, fail,
    flatten, internal,
};
use crate::console::store::ConsoleStore;
use crate::console::tenancy::{ROLE_NONE, Role, granted_role};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

const KINDS: [&str; 4] = ["org", "service", "human", "agent"];

#[derive(Debug, Default, Deserialize)]
pub struct ActorsParams {
    /// Org to list actors in; defaults to the caller's acting Org.
    pub org: Option<String>,
    /// Comma-separated subset of `org,service,human,agent`.
    pub kind: Option<String>,
}

fn agent_kind(agent: &Agent) -> &'static str {
    match agent.profile.as_ref().and_then(|p| p.kind.as_deref()) {
        Some("service") => "service",
        _ => "agent",
    }
}

fn team_of(dir: &Directory, did: &str) -> Option<String> {
    dir.teams
        .iter()
        .find(|t| t.members.contains(did))
        .map(|t| t.slug.clone())
}

fn agent_actor(dir: &Directory, agent: &Agent) -> Value {
    json!({
        "kind": agent_kind(agent),
        "id": agent.instance.id,
        "did": agent.instance.did,
        "name": agent.name(),
        "status": agent.instance.status,
        "team": team_of(dir, &agent.instance.did),
        "org_id": dir.tenant,
    })
}

/// The caller as an actor: a signed-in human, a token's human, or the
/// agent (or service) a bearer belongs to, in the Org it acts in.
pub async fn self_actor(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(self_actor_inner(&ctx, &keys, &headers).await)
}

async fn self_actor_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap) -> Reply {
    // An agent describes itself without needing a role there; listing
    // other actors (see `list`) keeps the grants-read judgement.
    if let Some(inst) = agent_instance(headers, ctx).await? {
        let dir = Directory::load(ctx, &inst.tenant_id).await?;
        let agent = dir
            .agents
            .iter()
            .find(|a| a.instance.did == inst.did)
            .ok_or_else(|| fail(StatusCode::NOT_FOUND, "agent not found"))?;
        return Ok(Json(agent_actor(&dir, agent)).into_response());
    }
    let me = caller(headers, ctx, keys, Access::Read(Scope::GrantsRead)).await?;
    match &me.by {
        ConsoleCaller::Agent { did } => {
            let dir = Directory::load(ctx, &me.tenant_id).await?;
            let agent = dir
                .agents
                .iter()
                .find(|a| &a.instance.did == did)
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "agent not found"))?;
            Ok(Json(agent_actor(&dir, agent)).into_response())
        }
        _ => {
            let user = ctx
                .users
                .get_user_by_id(&me.user_id)
                .await
                .map_err(|e| internal("look up caller", e))?;
            Ok(Json(json!({
                "kind": "human",
                "id": me.user_id,
                "user_id": me.user_id,
                "did": user.as_ref().map(|u| u.did()),
                "email": user.as_ref().and_then(|u| u.email.clone()),
                "display_name": user.as_ref().and_then(|u| u.display_name.clone()),
                "role": me.role.map(|r| r.as_str()),
                "org_id": me.tenant_id,
            }))
            .into_response())
        }
    }
}

/// The Org to list: the `org` parameter when the caller belongs to it,
/// else the Org the caller acts in.
async fn target_org(
    store: &Arc<dyn ConsoleStore>,
    me: &Caller,
    requested: &Option<String>,
) -> Result<String, Box<Response>> {
    let Some(org) = requested else {
        return Ok(me.tenant_id.clone());
    };
    let allowed = match &me.by {
        ConsoleCaller::Agent { .. } => org == &me.tenant_id,
        _ => {
            org == &me.user_id
                || store
                    .principal_grants(&me.user_id)
                    .await
                    .map_err(|e| internal("read grants", e))?
                    .iter()
                    .any(|g| &g.org == org)
        }
    };
    if allowed {
        Ok(org.clone())
    } else {
        Err(fail(StatusCode::FORBIDDEN, "not a member of that Org"))
    }
}

/// Member humans of `org`, with the role each effectively holds there.
async fn human_actors(
    ctx: &AuthCtx,
    store: &Arc<dyn ConsoleStore>,
    org: &str,
) -> Result<Vec<Value>, Box<Response>> {
    let mut rows: Vec<_> = store
        .list_members(org)
        .await
        .map_err(|e| internal("list members", e))?
        .into_iter()
        .filter(|m| m.role != ROLE_NONE)
        .collect();
    let founder_has_row = store
        .get_member(org, org)
        .await
        .map_err(|e| internal("get founder", e))?
        .is_some();
    if !founder_has_row && !org.starts_with(ORG_PREFIX) {
        rows.insert(
            0,
            crate::console::tenancy_store::Member {
                tenant_id: org.to_string(),
                user_id: org.to_string(),
                role: Role::Owner.as_str().to_string(),
                created_at: 0.0,
                updated_at: 0.0,
            },
        );
    }
    let grants = store
        .org_grants(org)
        .await
        .map_err(|e| internal("org grants", e))?;
    let mut out = Vec::with_capacity(rows.len());
    for m in rows {
        let synthesized = m.user_id == org && !founder_has_row;
        let shown_role = match granted_role(&grants, &m.user_id, org) {
            Some(role) => role.as_str().to_string(),
            None if synthesized => Role::Owner.as_str().to_string(),
            None => continue,
        };
        let user = ctx
            .users
            .get_user_by_id(&m.user_id)
            .await
            .map_err(|e| internal("look up member", e))?;
        out.push(json!({
            "kind": "human",
            "id": m.user_id,
            "user_id": m.user_id,
            "display_name": user.as_ref().and_then(|u| u.display_name.clone()),
            "role": shown_role,
            "org_id": org,
        }));
    }
    Ok(out)
}

/// Agents and services of `org` among `kinds`; counts cover both kinds
/// whether or not they were asked for.
async fn instance_actors(
    ctx: &AuthCtx,
    org: &str,
    kinds: &[&str],
) -> Result<(Vec<Value>, usize, usize), Box<Response>> {
    let dir = Directory::load(ctx, org).await?;
    let (mut n_agent, mut n_service) = (0, 0);
    let mut out = Vec::new();
    for agent in &dir.agents {
        let kind = agent_kind(agent);
        if kind == "agent" {
            n_agent += 1;
        } else {
            n_service += 1;
        }
        if kinds.contains(&kind) {
            out.push(agent_actor(&dir, agent));
        }
    }
    Ok((out, n_agent, n_service))
}

/// Every actor in an Org, grouped by kind; `?kind=` narrows the list.
pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(params): Query<ActorsParams>,
) -> Response {
    flatten(list_inner(&ctx, &keys, &headers, params).await)
}

async fn list_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    params: ActorsParams,
) -> Reply {
    let me = caller(headers, ctx, keys, Access::Read(Scope::GrantsRead)).await?;
    let kinds: Vec<&str> = match &params.kind {
        None => KINDS.to_vec(),
        Some(raw) => {
            let mut out = Vec::new();
            for k in raw.split(',').map(str::trim).filter(|k| !k.is_empty()) {
                if !KINDS.contains(&k) {
                    return Err(fail(
                        StatusCode::BAD_REQUEST,
                        &format!("unknown actor kind: {k}"),
                    ));
                }
                out.push(k);
            }
            out
        }
    };
    let store = console_store(ctx)?;
    let org = target_org(&store, &me, &params.org).await?;

    let mut actors: Vec<Value> = Vec::new();
    let mut counts = json!({ "org": 0, "service": 0, "human": 0, "agent": 0 });

    counts["org"] = json!(1);
    if kinds.contains(&"org") {
        let name = ctx
            .users
            .get_tenant_name(&org)
            .await
            .map_err(|e| internal("get Org name", e))?;
        actors.push(json!({
            "kind": "org",
            "id": org,
            "org_id": org,
            "name": name,
            "did": org_did(&org),
        }));
    }
    // Counts always cover every kind, even when the list is filtered.
    let humans = human_actors(ctx, &store, &org).await?;
    counts["human"] = json!(humans.len());
    if kinds.contains(&"human") {
        actors.extend(humans);
    }
    if kinds.contains(&"agent") || kinds.contains(&"service") {
        let (instances, n_agent, n_service) = instance_actors(ctx, &org, &kinds).await?;
        counts["agent"] = json!(n_agent);
        counts["service"] = json!(n_service);
        actors.extend(instances);
    }

    Ok(Json(json!({ "org_id": org, "actors": actors, "counts": counts })).into_response())
}
