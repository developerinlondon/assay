//! Effective access: who can reach an object and why, or what a principal
//! can do and why. Paths come from walking the tuples (direct, through a
//! group, through a nested group); Zanzibar's own lookup marks which
//! entries enforcement agrees with, and adds any path the walk missed as
//! `other`.

use std::collections::BTreeMap;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::subjects::{
    ObjectScope, all_tuples, grant_object, object_filter, subject_filter, subject_in_tenant,
};
use super::{Access, Reply, Scope, caller, fail, flatten, internal, zanzibar};
use crate::ctx::AuthCtx;
use crate::principal::messaging::{
    LOCK_INBOUND, LOCK_OUTBOUND, ORG_TYPE, OrgDefault, locked, org_default,
};
use crate::principal::{
    AGENT_TYPE, GROUP_TYPE, MEMBER_RELATION, MESSAGE_SEND, Principal, PrincipalKind, USER_TYPE,
};
use crate::state::AdminApiKeys;
use crate::zanzibar::{MAX_DEPTH, ObjectRef, SubjectRef, ZanzibarStore};

const TENANT_OWNER: &str = "tenant_owner";
const ORG_DEFAULT: &str = "org_default";
const DIRECT: &str = "direct";
const OTHER: &str = "other";

#[derive(Debug, Default, Deserialize)]
pub struct AccessParams {
    pub object: Option<String>,
    pub relation: Option<String>,
    pub subject: Option<String>,
}

type Paths = BTreeMap<String, Vec<Vec<String>>>;

fn add(paths: &mut Paths, key: String, path: Vec<String>) {
    let entry = paths.entry(key).or_default();
    if !entry.contains(&path) {
        entry.push(path);
    }
}

pub async fn view(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(params): Query<AccessParams>,
) -> Response {
    flatten(view_inner(&ctx, &keys, &headers, params).await)
}

async fn view_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    params: AccessParams,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Read(Scope::GrantsRead)).await?;
    match (params.object, params.subject) {
        (Some(object), None) => {
            let relation = params.relation.unwrap_or_else(|| MESSAGE_SEND.to_string());
            who_can_reach(ctx, &owner.tenant_id, &object, &relation).await
        }
        (None, Some(subject)) => what_can_do(ctx, &owner.tenant_id, &subject).await,
        _ => Err(fail(
            StatusCode::BAD_REQUEST,
            "pass object (and relation) or subject",
        )),
    }
}

/// Members of a group, with the group path that brought each one in.
async fn expand_group(
    z: &dyn ZanzibarStore,
    group: &SubjectRef,
    trail: &[String],
    paths: &mut Paths,
) -> Result<(), Box<Response>> {
    let object = ObjectRef::new(GROUP_TYPE, group.subject_id.clone());
    let mut trail = trail.to_vec();
    trail.push(object.render());
    for t in all_tuples(z, object_filter(&object, Some(MEMBER_RELATION))).await? {
        let member = t.subject();
        if member.subject_type == GROUP_TYPE && member.subject_rel == MEMBER_RELATION {
            if trail.len() < 2 {
                Box::pin(expand_group(z, &member, &trail, paths)).await?;
            }
        } else if member.is_direct() {
            add(paths, member.render(), trail.clone());
        }
    }
    Ok(())
}

