//! Agents as the permissions console lists and edits them: team, catalog
//! id, runtime, custodian and explicit grant count, plus the console-side
//! details the identity tables do not carry.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::model::{Agent, Directory, Fail, perm};
use crate::agent_lifecycle::profile::ProfilePatch;
use crate::authz::catalogue::role_policy;
use crate::console::routes::audit::{Event, record};
use crate::console::routes::subjects::{group_object, live_subject};
use crate::console::routes::tenant::members::keep_an_owner;
use crate::console::routes::{
    Access, Reply, Scope, caller, console_store, fail, flatten, internal, now_secs, zanzibar,
};
use crate::console::tenancy::{ROLE_NONE, Role, effective_role};
use crate::ctx::AuthCtx;
use crate::principal::{
    AGENT_TYPE, CallerError, MEMBER_RELATION, Principal, PrincipalKind, caller_principal,
};
use crate::state::AdminApiKeys;
use crate::zanzibar::{SubjectRef, Tuple};

const MAX_TAGS: usize = 12;

fn model_of(agent: &Agent) -> Option<String> {
    let p = agent.profile.as_ref()?;
    p.runtime.clone().or_else(|| {
        p.model_backends
            .iter()
            .find_map(|b| b.label.clone().or_else(|| b.model.clone()))
    })
}

pub fn agent_json(dir: &Directory, a: &Agent, last_seen: Option<f64>) -> Value {
    let team = dir.team_of(&a.instance.did);
    json!({
        "id": a.instance.id,
        "did": a.instance.did,
        "slug": a.instance.slug,
        "name": a.name(),
        "status": a.instance.status,
        "description": a.profile.as_ref().and_then(|p| p.description.clone()),
        "team": team.map(|t| json!({ "slug": t.slug, "name": t.name })),
        "catalog_id": a.details.catalog_id,
        "model": model_of(a),
        "harness": a.profile.as_ref().and_then(|p| p.runtime.clone()),
        "runs_on": a.details.runs_on,
        "avatar": a.details.avatar,
        "role": a.details.role,
        "tags": a.details.tags,
        "last_seen_at": last_seen,
        "grants": dir.explicit_grants(&a.instance.did),
        "created_at": a.instance.created_at,
        "registered_by": a.instance.enrolled_by,
        "custody": a.instance.custody,
    })
}

async fn last_seen(
    ctx: &AuthCtx,
    tenant: &str,
) -> Result<std::collections::HashMap<String, f64>, Fail> {
    Ok(console_store(ctx)?
        .last_seen(tenant)
        .await
        .map_err(|e| internal("last seen", e))?
        .into_iter()
        .map(|l| (l.instance_id, l.last_seen_at))
        .collect())
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(list_inner(&ctx, &keys, &headers).await)
}

async fn list_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap) -> Reply {
    let o = caller(headers, ctx, keys, Access::Read(Scope::GrantsRead)).await?;
    let dir = Directory::load(ctx, &o.tenant_id).await?;
    let seen = last_seen(ctx, &o.tenant_id).await?;
    let agents: Vec<Value> = dir
        .agents
        .iter()
        .map(|a| agent_json(&dir, a, seen.get(&a.instance.id).copied()))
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
    let active = dir.agents.iter().filter(|a| a.active()).count();
    Ok(Json(json!({
        "tenant_id": o.tenant_id,
        "role": o.role.map(Role::as_str),
        "agents": agents,
        "teams": teams,
        "counts": { "all": dir.agents.len(), "active": active, "revoked": dir.agents.len() - active },
    }))
    .into_response())
}

pub async fn get_one(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(
        async {
            let o = caller(&headers, &ctx, &keys, Access::Read(Scope::GrantsRead)).await?;
            let dir = Directory::load(&ctx, &o.tenant_id).await?;
            let a = dir
                .by_ref(&id)
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "agent not found"))?;
            let seen = last_seen(&ctx, &o.tenant_id).await?;
            Ok(Json(agent_json(&dir, a, seen.get(&a.instance.id).copied())).into_response())
        }
        .await,
    )
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditBody {
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub role: Option<String>,
    pub tags: Option<Vec<String>>,
    /// Group slug; empty removes the agent from its team.
    pub team: Option<String>,
    pub catalog_id: Option<String>,
    pub runtime: Option<String>,
    pub runs_on: Option<String>,
}

