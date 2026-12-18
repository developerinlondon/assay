//! Tenant groups. A group is `agentid_group:<tenant>/<slug>`; its members are
//! `member` tuples. Members are agents and the owner of the same tenant, or
//! another group of the tenant, nested at most one level.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::audit::{Event, record};
use super::subjects::{
    all_tuples, group_object, group_userset, live_subject, object_filter, subject_filter,
    subject_in_tenant, valid_slug,
};
use super::{
    Access, Reply, Scope, caller, console_store, fail, flatten, internal, new_id, now_secs,
    zanzibar,
};
use crate::console::store::Group;
use crate::ctx::AuthCtx;
use crate::principal::{GROUP_TYPE, MEMBER_RELATION};
use crate::state::AdminApiKeys;
use crate::zanzibar::{ObjectRef, SubjectRef, Tuple, ZanzibarStore};

const MAX_NAME_CHARS: usize = 80;
const MAX_GROUPS: usize = 200;

fn valid_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && n.chars().count() <= MAX_NAME_CHARS && !n.chars().any(char::is_control)
}

async fn members(z: &dyn ZanzibarStore, g: &Group) -> Result<Vec<String>, Box<Response>> {
    let object = group_object(&g.tenant_id, &g.slug);
    Ok(all_tuples(z, object_filter(&object, Some(MEMBER_RELATION)))
        .await?
        .iter()
        .map(|t| t.subject().render())
        .collect())
}

async fn render(z: &dyn ZanzibarStore, g: &Group) -> Result<Value, Box<Response>> {
    Ok(json!({
        "slug": g.slug,
        "name": g.name,
        "object": group_object(&g.tenant_id, &g.slug).render(),
        "subject": group_userset(&g.tenant_id, &g.slug).render(),
        "members": members(z, g).await?,
        "created_at": g.created_at,
        "updated_at": g.updated_at,
    }))
}

async fn find(ctx: &AuthCtx, tenant: &str, slug: &str) -> Result<Group, Box<Response>> {
    console_store(ctx)?
        .get_group(tenant, slug)
        .await
        .map_err(|e| internal("get group", e))?
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "group not found"))
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Read(Scope::GrantsRead)).await?;
            let z = zanzibar(&ctx)?;
            let groups = console_store(&ctx)?
                .list_groups(&owner.tenant_id)
                .await
                .map_err(|e| internal("list groups", e))?;
            let mut out = Vec::with_capacity(groups.len());
            for g in &groups {
                out.push(render(z.as_ref(), g).await?);
            }
            Ok(Json(json!({ "groups": out })).into_response())
        }
        .await,
    )
}

pub async fn get_one(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Read(Scope::GrantsRead)).await?;
            let g = find(&ctx, &owner.tenant_id, &slug).await?;
            Ok(Json(render(zanzibar(&ctx)?.as_ref(), &g).await?).into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub slug: String,
    pub name: Option<String>,
}

pub async fn create(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<CreateBody>,
) -> Response {
    flatten(create_inner(&ctx, &keys, &headers, body).await)
}

async fn create_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: CreateBody,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    let slug = body.slug.trim().to_string();
    if !valid_slug(&slug) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "slug must be 1 to 64 characters of a-z, 0-9 and -",
        ));
    }
    let name = body.name.unwrap_or_else(|| slug.clone());
    if !valid_name(&name) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "name must be 1 to 80 printable characters",
        ));
    }
    let store = console_store(ctx)?;
    let existing = store
        .list_groups(&owner.tenant_id)
        .await
        .map_err(|e| internal("count groups", e))?;
    if existing.len() >= MAX_GROUPS {
        return Err(fail(StatusCode::CONFLICT, "group limit reached"));
    }
    let now = now_secs();
    let group = Group {
        id: new_id("grp"),
        tenant_id: owner.tenant_id.clone(),
        slug,
        name: name.trim().to_string(),
        created_at: now,
        updated_at: now,
    };
    let created = store
        .create_group(&group)
        .await
        .map_err(|e| internal("create group", e))?;
    if !created {
        return Err(fail(StatusCode::CONFLICT, "a group with that slug exists"));
    }
    let object = group_object(&group.tenant_id, &group.slug).render();
    record(
        ctx,
        Event::new(
            &owner.tenant_id,
            "group",
            "authz.group.create",
            &owner.actor(),
        )
        .subject(&object),
    )
    .await;
    let rendered = render(zanzibar(ctx)?.as_ref(), &group).await?;
    Ok((StatusCode::CREATED, Json(rendered)).into_response())
}

