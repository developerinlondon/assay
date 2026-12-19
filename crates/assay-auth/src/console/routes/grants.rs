//! Tenant grants: `message_send` on an agent and `consumer` on a service,
//! to an agent, the owner, or a group userset. Active grants are the
//! Zanzibar tuples themselves; pending ones live in `requests`.

use std::collections::HashSet;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use super::audit::{Event, record};
use super::subjects::{
    ObjectScope, all_tuples, grant_object, group_userset, live_subject, object_filter,
    subject_filter, subject_in_tenant,
};
use super::{
    Access, Caller, Owner, Reply, Scope, caller, console_store, fail, flatten, internal, zanzibar,
};
use crate::console::store::REQUEST_PENDING;
use crate::ctx::AuthCtx;
use crate::principal::{AGENT_TYPE, SERVICE_TYPE, USER_TYPE};
use crate::state::AdminApiKeys;
use crate::zanzibar::{ObjectRef, SubjectRef, Tuple, ZanzibarStore};

#[derive(Debug, Deserialize)]
pub struct GrantBody {
    pub object: String,
    pub relation: String,
    pub subject: String,
    /// 1 to 365; omitted is permanent.
    #[serde(default)]
    pub expires_in_days: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListParams {
    /// Agent DID: only grants where it is the object or the subject.
    pub agent: Option<String>,
    pub relation: Option<String>,
}

pub(crate) fn tuple_json(t: &Tuple, direction: &str) -> serde_json::Value {
    json!({
        "object": t.object().render(),
        "relation": t.relation,
        "subject": t.subject().render(),
        "direction": direction,
    })
}

/// The tenant's own grantable objects: every agent DID (any status, so
/// stale tuples stay visible and removable) and every subscribed service.
async fn tenant_objects(ctx: &AuthCtx, tenant: &str) -> Result<Vec<ObjectRef>, Box<Response>> {
    let store = crate::agent_identity::identity_store(ctx)?;
    let mut objects: Vec<ObjectRef> = store
        .list_instances(tenant, None)
        .await
        .map_err(|e| internal("list agents", e))?
        .into_iter()
        .flat_map(|i| {
            [
                ObjectRef::new(AGENT_TYPE, i.did.clone()),
                ObjectRef::new(SERVICE_TYPE, i.did),
            ]
        })
        .collect();
    for s in store
        .list_subscriptions(tenant)
        .await
        .map_err(|e| internal("list subscriptions", e))?
    {
        objects.push(ObjectRef::new(SERVICE_TYPE, s.service_did));
    }
    Ok(objects)
}

/// The tenant's own subjects: agents, the owner, and its groups.
async fn tenant_subjects(ctx: &AuthCtx, tenant: &str) -> Result<Vec<SubjectRef>, Box<Response>> {
    let store = crate::agent_identity::identity_store(ctx)?;
    let mut subjects: Vec<SubjectRef> = store
        .list_instances(tenant, None)
        .await
        .map_err(|e| internal("list agents", e))?
        .into_iter()
        .map(|i| SubjectRef::direct(AGENT_TYPE, i.did))
        .collect();
    subjects.push(SubjectRef::direct(USER_TYPE, tenant));
    for g in console_store(ctx)?
        .list_groups(tenant)
        .await
        .map_err(|e| internal("list groups", e))?
    {
        subjects.push(group_userset(tenant, &g.slug));
    }
    Ok(subjects)
}

/// Grants into the tenant's objects (`in`) and grants held by its
/// principals on anything (`out`). On a subscribed service only the
/// tenant's own subjects are listed: other subscribers are not ours to see.
async fn collect(
    ctx: &AuthCtx,
    z: &dyn ZanzibarStore,
    tenant: &str,
) -> Result<Vec<serde_json::Value>, Box<Response>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for object in tenant_objects(ctx, tenant).await? {
        let owned =
            crate::principal::parse_did(&object.object_id).is_some_and(|(t, _)| t == tenant);
        for t in all_tuples(z, object_filter(&object, None)).await? {
            let mine = owned || subject_in_tenant(&t.subject(), tenant);
            if crate::console::vocabulary::is_grant_relation(&t.relation)
                && mine
                && seen.insert(t.clone())
            {
                out.push(tuple_json(&t, "in"));
            }
        }
    }
    for subject in tenant_subjects(ctx, tenant).await? {
        for t in all_tuples(z, subject_filter(&subject, None)).await? {
            let same_rel = t.subject_rel == subject.subject_rel;
            if crate::console::vocabulary::is_grant_relation(&t.relation)
                && same_rel
                && seen.insert(t.clone())
            {
                out.push(tuple_json(&t, "out"));
            }
        }
    }
    Ok(out)
}