async fn who_can_reach(ctx: &AuthCtx, tenant: &str, raw: &str, relation: &str) -> Reply {
    let (object, scope) = grant_object(ctx, tenant, raw, relation, false).await?;
    let z = zanzibar(ctx)?;
    let mut paths = Paths::new();
    for t in all_tuples(z.as_ref(), object_filter(&object, Some(relation))).await? {
        let subject = t.subject();
        if subject.is_direct() {
            add(&mut paths, subject.render(), vec![DIRECT.to_string()]);
        } else if subject.subject_type == GROUP_TYPE {
            expand_group(z.as_ref(), &subject, &[], &mut paths).await?;
        }
    }
    let mut enforced: Vec<String> = Vec::new();
    for ty in [AGENT_TYPE, USER_TYPE] {
        let found = z
            .lookup_subjects(ty, &object, relation)
            .await
            .map_err(|e| internal("lookup subjects", e))?;
        enforced.extend(found.iter().map(SubjectRef::render));
    }
    for s in &enforced {
        if !paths.contains_key(s) {
            add(&mut paths, s.clone(), vec![OTHER.to_string()]);
        }
    }
    if relation == MESSAGE_SEND && scope == ObjectScope::Owned {
        add(
            &mut paths,
            format!("{USER_TYPE}:{tenant}"),
            vec![TENANT_OWNER.to_string()],
        );
    }
    let mine_only = scope == ObjectScope::Subscribed;
    let subjects: Vec<Value> = paths
        .into_iter()
        .filter(|(s, _)| {
            !mine_only || SubjectRef::parse(s).is_some_and(|s| subject_in_tenant(&s, tenant))
        })
        .map(|(s, via)| {
            let implicit = via.iter().any(|p| p == &[TENANT_OWNER.to_string()]);
            json!({ "subject": s, "via": via, "enforced": implicit || enforced.contains(&s) })
        })
        .collect();
    let tree = if scope == ObjectScope::Owned {
        z.expand(&object, relation, MAX_DEPTH)
            .await
            .ok()
            .and_then(|t| serde_json::to_value(t).ok())
    } else {
        None
    };
    let messaging = if relation == MESSAGE_SEND && scope == ObjectScope::Owned {
        Some(messaging_overlay(ctx, z.as_ref(), tenant, &object, &subjects).await?)
    } else {
        None
    };
    Ok(Json(json!({
        "object": object.render(),
        "relation": relation,
        "subjects": subjects,
        "expand": tree,
        "messaging": messaging,
    }))
    .into_response())
}

/// What mail adds to the tuples for one of the Org's agents: the Org
/// default for its other agents, whether the recipient is locked inbound,
/// and which listed agent subjects are locked outbound.
async fn messaging_overlay(
    ctx: &AuthCtx,
    z: &dyn ZanzibarStore,
    tenant: &str,
    object: &ObjectRef,
    subjects: &[Value],
) -> Result<Value, Box<Response>> {
    let fault = |e| internal("messaging lock check", e);
    let default = org_default(ctx, tenant).await.map_err(fault)?;
    let as_principal = |did: &str| {
        crate::principal::parse_did(did).map(|(t, _)| Principal {
            did: did.to_string(),
            tenant_id: t.to_string(),
            kind: PrincipalKind::Agent,
            name: String::new(),
        })
    };
    let recipient_locked = match as_principal(&object.object_id) {
        Some(p) => locked(z, &p, LOCK_INBOUND).await.map_err(fault)?,
        None => false,
    };
    let mut outbound = Vec::new();
    for s in subjects.iter().filter_map(|s| s["subject"].as_str()) {
        let Some(did) = s.strip_prefix(&format!("{AGENT_TYPE}:")) else {
            continue;
        };
        if let Some(p) = as_principal(did)
            && locked(z, &p, LOCK_OUTBOUND).await.map_err(fault)?
        {
            outbound.push(s.to_string());
        }
    }
    Ok(json!({
        "agent_messaging_default": default.as_str(),
        "recipient_locked_inbound": recipient_locked,
        "sender_locked_outbound": outbound,
    }))
}

/// Groups that contain `subject`, each with the trail from the subject up.
async fn containing_groups(
    z: &dyn ZanzibarStore,
    subject: &SubjectRef,
) -> Result<Vec<(SubjectRef, Vec<String>)>, Box<Response>> {
    let mut out = Vec::new();
    for t in all_tuples(z, subject_filter(subject, Some(GROUP_TYPE))).await? {
        if t.relation != MEMBER_RELATION || t.subject_rel != subject.subject_rel {
            continue;
        }
        let group = SubjectRef::userset(GROUP_TYPE, t.object_id.clone(), MEMBER_RELATION);
        let first = vec![t.object().render()];
        for p in all_tuples(z, subject_filter(&group, Some(GROUP_TYPE))).await? {
            if p.relation == MEMBER_RELATION && p.subject_rel == MEMBER_RELATION {
                let parent = SubjectRef::userset(GROUP_TYPE, p.object_id.clone(), MEMBER_RELATION);
                out.push((parent, vec![first[0].clone(), p.object().render()]));
            }
        }
        out.push((group, first));
    }
    Ok(out)
}