#[derive(Debug, Deserialize)]
pub struct RenameBody {
    pub name: String,
}

pub async fn rename(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Json(body): Json<RenameBody>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Manage(Scope::GrantsWrite)).await?;
            if !valid_name(&body.name) {
                return Err(fail(
                    StatusCode::BAD_REQUEST,
                    "name must be 1 to 80 printable characters",
                ));
            }
            let renamed = console_store(&ctx)?
                .rename_group(&owner.tenant_id, &slug, body.name.trim(), now_secs())
                .await
                .map_err(|e| internal("rename group", e))?;
            if !renamed {
                return Err(fail(StatusCode::NOT_FOUND, "group not found"));
            }
            let object = group_object(&owner.tenant_id, &slug).render();
            record(
                &ctx,
                Event::new(
                    &owner.tenant_id,
                    "group",
                    "authz.group.rename",
                    &owner.actor(),
                )
                .subject(&object),
            )
            .await;
            let g = find(&ctx, &owner.tenant_id, &slug).await?;
            Ok(Json(render(zanzibar(&ctx)?.as_ref(), &g).await?).into_response())
        }
        .await,
    )
}

/// Tuples go first: a group row without tuples is inert, but tuples
/// naming a deleted group would keep granting its members.
pub(crate) async fn purge_group(ctx: &AuthCtx, g: &Group) -> Result<usize, Box<Response>> {
    let z = zanzibar(ctx)?;
    let object = group_object(&g.tenant_id, &g.slug);
    let userset = group_userset(&g.tenant_id, &g.slug);
    let mut doomed = all_tuples(z.as_ref(), object_filter(&object, None)).await?;
    doomed.extend(
        all_tuples(z.as_ref(), subject_filter(&userset, None))
            .await?
            .into_iter()
            .filter(|t| t.subject_rel == MEMBER_RELATION),
    );
    for t in &doomed {
        z.delete_tuple(t)
            .await
            .map_err(|e| internal("delete group tuple", e))?;
    }
    console_store(ctx)?
        .delete_group(&g.tenant_id, &g.slug)
        .await
        .map_err(|e| internal("delete group", e))?;
    Ok(doomed.len())
}

pub async fn remove(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Manage(Scope::GrantsWrite)).await?;
            let g = find(&ctx, &owner.tenant_id, &slug).await?;
            let removed = purge_group(&ctx, &g).await?;
            let object = group_object(&g.tenant_id, &g.slug);
            record(
                &ctx,
                Event::new(
                    &owner.tenant_id,
                    "group",
                    "authz.group.delete",
                    &owner.actor(),
                )
                .subject(&object.render())
                .detail(json!({ "tuples_removed": removed })),
            )
            .await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
pub struct MemberBody {
    pub subject: String,
}

/// One level of nesting: group `child` may join `parent` only if `child`
/// has no group members and `parent` is not itself inside a group. This
/// also rules out cycles.
async fn check_nesting(
    z: &dyn ZanzibarStore,
    tenant: &str,
    parent: &str,
    child: &SubjectRef,
) -> Result<(), Box<Response>> {
    let refuse = |msg: &str| Err(fail(StatusCode::CONFLICT, msg));
    let (_, child_slug) = child.subject_id.split_once('/').unwrap_or_default();
    if child_slug == parent {
        return refuse("a group cannot contain itself");
    }
    let child_object = group_object(tenant, child_slug);
    let child_has_groups = all_tuples(z, object_filter(&child_object, Some(MEMBER_RELATION)))
        .await?
        .iter()
        .any(|t| t.subject_type == GROUP_TYPE);
    if child_has_groups {
        return refuse("groups nest one level: that group already contains groups");
    }
    let parent_inside = all_tuples(
        z,
        subject_filter(&group_userset(tenant, parent), Some(GROUP_TYPE)),
    )
    .await?
    .iter()
    .any(|t| t.relation == MEMBER_RELATION && t.subject_rel == MEMBER_RELATION);
    if parent_inside {
        return refuse("groups nest one level: this group is already inside another group");
    }
    Ok(())
}