fn printable(s: &str, max: usize) -> bool {
    s.chars().count() <= max && !s.chars().any(char::is_control)
}

fn slugish(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
}

fn bad(message: &str) -> Box<Response> {
    fail(StatusCode::BAD_REQUEST, message)
}

fn clear_or(raw: Option<String>, max: usize, what: &str) -> Result<Option<Option<String>>, Fail> {
    match raw.map(|s| s.trim().to_string()) {
        None => Ok(None),
        Some(s) if s.is_empty() => Ok(Some(None)),
        Some(s) if printable(&s, max) => Ok(Some(Some(s))),
        Some(_) => Err(bad(&format!(
            "{what} must be at most {max} printable characters"
        ))),
    }
}

pub async fn edit(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<EditBody>,
) -> Response {
    flatten(edit_inner(&ctx, &keys, &headers, &id, body).await)
}

async fn edit_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
    body: EditBody,
) -> Reply {
    let o = caller(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    let dir = Directory::load(ctx, &o.tenant_id).await?;
    let agent = dir
        .by_ref(id)
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "agent not found"))?;
    let mut details = agent.details.clone();
    let mut changed: Vec<&str> = Vec::new();

    if let Some(v) = clear_or(body.display_name, 80, "display_name")? {
        let name = v.ok_or_else(|| bad("display_name cannot be empty"))?;
        details.display_name = Some(name);
        changed.push("display name");
    }
    if let Some(v) = clear_or(body.role, 64, "role")? {
        details.role = v;
        changed.push("role");
    }
    if let Some(v) = clear_or(body.runs_on, 64, "runs_on")? {
        details.runs_on = v;
        changed.push("runs on");
    }
    if let Some(v) = clear_or(body.catalog_id, 64, "catalog_id")? {
        if v.as_deref().is_some_and(|c| !slugish(c, 64)) {
            return Err(bad("catalog_id must be lowercase letters, digits, - _ ."));
        }
        details.catalog_id = v;
        changed.push("catalog id");
    }
    if let Some(tags) = body.tags {
        let mut clean: Vec<String> = Vec::new();
        for t in tags {
            let t = t.trim().to_lowercase();
            if !slugish(&t, 32) {
                return Err(bad("tags are 1 to 32 characters of a-z, 0-9, - _ ."));
            }
            if !clean.contains(&t) {
                clean.push(t);
            }
        }
        if clean.len() > MAX_TAGS {
            return Err(bad("at most 12 tags"));
        }
        details.tags = clean;
        changed.push("capability tags");
    }

    let mut patch = ProfilePatch::default();
    if let Some(v) = clear_or(body.description, 600, "description")? {
        patch.description = Some(v.unwrap_or_default());
        changed.push("description");
    }
    if let Some(v) = clear_or(body.runtime, 64, "runtime")? {
        patch.runtime = Some(v.ok_or_else(|| bad("runtime cannot be empty"))?);
        changed.push("runtime");
    }
    if !patch.is_empty() {
        let update = patch.validate().map_err(|m| bad(&m))?;
        crate::agent_identity::identity_store(ctx)?
            .patch_profile(&agent.instance.id, &o.tenant_id, &update, now_secs())
            .await
            .map_err(|e| internal("store profile", e))?;
    }
    if let Some(slug) = body.team.map(|s| s.trim().to_string()) {
        set_team(ctx, &dir, agent, &slug).await?;
        changed.push("team");
    }

    details.updated_at = now_secs();
    perm(ctx)?
        .put_agent_details(&details)
        .await
        .map_err(|e| internal("store agent details", e))?;
    if !changed.is_empty() {
        record(
            ctx,
            Event::new(&o.tenant_id, "agent", "agent.edited", &o.actor())
                .agent(&agent.instance.did)
                .subject(&agent.instance.did)
                .detail(json!({ "changed": changed })),
        )
        .await;
    }
    let dir = Directory::load(ctx, &o.tenant_id).await?;
    let a = dir
        .by_ref(&agent.instance.id)
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "agent not found"))?;
    Ok(Json(agent_json(&dir, a, None)).into_response())
}

