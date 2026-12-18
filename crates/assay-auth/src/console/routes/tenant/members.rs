//! Tenant members, roles and invites. Only an accepted invite adds a
//! member; only an owner changes roles; the last owner can be neither
//! demoted nor removed.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::audit::{Event, record};
use super::super::owner::{OwnerVia, account_changed, owner_at_epoch};
use super::super::{
    Access, Owner, Reply, console_store, fail, flatten, internal, new_id, now_secs, owner,
};
use crate::agent_lifecycle::proof::sha256_hex;
use crate::console::store::ConsoleStore;
use crate::console::tenancy::{ROLE_NONE, Role, effective_role, lifecycle_block, may_grant};
use crate::console::tenancy_store::{Invite, Member, RoleChange};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

pub const INVITE_PREFIX: &str = "aid_inv_";
const DEFAULT_INVITE_HOURS: u32 = 72;
const MAX_INVITE_HOURS: u32 = 168;
const MAX_OPEN_INVITES: usize = 50;

async fn member_event(ctx: &AuthCtx, owner: &Owner, action: &str, subject: &str, detail: Value) {
    record(
        ctx,
        Event::new(&owner.tenant_id, "member", action, &owner.actor())
            .subject(subject)
            .detail(detail),
    )
    .await;
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(list_inner(&ctx, &keys, &headers).await)
}

async fn list_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap) -> Reply {
    let owner = owner(headers, ctx, keys, Access::Member).await?;
    let store = console_store(ctx)?;
    let mut rows: Vec<Member> = store
        .list_members(&owner.tenant_id)
        .await
        .map_err(|e| internal("list members", e))?
        .into_iter()
        .filter(|m| m.role != ROLE_NONE)
        .collect();
    let founder_has_row = store
        .get_member(&owner.tenant_id, &owner.tenant_id)
        .await
        .map_err(|e| internal("get founder", e))?
        .is_some();
    if !founder_has_row {
        rows.insert(
            0,
            Member {
                tenant_id: owner.tenant_id.clone(),
                user_id: owner.tenant_id.clone(),
                role: Role::Owner.as_str().to_string(),
                created_at: 0.0,
                updated_at: 0.0,
            },
        );
    }
    let sign_ins = store
        .member_sign_ins(&owner.tenant_id)
        .await
        .map_err(|e| internal("member sign-ins", e))?;
    let sees_activity = owner.role >= Some(Role::Admin);
    let mut out = Vec::with_capacity(rows.len());
    for m in rows {
        let last = sign_ins.iter().find(|s| s.user_id == m.user_id);
        let user = ctx
            .users
            .get_user_by_id(&m.user_id)
            .await
            .map_err(|e| internal("look up member", e))?;
        let mut row = json!({
            "user_id": m.user_id,
            "role": m.role,
            "email": user.as_ref().and_then(|u| u.email.clone()),
            "display_name": user.as_ref().and_then(|u| u.display_name.clone()),
            "founder": m.user_id == owner.tenant_id,
            "since": m.created_at,
            "photo": super::super::profile::photo_url(ctx, &m.user_id).await,
        });
        if sees_activity {
            row["last_active_at"] = json!(last.map(|s| s.created_at));
            row["sign_in_method"] = json!(last.map(|s| s.method.clone()));
        }
        out.push(row);
    }
    Ok(Json(json!({ "tenant_id": owner.tenant_id, "members": out })).into_response())
}

/// Tenants the caller belongs to, its own included.
pub async fn my_tenants(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Account).await?;
            let store = console_store(&ctx)?;
            let mut out: Vec<Value> = Vec::new();
            if let Some(role) = effective_role(store.as_ref(), &owner.user_id, &owner.user_id)
                .await
                .map_err(|e| internal("own role", e))?
            {
                out.push(json!({ "tenant_id": owner.user_id, "role": role.as_str() }));
            }
            for m in store
                .memberships(&owner.user_id)
                .await
                .map_err(|e| internal("memberships", e))?
            {
                if m.tenant_id != owner.user_id && Role::parse(&m.role).is_some() {
                    out.push(json!({ "tenant_id": m.tenant_id, "role": m.role }));
                }
            }
            Ok(Json(json!({ "tenants": out })).into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
pub struct InviteBody {
    pub role: String,
    pub expires_in_hours: Option<u32>,
    /// Bind the invite to one address; only that verified email accepts it.
    pub email: Option<String>,
}

pub async fn create_invite(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<InviteBody>,
) -> Response {
    flatten(create_invite_inner(&ctx, &keys, &headers, body).await)
}

/// Admins invite members; only an owner invites an admin or an owner.
async fn create_invite_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: InviteBody,
) -> Reply {
    let first = owner(headers, ctx, keys, Access::Admin).await?;
    if matches!(first.via, OwnerVia::Agent { .. }) {
        return create_invite_as(ctx, &first, None, body).await;
    }
    let (owner, epoch) = owner_at_epoch(headers, ctx, keys, Access::Admin).await?;
    create_invite_as(ctx, &owner, Some(epoch), body).await
}