async fn grants_of(
    z: &dyn ZanzibarStore,
    subject: &SubjectRef,
    trail: Vec<String>,
    paths: &mut Paths,
) -> Result<(), Box<Response>> {
    for t in all_tuples(z, subject_filter(subject, None)).await? {
        if crate::console::vocabulary::is_grant_relation(&t.relation)
            && t.subject_rel == subject.subject_rel
        {
            add(
                paths,
                format!("{}#{}", t.object().render(), t.relation),
                trail.clone(),
            );
        }
    }
    Ok(())
}

async fn what_can_do(ctx: &AuthCtx, tenant: &str, raw: &str) -> Reply {
    let subject = SubjectRef::parse(raw.trim())
        .filter(|s| subject_in_tenant(s, tenant))
        .ok_or_else(|| {
            fail(
                StatusCode::BAD_REQUEST,
                "subject must be one of your principals or groups",
            )
        })?;
    let z = zanzibar(ctx)?;
    let mut paths = Paths::new();
    grants_of(z.as_ref(), &subject, vec![DIRECT.to_string()], &mut paths).await?;
    let groups = containing_groups(z.as_ref(), &subject).await?;
    for (group, trail) in &groups {
        grants_of(z.as_ref(), group, trail.clone(), &mut paths).await?;
    }
    let mut enforced: Vec<String> = Vec::new();
    if subject.is_direct() {
        for kind in crate::console::vocabulary::GRANTS {
            let (ty, rel) = (kind.object_type, kind.relation);
            let found = z
                .lookup_resources(ty, rel, &subject)
                .await
                .map_err(|e| internal("lookup resources", e))?;
            enforced.extend(found.iter().map(|o| format!("{}#{rel}", o.render())));
        }
        for e in &enforced {
            if !paths.contains_key(e) {
                add(&mut paths, e.clone(), vec![OTHER.to_string()]);
            }
        }
    }
    let mut implicit = Vec::new();
    match subject.subject_type.as_str() {
        AGENT_TYPE => {
            implicit.push(json!({
                "object": format!("{USER_TYPE}:{tenant}"), "relation": MESSAGE_SEND, "via": [[TENANT_OWNER]],
            }));
            let default = org_default(ctx, tenant)
                .await
                .map_err(|e| internal("read messaging default", e))?;
            implicit.push(json!({
                "object": format!("{AGENT_TYPE}:*"), "relation": MESSAGE_SEND, "via": [[ORG_DEFAULT]],
                "agent_messaging_default": default.as_str(),
                "allowed": default == OrgDefault::Allow,
                "note": "agents of the Org message each other unless its default is deny or a lock applies",
            }));
        }
        USER_TYPE => implicit.push(json!({
            "object": format!("{AGENT_TYPE}:*"), "relation": MESSAGE_SEND, "via": [[TENANT_OWNER]],
            "note": "the owner may message every agent of the tenant",
        })),
        _ => {}
    }
    let grants: Vec<Value> = paths
        .into_iter()
        .map(|(key, via)| {
            let (object, relation) = key.rsplit_once('#').unwrap_or((key.as_str(), ""));
            json!({
                "object": object,
                "relation": relation,
                "via": via,
                "enforced": !subject.is_direct() || enforced.contains(&key),
            })
        })
        .collect();
    let locks = messaging_locks(z.as_ref(), tenant, &subject, &groups).await?;
    Ok(Json(json!({
        "subject": subject.render(),
        "grants": grants,
        "implicit": implicit,
        "messaging_locks": locks,
    }))
    .into_response())
}

/// The Org's messaging locks that bind `subject`: on it directly, or on a
/// group it is in, with the trail.
async fn messaging_locks(
    z: &dyn ZanzibarStore,
    tenant: &str,
    subject: &SubjectRef,
    groups: &[(SubjectRef, Vec<String>)],
) -> Result<Vec<Value>, Box<Response>> {
    let org = ObjectRef::new(ORG_TYPE, tenant);
    let mut paths = Paths::new();
    for t in all_tuples(z, object_filter(&org, None)).await? {
        let holder = t.subject();
        if holder == *subject {
            add(&mut paths, t.relation.clone(), vec![DIRECT.to_string()]);
        }
        for (group, trail) in groups {
            if holder == *group {
                add(&mut paths, t.relation.clone(), trail.clone());
            }
        }
    }
    Ok(paths
        .into_iter()
        .map(|(relation, via)| json!({ "object": org.render(), "relation": relation, "via": via }))
        .collect())
}