/// Move the agent to the team named `slug`: out of every team it is a
/// direct member of, into the new one. Membership through a nested team is
/// left alone.
async fn set_team(ctx: &AuthCtx, dir: &Directory, agent: &Agent, slug: &str) -> Result<(), Fail> {
    let z = zanzibar(ctx)?;
    let subject = SubjectRef::direct(AGENT_TYPE, agent.instance.did.clone());
    if !slug.is_empty() {
        dir.team_by_slug(slug)
            .ok_or_else(|| fail(StatusCode::NOT_FOUND, "team not found"))?;
        live_subject(
            ctx,
            &dir.tenant,
            &format!("{AGENT_TYPE}:{}", agent.instance.did),
        )
        .await?;
    }
    for team in &dir.teams {
        if team.slug == slug {
            continue;
        }
        z.delete_tuple(&Tuple::direct(
            group_object(&dir.tenant, &team.slug),
            MEMBER_RELATION,
            subject.clone(),
        ))
        .await
        .map_err(|e| internal("leave team", e))?;
    }
    if !slug.is_empty() {
        z.write_tuple(&Tuple::direct(
            group_object(&dir.tenant, slug),
            MEMBER_RELATION,
            subject,
        ))
        .await
        .map_err(|e| internal("join team", e))?;
    }
    Ok(())
}

/// An agent changes its own avatar at most once in this many seconds.
const OWN_AVATAR_EVERY_SECS: f64 = 10.0;
const AVATAR_MAX_BYTES: usize = 256 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvatarBody {
    pub data_url: String,
}

/// Decode a `data:image/png;base64,...` or `data:image/svg+xml;base64,...`
/// URL and check the bytes are what the type claims. An SVG is only ever
/// shown through an image element, and one carrying script is refused anyway.
pub fn check_avatar(data_url: &str) -> Result<(), Fail> {
    let (head, payload) = data_url
        .split_once(',')
        .ok_or_else(|| bad("avatar must be a base64 data URL"))?;
    let kind = match head {
        "data:image/png;base64" => "png",
        "data:image/svg+xml;base64" => "svg",
        _ => return Err(bad("avatar must be a PNG or SVG")),
    };
    let bytes = data_encoding::BASE64
        .decode(payload.as_bytes())
        .map_err(|_| bad("avatar is not valid base64"))?;
    if bytes.len() > AVATAR_MAX_BYTES {
        return Err(bad("avatar must be at most 256 KB"));
    }
    let valid = match kind {
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        _ => {
            let text =
                std::str::from_utf8(&bytes).map_err(|_| bad("the file is not a valid SVG"))?;
            super::svg::check(text).map_err(bad)?;
            true
        }
    };
    if valid {
        Ok(())
    } else {
        Err(bad("the file is not a valid PNG or SVG"))
    }
}

pub async fn set_avatar(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<AvatarBody>,
) -> Response {
    flatten(
        async {
            check_avatar(&body.data_url)?;
            change_avatar(&ctx, &keys, &headers, &id, Some(body.data_url)).await
        }
        .await,
    )
}

pub async fn clear_avatar(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(change_avatar(&ctx, &keys, &headers, &id, None).await)
}

async fn change_avatar(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
    avatar: Option<String>,
) -> Reply {
    let o = caller(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    store_avatar(ctx, &o.tenant_id, id, avatar, &o.actor(), None).await
}

async fn store_avatar(
    ctx: &AuthCtx,
    tenant_id: &str,
    id: &str,
    avatar: Option<String>,
    actor: &str,
    throttle: Option<f64>,
) -> Reply {
    let dir = Directory::load(ctx, tenant_id).await?;
    let agent = dir
        .by_ref(id)
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "agent not found"))?;
    let now = now_secs();
    let not_after = throttle.map_or(f64::MAX, |every| now - every);
    let written = perm(ctx)?
        .set_agent_avatar(
            tenant_id,
            &agent.instance.id,
            avatar.as_deref(),
            now,
            not_after,
        )
        .await
        .map_err(|e| internal("store avatar", e))?;
    if !written {
        return Err(fail(
            StatusCode::TOO_MANY_REQUESTS,
            "the avatar changed a moment ago; try again in a few seconds",
        ));
    }
    record(
        ctx,
        Event::new(tenant_id, "agent", "agent.edited", actor)
            .agent(&agent.instance.did)
            .subject(&agent.instance.did)
            .detail(json!({ "changed": ["avatar"] })),
    )
    .await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Set (`Some`) or clear (`None`) the avatar of the agent `me` names. The