/// Create an invite as `owner`. A user's write is guarded by `epoch`; an
/// agent's has none, and its invite only redeems while the agent is live.
pub async fn create_invite_as(
    ctx: &AuthCtx,
    owner: &Owner,
    epoch: Option<i64>,
    body: InviteBody,
) -> Reply {
    let role = Role::parse(&body.role).ok_or_else(|| {
        fail(
            StatusCode::BAD_REQUEST,
            "role must be member, admin or owner",
        )
    })?;
    if !may_grant(owner.role, role) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "only an owner can invite an admin or owner",
        ));
    }
    let hours = body.expires_in_hours.unwrap_or(DEFAULT_INVITE_HOURS);
    let email = body
        .email
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty());
    if email
        .as_ref()
        .is_some_and(|e| e.len() > 254 || e.matches('@').count() != 1)
    {
        return Err(fail(StatusCode::BAD_REQUEST, "email is not an address"));
    }
    if !(1..=MAX_INVITE_HOURS).contains(&hours) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "expires_in_hours must be 1 to 168",
        ));
    }
    let store = console_store(ctx)?;
    let now = now_secs();
    let open = store
        .list_invites(&owner.tenant_id)
        .await
        .map_err(|e| internal("list invites", e))?
        .iter()
        .filter(|i| i.used_at.is_none() && i.revoked_at.is_none() && i.expires_at > now)
        .count();
    if open >= MAX_OPEN_INVITES {
        return Err(fail(
            StatusCode::CONFLICT,
            "too many open invites; revoke one first",
        ));
    }
    let code = format!(
        "{INVITE_PREFIX}{}",
        data_encoding::BASE64URL_NOPAD.encode(&crate::agent_identity::random_bytes::<24>())
    );
    let invite = Invite {
        id: new_id("inv"),
        tenant_id: owner.tenant_id.clone(),
        code_hash: sha256_hex(&code),
        role: role.as_str().to_string(),
        created_by: owner.user_id.clone(),
        created_at: now,
        expires_at: now + f64::from(hours) * 3600.0,
        used_by: None,
        used_at: None,
        revoked_at: None,
        email,
    };
    let created = match epoch {
        Some(epoch) => store.create_invite_at_epoch(&invite, epoch).await,
        None => store.create_invite(&invite).await.map(|()| true),
    };
    if !created.map_err(|e| internal("create invite", e))? {
        return Err(account_changed());
    }
    member_event(
        ctx,
        owner,
        "member.invite",
        &invite.id,
        json!({ "role": invite.role }),
    )
    .await;
    let mut out = serde_json::to_value(&invite).map_err(|e| internal("encode invite", e))?;
    out["code"] = json!(code);
    let mut r = (StatusCode::CREATED, Json(out)).into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(r)
}

/// An invite an agent created dies with the agent's revocation.
async fn creator_live(ctx: &AuthCtx, created_by: &str) -> Result<bool, Box<Response>> {
    if !crate::agent_lifecycle::proof::is_agent_did(created_by) {
        return Ok(true);
    }
    Ok(crate::agent_identity::identity_store(ctx)?
        .get_instance_by_did(created_by)
        .await
        .map_err(|e| internal("look up invite creator", e))?
        .is_some_and(|i| i.status == "active"))
}

pub async fn list_invites(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Admin).await?;
            let rows = console_store(&ctx)?
                .list_invites(&owner.tenant_id)
                .await
                .map_err(|e| internal("list invites", e))?;
            Ok(Json(json!({ "invites": rows })).into_response())
        }
        .await,
    )
}

pub async fn revoke_invite(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Admin).await?;
            let revoked = console_store(&ctx)?
                .revoke_invite(&owner.tenant_id, &id, now_secs())
                .await
                .map_err(|e| internal("revoke invite", e))?;
            if !revoked {
                return Err(fail(StatusCode::NOT_FOUND, "open invite not found"));
            }
            member_event(&ctx, &owner, "member.invite_revoke", &id, json!({})).await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
pub struct AcceptBody {
    pub code: String,
}

pub async fn accept(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<AcceptBody>,
) -> Response {
    flatten(accept_inner(&ctx, &keys, &headers, body).await)
}