/// The grant vocabulary, roles and token scopes, as the write validation
/// uses them.
pub async fn vocabulary(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    use crate::console::vocabulary::{GRANTS, ROLES, SCOPES};
    flatten(
        async {
            caller(&headers, &ctx, &keys, Access::Read(Scope::GrantsRead)).await?;
            Ok(Json(json!({ "grants": GRANTS, "roles": ROLES, "scopes": SCOPES })).into_response())
        }
        .await,
    )
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(params): Query<ListParams>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Read(Scope::GrantsRead)).await?;
            let z = zanzibar(&ctx)?;
            let mut grants = collect(&ctx, z.as_ref(), &owner.tenant_id).await?;
            if let Some(agent) = params.agent.as_deref().filter(|a| !a.is_empty()) {
                let as_object = format!("{AGENT_TYPE}:{agent}");
                let as_service = format!("{SERVICE_TYPE}:{agent}");
                grants.retain(|g| {
                    g["object"] == as_object.as_str()
                        || g["object"] == as_service.as_str()
                        || g["subject"] == as_object.as_str()
                });
            }
            if let Some(rel) = params.relation.as_deref().filter(|r| !r.is_empty()) {
                grants.retain(|g| g["relation"] == rel);
            }
            let pending = console_store(&ctx)?
                .list_grant_requests(&owner.tenant_id, Some(REQUEST_PENDING))
                .await
                .map_err(|e| internal("count requests", e))?
                .len();
            Ok(Json(json!({ "grants": grants, "pending_requests": pending })).into_response())
        }
        .await,
    )
}

/// Validate a grant for writing and return its tuple.
pub async fn validated_tuple(
    ctx: &AuthCtx,
    tenant: &str,
    object: &str,
    relation: &str,
    subject: &str,
) -> Result<Tuple, Box<Response>> {
    let (object, _) = grant_object(ctx, tenant, object, relation, true).await?;
    let subject = match super::grant_flows::foreign_agent(ctx, tenant, relation, subject).await? {
        Some(foreign) => foreign,
        None => live_subject(ctx, tenant, subject).await?,
    };
    let kind = crate::console::vocabulary::grant_kind(relation)
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "relation is not grantable"))?;
    if !kind.accepts(&subject.subject_type, &subject.subject_rel) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "that subject type cannot hold this relation",
        ));
    }
    Ok(Tuple::direct(object, relation, subject))
}

pub async fn grant_event(ctx: &AuthCtx, owner: &Owner, action: &str, t: &Tuple) {
    grant_record(ctx, &owner.tenant_id, &owner.actor(), action, t).await;
}

pub(crate) async fn grant_event_by(ctx: &AuthCtx, c: &Caller, action: &str, t: &Tuple) {
    grant_record(ctx, &c.tenant_id, &c.actor(), action, t).await;
}

async fn grant_record(ctx: &AuthCtx, tenant_id: &str, actor: &str, action: &str, t: &Tuple) {
    record(
        ctx,
        Event::new(tenant_id, "grant", action, actor)
            .subject(&t.subject().render())
            .detail(json!({ "object": t.object().render(), "relation": t.relation })),
    )
    .await;
}

pub async fn create(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<GrantBody>,
) -> Response {
    flatten(create_inner(&ctx, &keys, &headers, body).await)
}

async fn create_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: GrantBody,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    let tuple = validated_tuple(
        ctx,
        &owner.tenant_id,
        &body.object,
        &body.relation,
        &body.subject,
    )
    .await?;
    let expires_at = super::grant_flows::expiry(body.expires_in_days, None, false)?;
    super::grant_flows::write_grant(ctx, &owner, "authz.grant.add", &tuple, expires_at, None)
        .await?;
    let mut out = tuple_json(&tuple, "in");
    out["expires_at"] = json!(expires_at);
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

pub async fn remove(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<GrantBody>,
) -> Response {
    flatten(remove_inner(&ctx, &keys, &headers, body).await)
}

async fn remove_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: GrantBody,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    let (object, scope) =
        grant_object(ctx, &owner.tenant_id, &body.object, &body.relation, false).await?;
    let subject = SubjectRef::parse(body.subject.trim())
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "malformed subject"))?;
    if scope == ObjectScope::Subscribed && !subject_in_tenant(&subject, &owner.tenant_id) {
        return Err(fail(StatusCode::NOT_FOUND, "grant not found"));
    }
    let tuple = Tuple::direct(object, body.relation.as_str(), subject);
    let removed = zanzibar(ctx)?
        .delete_tuple(&tuple)
        .await
        .map_err(|e| internal("delete grant", e))?;
    if !removed {
        return Err(fail(StatusCode::NOT_FOUND, "grant not found"));
    }
    grant_event_by(ctx, &owner, "authz.grant.remove", &tuple).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}
