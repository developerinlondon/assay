//! Staged grant changes: stage, list, review with before and after and
//! impact sentences, then apply all at once with a required audit note.
//! Nothing a staged change describes is live until it is applied.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::grants::{action_key, message_key};
use super::model::{Agent, Directory, Fail, Via, perm};
use crate::console::perm_store::{ActionGrant, StagedChange};
use crate::console::routes::audit::{Event, record};
use crate::console::routes::grants::validated_tuple;
use crate::console::routes::subjects::{grant_object, live_subject};
use crate::console::routes::{
    Access, Caller, Reply, Scope, caller, fail, flatten, internal, new_id, now_secs, zanzibar,
};
use crate::console::services::{MESSAGE_SEND_ACTION, MESSAGING, action_def};
use crate::ctx::AuthCtx;
use crate::principal::{AGENT_TYPE, GROUP_TYPE, MESSAGE_SEND};
use crate::state::AdminApiKeys;
use crate::zanzibar::{SubjectRef, Tuple};

const MAX_STAGE_BATCH: usize = 200;
const MAX_STAGED: usize = 500;
const NOTE_MAX: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum After {
    Allow,
    Remove,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    Message {
        sender: String,
        recipient: String,
        after: After,
    },
    Action {
        subject: String,
        service: String,
        action: String,
        after: After,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        expires_at: Option<f64>,
    },
}

#[derive(Debug, Deserialize)]
pub struct StageBody {
    pub changes: Vec<Change>,
}

fn bad(message: &str) -> Fail {
    fail(StatusCode::BAD_REQUEST, message)
}

fn agent_ref<'a>(dir: &'a Directory, raw: &str, what: &str) -> Result<&'a Agent, Fail> {
    dir.by_ref(raw.trim())
        .ok_or_else(|| bad(&format!("{what} is not an agent of this tenant")))
}

/// Check a change against the tenant and put it in canonical form (DIDs,
/// trimmed scope) with its staging key.
async fn normalize(ctx: &AuthCtx, dir: &Directory, c: Change) -> Result<(String, Change), Fail> {
    match c {
        Change::Message {
            sender,
            recipient,
            after,
        } => {
            let s = agent_ref(dir, &sender, "sender")?;
            let r = agent_ref(dir, &recipient, "recipient")?;
            if s.instance.did == r.instance.did {
                return Err(bad("an agent does not message itself"));
            }
            if after == After::Allow && !(s.active() && r.active()) {
                return Err(bad("both agents must be active to allow messaging"));
            }
            let (sd, rd) = (s.instance.did.clone(), r.instance.did.clone());
            Ok((
                message_key(&sd, &rd),
                Change::Message {
                    sender: sd,
                    recipient: rd,
                    after,
                },
            ))
        }
        Change::Action {
            subject,
            service,
            action,
            after,
            scope,
            expires_at,
        } => {
            let (svc, _) = action_def(&service, &action)
                .ok_or_else(|| bad("unknown service or action (GET /permissions/vocabulary)"))?;
            if svc.status != "live" || svc.slug == MESSAGING {
                return Err(bad("that service does not take action grants yet"));
            }
            let subject = if subject.starts_with(&format!("{GROUP_TYPE}:")) {
                live_subject(ctx, &dir.tenant, &subject).await?.render()
            } else {
                let a = agent_ref(dir, &subject, "subject")?;
                if after == After::Allow && !a.active() {
                    return Err(bad("the agent must be active to receive a grant"));
                }
                a.instance.did.clone()
            };
            let scope = scope
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if scope
                .as_deref()
                .is_some_and(|s| s.chars().count() > 80 || s.chars().any(char::is_control))
            {
                return Err(bad("scope must be at most 80 printable characters"));
            }
            if expires_at.is_some_and(|e| e <= now_secs()) {
                return Err(bad("expires_at must be in the future"));
            }
            let (scope, expires_at) = match after {
                After::Allow => (scope, expires_at),
                After::Remove => (None, None),
            };
            Ok((
                action_key(&subject, &service, &action),
                Change::Action {
                    subject,
                    service,
                    action,
                    after,
                    scope,
                    expires_at,
                },
            ))
        }
    }
}