async fn accept_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: AcceptBody,
) -> Reply {
    let caller = owner(headers, ctx, keys, Access::Account).await?;
    let store = console_store(ctx)?;
    let now = now_secs();
    let invalid = || {
        fail(
            StatusCode::NOT_FOUND,
            "invite invalid, used, revoked or expired",
        )
    };
    if !body.code.starts_with(INVITE_PREFIX) {
        return Err(invalid());
    }
    let verified_email = ctx
        .users
        .get_user_by_id(&caller.user_id)
        .await
        .map_err(|e| internal("load user", e))?
        .filter(|u| u.email_verified)
        .and_then(|u| u.email);
    let invite = store
        .redeem_invite(
            &sha256_hex(body.code.trim()),
            &caller.user_id,
            verified_email.as_deref(),
            now,
        )
        .await
        .map_err(|e| internal("redeem invite", e))?
        .ok_or_else(invalid)?;
    let tenant = invite.tenant_id.clone();
    let granted = Role::parse(&invite.role).ok_or_else(invalid)?;
    let creator = effective_role(store.as_ref(), &tenant, &invite.created_by)
        .await
        .map_err(|e| internal("creator role", e))?;
    if !may_grant(creator, granted) || !creator_live(ctx, &invite.created_by).await? {
        return Err(invalid());
    }
    if lifecycle_block(store.as_ref(), &tenant)
        .await
        .map_err(|e| internal("tenant state", e))?
        .is_some()
    {
        return Err(fail(
            StatusCode::CONFLICT,
            "that tenant is scheduled for deletion",
        ));
    }
    if effective_role(store.as_ref(), &tenant, &caller.user_id)
        .await
        .map_err(|e| internal("role", e))?
        .is_some()
    {
        return Err(fail(
            StatusCode::CONFLICT,
            "already a member of that tenant",
        ));
    }
    let joined = store
        .join_member(&tenant, &caller.user_id, &invite.role, now)
        .await
        .map_err(|e| internal("add member", e))?;
    if !joined {
        return Err(fail(
            StatusCode::CONFLICT,
            "already a member of that tenant",
        ));
    }
    record(
        ctx,
        Event::new(
            &tenant,
            "member",
            "member.join",
            &format!("user:{}", caller.user_id),
        )
        .subject(&caller.user_id)
        .detail(json!({ "role": invite.role, "invite_id": invite.id })),
    )
    .await;
    Ok(Json(json!({ "tenant_id": tenant, "role": invite.role })).into_response())
}

/// Change one member's role (`None` removes them) unless that would leave
/// the tenant without an owner, then revoke the open invites they can no
/// longer hand out.
async fn keep_an_owner(
    store: &dyn ConsoleStore,
    tenant: &str,
    user: &str,
    change: Option<&str>,
) -> Result<(), Box<Response>> {
    let changes = [RoleChange {
        user_id: user.to_string(),
        role: change.map(str::to_string),
    }];
    let applied = store
        .change_roles(tenant, &changes, now_secs())
        .await
        .map_err(|e| internal("change member", e))?;
    if !applied {
        return Err(fail(
            StatusCode::CONFLICT,
            "the tenant must keep an owner, and only members change role",
        ));
    }
    revoke_overreaching_invites(store, tenant, user, change.and_then(Role::parse)).await
}

/// Open invites `user` created that its new role no longer allows.
pub(crate) async fn revoke_overreaching_invites(
    store: &dyn ConsoleStore,
    tenant: &str,
    user: &str,
    role: Option<Role>,
) -> Result<(), Box<Response>> {
    let now = now_secs();
    for i in store
        .list_invites(tenant)
        .await
        .map_err(|e| internal("list invites", e))?
    {
        let open = i.used_at.is_none() && i.revoked_at.is_none() && i.expires_at > now;
        let allowed = Role::parse(&i.role).is_some_and(|granted| may_grant(role, granted));
        if open && i.created_by == user && !allowed {
            store
                .revoke_invite(tenant, &i.id, now)
                .await
                .map_err(|e| internal("revoke invite", e))?;
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct RoleBody {
    pub role: String,
}

pub async fn change_role(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Json(body): Json<RoleBody>,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Owner).await?;
            let role = Role::parse(&body.role).ok_or_else(|| {
                fail(
                    StatusCode::BAD_REQUEST,
                    "role must be member, admin or owner",
                )
            })?;
            let store = console_store(&ctx)?;
            let current = effective_role(store.as_ref(), &owner.tenant_id, &user_id)
                .await
                .map_err(|e| internal("role", e))?;
            if current.is_none() {
                return Err(fail(StatusCode::NOT_FOUND, "not a member"));
            }
            keep_an_owner(
                store.as_ref(),
                &owner.tenant_id,
                &user_id,
                Some(role.as_str()),
            )
            .await?;
            member_event(
                &ctx,
                &owner,
                "member.role",
                &user_id,
                json!({ "role": role.as_str() }),
            )
            .await;
            Ok(Json(json!({ "user_id": user_id, "role": role.as_str() })).into_response())
        }
        .await,
    )
}

/// Owners remove anyone, admins remove members, and anyone may leave.
pub async fn remove(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(user_id): Path<String>,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Member).await?;
            let store = console_store(&ctx)?;
            let target = effective_role(store.as_ref(), &owner.tenant_id, &user_id)
                .await
                .map_err(|e| internal("role", e))?
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "not a member"))?;
            let me = owner.role.unwrap_or(Role::Member);
            let allowed = user_id == owner.user_id
                || me == Role::Owner
                || (me == Role::Admin && target <= Role::Member);
            if !allowed {
                return Err(fail(
                    StatusCode::FORBIDDEN,
                    "your role cannot remove that member",
                ));
            }
            keep_an_owner(store.as_ref(), &owner.tenant_id, &user_id, None).await?;
            crate::console::routes::perm::reports::reparent_on_removal(
                &ctx,
                &owner.tenant_id,
                &user_id,
            )
            .await?;
            member_event(
                &ctx,
                &owner,
                "member.remove",
                &user_id,
                json!({ "role": target.as_str() }),
            )
            .await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}