async fn member_event(
    ctx: &AuthCtx,
    owner: &super::Caller,
    action: &str,
    object: &ObjectRef,
    subject: &SubjectRef,
) {
    record(
        ctx,
        Event::new(&owner.tenant_id, "group", action, &owner.actor())
            .subject(&subject.render())
            .detail(json!({ "object": object.render(), "relation": MEMBER_RELATION })),
    )
    .await;
}

/// The nesting rule again once the tuple is written, so two concurrent
/// adds that each passed the first check cannot build two levels between
/// them. The new tuple itself is the one allowed group link of the pair.
async fn check_nesting_after(
    z: &dyn ZanzibarStore,
    tenant: &str,
    parent: &str,
    child: &SubjectRef,
) -> Result<(), Box<Response>> {
    let refuse = || Err(fail(StatusCode::CONFLICT, "groups nest one level"));
    let (_, child_slug) = child.subject_id.split_once('/').unwrap_or_default();
    let child_object = group_object(tenant, child_slug);
    let child_has_groups = all_tuples(z, object_filter(&child_object, Some(MEMBER_RELATION)))
        .await?
        .iter()
        .any(|t| t.subject_type == GROUP_TYPE);
    let parent_inside = all_tuples(
        z,
        subject_filter(&group_userset(tenant, parent), Some(GROUP_TYPE)),
    )
    .await?
    .iter()
    .any(|t| t.relation == MEMBER_RELATION && t.subject_rel == MEMBER_RELATION);
    if child_has_groups || parent_inside {
        return refuse();
    }
    Ok(())
}

pub async fn add_member(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Json(body): Json<MemberBody>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Manage(Scope::GrantsWrite)).await?;
            let g = find(&ctx, &owner.tenant_id, &slug).await?;
            let subject = live_subject(&ctx, &owner.tenant_id, &body.subject).await?;
            let z = zanzibar(&ctx)?;
            if subject.subject_type == GROUP_TYPE {
                check_nesting(z.as_ref(), &owner.tenant_id, &g.slug, &subject).await?;
            }
            let object = group_object(&g.tenant_id, &g.slug);
            let tuple = Tuple::direct(object.clone(), MEMBER_RELATION, subject.clone());
            z.write_tuple(&tuple)
                .await
                .map_err(|e| internal("add member", e))?;
            if subject.subject_type == GROUP_TYPE
                && let Err(refused) =
                    check_nesting_after(z.as_ref(), &owner.tenant_id, &g.slug, &subject).await
            {
                z.delete_tuple(&tuple)
                    .await
                    .map_err(|e| internal("undo member", e))?;
                return Err(refused);
            }
            member_event(&ctx, &owner, "authz.group.member_add", &object, &subject).await;
            Ok((StatusCode::CREATED, Json(render(z.as_ref(), &g).await?)).into_response())
        }
        .await,
    )
}

pub async fn remove_member(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Json(body): Json<MemberBody>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Manage(Scope::GrantsWrite)).await?;
            let g = find(&ctx, &owner.tenant_id, &slug).await?;
            let subject = SubjectRef::parse(body.subject.trim())
                .filter(|s| subject_in_tenant(s, &owner.tenant_id))
                .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "subject is not in your tenant"))?;
            let object = group_object(&g.tenant_id, &g.slug);
            let removed = zanzibar(&ctx)?
                .delete_tuple(&Tuple::direct(
                    object.clone(),
                    MEMBER_RELATION,
                    subject.clone(),
                ))
                .await
                .map_err(|e| internal("remove member", e))?;
            if !removed {
                return Err(fail(StatusCode::NOT_FOUND, "not a member"));
            }
            member_event(&ctx, &owner, "authz.group.member_remove", &object, &subject).await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}