pub async fn stage(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<StageBody>,
) -> Response {
    flatten(stage_inner(&ctx, &keys, &headers, body).await)
}

async fn stage_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: StageBody,
) -> Reply {
    let o = caller(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    if body.changes.is_empty() || body.changes.len() > MAX_STAGE_BATCH {
        return Err(bad("stage between 1 and 200 changes at a time"));
    }
    let store = perm(ctx)?;
    let existing = store
        .list_staged(&o.tenant_id)
        .await
        .map_err(|e| internal("list staged", e))?;
    let dir = Directory::load(ctx, &o.tenant_id).await?;
    let mut rows = Vec::new();
    for c in body.changes {
        let (key, change) = normalize(ctx, &dir, c).await?;
        rows.push((key, change));
    }
    let fresh = rows
        .iter()
        .filter(|(k, _)| !existing.iter().any(|e| &e.key == k))
        .count();
    if existing.len() + fresh > MAX_STAGED {
        return Err(fail(
            StatusCode::CONFLICT,
            "too many staged changes; apply or discard some",
        ));
    }
    let now = now_secs();
    for (key, change) in rows {
        let row = StagedChange {
            id: new_id("chg"),
            tenant_id: o.tenant_id.clone(),
            key,
            created_by: o.actor(),
            created_at: now,
            change: serde_json::to_value(&change).map_err(|e| internal("encode change", e))?,
        };
        store
            .put_staged(&row)
            .await
            .map_err(|e| internal("stage change", e))?;
    }
    Ok((StatusCode::CREATED, Json(list_json(ctx, &o, false).await?)).into_response())
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let o = caller(&headers, &ctx, &keys, Access::Read(Scope::GrantsRead)).await?;
            Ok(Json(list_json(&ctx, &o, false).await?).into_response())
        }
        .await,
    )
}

pub async fn review(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let o = caller(&headers, &ctx, &keys, Access::Read(Scope::GrantsRead)).await?;
            Ok(Json(list_json(&ctx, &o, true).await?).into_response())
        }
        .await,
    )
}