/// caller is the agent itself; no other agent can be reached from here.
pub async fn change_own_avatar(
    ctx: &AuthCtx,
    me: &Principal,
    avatar: Option<String>,
) -> Result<Response, Fail> {
    if me.kind != PrincipalKind::Agent {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "only an agent sets its own avatar; owners use the console",
        ));
    }
    if let Some(url) = &avatar {
        check_avatar(url)?;
    }
    if let Some(console) = ctx.console.as_deref()
        && !matches!(
            crate::console::tenancy::lifecycle_block(console, &me.tenant_id).await,
            Ok(None)
        )
    {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "this Org is not open for changes",
        ));
    }
    store_avatar(
        ctx,
        &me.tenant_id,
        &me.did,
        avatar,
        &me.did,
        Some(OWN_AVATAR_EVERY_SECS),
    )
    .await
}

async fn own_avatar(
    ctx: AuthCtx,
    keys: AdminApiKeys,
    headers: HeaderMap,
    avatar: Option<String>,
) -> Response {
    flatten(
        async {
            let me = caller_principal(&headers, &ctx, &keys)
                .await
                .map_err(|e| match e {
                    CallerError::Unauthenticated(r) => r,
                    CallerError::Forbidden(m) => fail(StatusCode::FORBIDDEN, m),
                    CallerError::Internal(e) => internal("resolve caller", e),
                })?;
            change_own_avatar(&ctx, &me, avatar).await
        }
        .await,
    )
}

pub async fn set_own_avatar(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<AvatarBody>,
) -> Response {
    own_avatar(ctx, keys, headers, Some(body.data_url)).await
}

pub async fn clear_own_avatar(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    own_avatar(ctx, keys, headers, None).await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminBody {
    pub admin: bool,
}

/// Agents can hold the Admin role like any member: it is a membership row
/// keyed by the agent's DID.
pub async fn set_admin(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<AdminBody>,
) -> Response {
    flatten(
        async {
            let o = caller(&headers, &ctx, &keys, Access::Manage(Scope::GrantsWrite)).await?;
            crate::authz::gate::require(&ctx, &o, "roles.elevate").await?;
            let dir = Directory::load(&ctx, &o.tenant_id).await?;
            let agent = dir
                .by_ref(&id)
                .filter(|a| a.active())
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "agent not found"))?;
            let store = console_store(&ctx)?;
            let did = &agent.instance.did;
            let target = if body.admin {
                Role::Admin
            } else {
                Role::Member
            };
            let current = effective_role(store.as_ref(), &o.tenant_id, did)
                .await
                .map_err(|e| internal("role", e))?;
            for r in [Some(target), current].into_iter().flatten() {
                crate::authz::gate::holds_all(&ctx, &o, &role_policy(r), None).await?;
            }
            let row = store
                .get_member(&o.tenant_id, did)
                .await
                .map_err(|e| internal("get member", e))?;
            if row.is_some_and(|m| m.role != ROLE_NONE) {
                keep_an_owner(store.as_ref(), &o.tenant_id, did, Some(target.as_str())).await?;
            } else if current.is_some() {
                return Err(fail(
                    StatusCode::CONFLICT,
                    "this agent's role is granted; change it through /api/authz-grants",
                ));
            } else if body.admin {
                store
                    .put_member(&o.tenant_id, did, target.as_str(), now_secs())
                    .await
                    .map_err(|e| internal("set agent role", e))?;
            }
            record(
                &ctx,
                Event::new(&o.tenant_id, "member", "member.role", &o.actor())
                    .agent(did)
                    .subject(did)
                    .detail(json!({ "role": if body.admin { "admin" } else { "member" } })),
            )
            .await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}