pub async fn discard(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(
        async {
            let o = caller(&headers, &ctx, &keys, Access::Manage(Scope::GrantsWrite)).await?;
            let gone = perm(&ctx)?
                .delete_staged(&o.tenant_id, &id)
                .await
                .map_err(|e| internal("discard change", e))?;
            if !gone {
                return Err(fail(StatusCode::NOT_FOUND, "staged change not found"));
            }
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

pub async fn discard_all(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let o = caller(&headers, &ctx, &keys, Access::Manage(Scope::GrantsWrite)).await?;
            let n = perm(&ctx)?
                .clear_staged(&o.tenant_id)
                .await
                .map_err(|e| internal("discard changes", e))?;
            Ok(Json(json!({ "discarded": n })).into_response())
        }
        .await,
    )
}

/// How an agent holds an action or a send right now, as shown in review.
struct Held {
    own: bool,
    scope: Option<String>,
    expires_at: Option<f64>,
    label: String,
}

fn team_label(dir: &Directory, did: &str) -> Option<String> {
    dir.team_of(did).map(|t| t.name.clone())
}

fn held_message(dir: &Directory, sender: &str, recipient: &str) -> Held {
    let (own, label) = match dir.edge(sender, recipient) {
        Some(Via::Direct) => (true, "allow".to_string()),
        Some(Via::Team(slug)) => (
            false,
            format!(
                "allow ({})",
                dir.team_by_slug(slug)
                    .map(|t| t.name.as_str())
                    .unwrap_or(slug)
            ),
        ),
        None => (false, "deny (no tuple)".to_string()),
    };
    Held {
        own,
        scope: None,
        expires_at: None,
        label,
    }
}

fn held_action(dir: &Directory, subject: &str, service: &str, action: &str) -> Held {
    let st = dir.action_row(subject, service, action);
    match st.own {
        Some(g) => Held {
            own: true,
            scope: g.scope,
            expires_at: g.expires_at,
            label: "allow".to_string(),
        },
        None => {
            let label = match (team_label(dir, subject), st.effective) {
                (Some(t), Some(_)) => format!("inherit ({t}: allow)"),
                (Some(t), None) => format!("inherit ({t}: deny)"),
                (None, _) => "deny (no entry)".to_string(),
            };
            Held {
                own: false,
                scope: None,
                expires_at: None,
                label,
            }
        }
    }
}

fn after_label(
    dir: &Directory,
    subject: &str,
    held: &Held,
    after: After,
    service: &str,
    action: &str,
) -> String {
    match after {
        After::Allow => "allow".to_string(),
        After::Remove if service == MESSAGING => {
            if held.label.starts_with("allow (") {
                held.label.clone()
            } else {
                "deny (no tuple)".to_string()
            }
        }
        After::Remove => match team_label(dir, subject) {
            Some(t) if dir.team_default(subject, service, action).is_some() => {
                format!("inherit ({t}: allow)")
            }
            Some(t) => format!("inherit ({t}: deny)"),
            None => "deny (no entry)".to_string(),
        },
    }
}

fn first_name(dir: &Directory, did: &str) -> String {
    dir.name_of(did)
}

fn side_name(dir: &Directory, did: &str) -> String {
    team_label(dir, did).unwrap_or_else(|| first_name(dir, did))
}

fn message_impact(
    dir: &Directory,
    sender: &str,
    recipient: &str,
    after: After,
) -> (String, String) {
    let (s, r) = (first_name(dir, sender), first_name(dir, recipient));
    match after {
        After::Allow => {
            let mut parts = Vec::new();
            let (st, rt) = (dir.team_of(sender), dir.team_of(recipient));
            let same_team = matches!((st, rt), (Some(a), Some(b)) if a.slug == b.slug);
            if !same_team {
                let from: Vec<&str> = st
                    .map(|t| t.members.iter().map(String::as_str).collect())
                    .unwrap_or_else(|| vec![sender]);
                let to: Vec<&str> = rt
                    .map(|t| t.members.iter().map(String::as_str).collect())
                    .unwrap_or_else(|| vec![recipient]);
                let existing = dir
                    .edges
                    .keys()
                    .any(|(f, t)| from.contains(&f.as_str()) && to.contains(&t.as_str()));
                if !existing {
                    parts.push(format!(
                        "First {} \u{2192} {} path;",
                        side_name(dir, sender),
                        side_name(dir, recipient)
                    ));
                }
            }
            if dir.edge(recipient, sender).is_none() {
                parts.push(format!("{r}'s replies to {s} stay denied."));
            }
            (format!("{s} will be able to message {r}."), parts.join(" "))
        }
        After::Remove => {
            let rest = match dir.edge(sender, recipient) {
                Some(Via::Team(slug)) => format!(
                    "{s} still reaches {r} through the {} team.",
                    dir.team_by_slug(slug)
                        .map(|t| t.name.as_str())
                        .unwrap_or(slug)
                ),
                _ => String::new(),
            };
            (format!("{s} will lose the ability to message {r}."), rest)
        }
    }
}

fn scope_words(scope: &Option<String>) -> String {
    scope.clone().unwrap_or_else(|| "all projects".to_string())
}

fn action_impact(
    dir: &Directory,
    (subject, service, action): (&str, &str, &str),
    after: After,
    held: &Held,
    (scope, expires_at): (&Option<String>, Option<f64>),
) -> (String, String) {
    let who = first_name(dir, subject);
    let Some((svc, def)) = action_def(service, action) else {
        return (format!("{who} changes {action}."), String::new());
    };
    let noun = svc.scope_noun;
    match after {
        After::Remove => {
            let rest = match &held.scope {
                Some(s) => format!("on {s}."),
                None => format!("on every {} {noun}.", svc.title),
            };
            (format!("{who} will lose {action}"), rest)
        }
        After::Allow if !held.own => {
            let (lead, tail) = def
                .phrase
                .split_once(" on ")
                .map_or((def.phrase.to_string(), String::new()), |(a, b)| {
                    (a.to_string(), format!("on {b} "))
                });
            (
                format!("{who} will be able to {lead}"),
                format!("{tail}in {}.", scope_words(scope)),
            )
        }
        After::Allow if held.scope != *scope => match (&held.scope, scope) {
            (None, Some(s)) => (
                format!("{who} will lose {action}"),
                format!("on every {} {noun} except {s}.", svc.title),
            ),
            (Some(_), None) => (
                format!("{who} will gain {action}"),
                format!("on every {} {noun}.", svc.title),
            ),
            (Some(a), Some(b)) => (
                format!("{who}'s {action} scope changes"),
                format!("from {a} to {b}."),
            ),
            (None, None) => (String::new(), String::new()),
        },
        After::Allow if held.expires_at != expires_at => (
            format!("{who}'s {action} expiry changes"),
            match expires_at {
                Some(_) => "to the date shown.".to_string(),
                None => "to no expiry.".to_string(),
            },
        ),
        After::Allow => (format!("{who} keeps {action}."), String::new()),
    }
}

struct Described {
    row: Value,
    impact: Option<(String, String)>,
}

fn describe(dir: &Directory, c: &StagedChange) -> Option<Described> {
    let change: Change = serde_json::from_value(c.change.clone()).ok()?;
    match change {
        Change::Message {
            sender,
            recipient,
            after,
        } => {
            let held = held_message(dir, &sender, &recipient);
            let unchanged = match after {
                After::Allow => held.own,
                After::Remove => !held.own,
            };
            let after_text =
                after_label(dir, &sender, &held, after, MESSAGING, MESSAGE_SEND_ACTION);
            let impact = (!unchanged).then(|| message_impact(dir, &sender, &recipient, after));
            Some(Described {
                row: json!({
                    "id": c.id,
                    "kind": "message",
                    "agent": agent_json(dir, &sender),
                    "recipient": agent_json(dir, &recipient),
                    "service": MESSAGING,
                    "action": MESSAGE_SEND_ACTION,
                    "before": { "label": held.label },
                    "after": { "label": after_text },
                    "unchanged": unchanged,
                    "op": after,
                    "scope": { "before": null, "after": null, "changed": false },
                    "expires_at": { "before": null, "after": null, "changed": false },
                    "created_by": c.created_by,
                    "created_at": c.created_at,
                }),
                impact,
            })
        }
        Change::Action {
            subject,
            service,
            action,
            after,
            scope,
            expires_at,
        } => {
            let held = held_action(dir, &subject, &service, &action);
            let (new_scope, new_expiry) = match after {
                After::Allow => (scope, expires_at),
                After::Remove => (None, None),
            };
            let unchanged = match after {
                After::Allow => {
                    held.own && held.scope == new_scope && held.expires_at == new_expiry
                }
                After::Remove => !held.own,
            };
            let after_text = after_label(dir, &subject, &held, after, &service, &action);
            let impact = (!unchanged).then(|| {
                action_impact(
                    dir,
                    (&subject, &service, &action),
                    after,
                    &held,
                    (&new_scope, new_expiry),
                )
            });
            Some(Described {
                row: json!({
                    "id": c.id,
                    "kind": "action",
                    "agent": agent_json(dir, &subject),
                    "service": service,
                    "action": action,
                    "before": { "label": held.label },
                    "after": { "label": after_text },
                    "unchanged": unchanged,
                    "op": after,
                    "scope": { "before": held.scope, "after": new_scope, "changed": held.scope != new_scope },
                    "expires_at": { "before": held.expires_at, "after": new_expiry, "changed": held.expires_at != new_expiry },
                    "created_by": c.created_by,
                    "created_at": c.created_at,
                }),
                impact,
            })
        }
    }
}

fn agent_json(dir: &Directory, did: &str) -> Value {
    match dir.by_ref(did) {
        Some(a) => json!({ "id": a.instance.id, "did": a.instance.did, "name": a.name() }),
        None => json!({ "id": null, "did": did, "name": did }),
    }
}

async fn list_json(ctx: &AuthCtx, o: &Caller, with_impact: bool) -> Result<Value, Fail> {
    let staged = perm(ctx)?
        .list_staged(&o.tenant_id)
        .await
        .map_err(|e| internal("list staged", e))?;
    let dir = Directory::load(ctx, &o.tenant_id).await?;
    let described: Vec<Described> = staged.iter().filter_map(|c| describe(&dir, c)).collect();
    let mut agents: Vec<String> = Vec::new();
    let mut services: Vec<&str> = Vec::new();
    let mut by_agent: Vec<(String, String, usize, bool)> = Vec::new();
    for (c, d) in staged.iter().zip(&described) {
        let did = d.row["agent"]["did"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if !agents.contains(&did) {
            agents.push(did.clone());
        }
        if let Some(svc) = d.row["service"]
            .as_str()
            .and_then(crate::console::services::service)
            && !services.contains(&svc.title)
        {
            services.push(svc.title);
        }
        let from_matrix = c.change["kind"] == "message";
        match by_agent.iter_mut().find(|(d2, ..)| *d2 == did) {
            Some(e) => {
                e.2 += 1;
                e.3 |= from_matrix;
            }
            None => by_agent.push((
                did.clone(),
                d.row["agent"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                1,
                from_matrix,
            )),
        }
    }
    let rows: Vec<&Value> = described.iter().map(|d| &d.row).collect();
    let mut out = json!({
        "count": rows.len(),
        "changes": rows,
        "summary": {
            "agents": agents.len(),
            "services": services,
            "by_agent": by_agent.iter().map(|(did, name, n, m)| json!({ "did": did, "name": name, "count": n, "from_matrix": m })).collect::<Vec<_>>(),
        },
    });
    if with_impact {
        out["impact"] = described
            .iter()
            .filter_map(|d| d.impact.as_ref())
            .filter(|(lead, _)| !lead.is_empty())
            .map(|(lead, rest)| json!({ "lead": lead, "text": rest }))
            .collect();
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
pub struct ApplyBody {
    pub note: String,
}

pub async fn apply(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<ApplyBody>,
) -> Response {
    flatten(apply_inner(&ctx, &keys, &headers, body).await)
}

async fn apply_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: ApplyBody,
) -> Reply {
    let o = caller(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    let note = body.note.trim().to_string();
    if note.is_empty() {
        return Err(bad("a note for the audit log is required"));
    }
    if note.chars().count() > NOTE_MAX || note.chars().any(|c| c.is_control() && c != '\n') {
        return Err(bad("the note must be at most 500 printable characters"));
    }
    let store = perm(ctx)?;
    let staged = store
        .list_staged(&o.tenant_id)
        .await
        .map_err(|e| internal("list staged", e))?;
    if staged.is_empty() {
        return Err(fail(StatusCode::CONFLICT, "nothing is staged"));
    }
    let mut applied = 0usize;
    let mut unchanged = 0usize;
    for c in &staged {
        let dir = Directory::load(ctx, &o.tenant_id).await?;
        let Some(d) = describe(&dir, c) else {
            store
                .delete_staged(&o.tenant_id, &c.id)
                .await
                .map_err(|e| internal("drop change", e))?;
            continue;
        };
        if d.row["unchanged"] == true {
            unchanged += 1;
        } else {
            apply_one(ctx, &o, &dir, c, &d.row, &note)
                .await
                .inspect_err(|_| {
                    tracing::error!(applied, "console: staged change failed part way");
                })?;
            applied += 1;
        }
        store
            .delete_staged(&o.tenant_id, &c.id)
            .await
            .map_err(|e| internal("drop applied change", e))?;
    }
    Ok(Json(json!({ "applied": applied, "unchanged": unchanged })).into_response())
}

async fn apply_one(
    ctx: &AuthCtx,
    o: &Caller,
    dir: &Directory,
    c: &StagedChange,
    row: &Value,
    note: &str,
) -> Result<(), Fail> {
    let change: Change =
        serde_json::from_value(c.change.clone()).map_err(|e| internal("decode change", e))?;
    let z = zanzibar(ctx)?;
    let now = now_secs();
    let detail_extra = json!({
        "note": note,
        "via": "console",
        "before": row["before"]["label"],
        "after": row["after"]["label"],
    });
    match change {
        Change::Message {
            sender,
            recipient,
            after,
        } => {
            let object = format!("{AGENT_TYPE}:{recipient}");
            let subject = format!("{AGENT_TYPE}:{sender}");
            let (action, tuple) = match after {
                After::Allow => {
                    let t =
                        validated_tuple(ctx, &o.tenant_id, &object, MESSAGE_SEND, &subject).await?;
                    z.write_tuple(&t)
                        .await
                        .map_err(|e| internal("write grant", e))?;
                    ("authz.grant.add", t)
                }
                After::Remove => {
                    let (obj, _) =
                        grant_object(ctx, &o.tenant_id, &object, MESSAGE_SEND, false).await?;
                    let subj =
                        SubjectRef::parse(&subject).ok_or_else(|| bad("malformed subject"))?;
                    let t = Tuple::direct(obj, MESSAGE_SEND, subj);
                    z.delete_tuple(&t)
                        .await
                        .map_err(|e| internal("delete grant", e))?;
                    ("authz.grant.remove", t)
                }
            };
            let mut detail = json!({
                "object": tuple.object().render(),
                "relation": tuple.relation,
                "service": MESSAGING,
                "action": MESSAGE_SEND_ACTION,
                "recipient": recipient,
            });
            merge(&mut detail, &detail_extra);
            record(
                ctx,
                Event::new(&o.tenant_id, "grant", action, &o.actor())
                    .agent(&sender)
                    .subject(&tuple.subject().render())
                    .detail(detail),
            )
            .await;
        }
        Change::Action {
            subject,
            service,
            action,
            after,
            scope,
            expires_at,
        } => {
            let store = perm(ctx)?;
            let audit_action = match after {
                After::Allow => {
                    store
                        .put_action_grant(&ActionGrant {
                            tenant_id: o.tenant_id.clone(),
                            subject: subject.clone(),
                            service: service.clone(),
                            action: action.clone(),
                            scope: scope.clone(),
                            expires_at,
                            granted_by: o.actor(),
                            granted_at: now,
                        })
                        .await
                        .map_err(|e| internal("write action grant", e))?;
                    "authz.grant.add"
                }
                After::Remove => {
                    store
                        .delete_action_grant(&o.tenant_id, &subject, &service, &action)
                        .await
                        .map_err(|e| internal("delete action grant", e))?;
                    "authz.grant.remove"
                }
            };
            let mut detail = json!({
                "service": service,
                "action": action,
                "scope": scope,
                "expires_at": expires_at,
            });
            merge(&mut detail, &detail_extra);
            let mut event = Event::new(&o.tenant_id, "grant", audit_action, &o.actor())
                .subject(&subject)
                .detail(detail);
            if dir.by_ref(&subject).is_some() {
                event = event.agent(&subject);
            }
            record(ctx, event).await;
        }
    }
    Ok(())
}

fn merge(into: &mut Value, extra: &Value) {
    if let (Some(a), Some(b)) = (into.as_object_mut(), extra.as_object()) {
        a.extend(b.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
}
