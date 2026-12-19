//! Who belongs to a tenant and with what role. A tenant is named by its
//! founding user's id; the founder is its owner unless a membership row says
//! otherwise (after a transfer, or `none` once removed). Everyone else holds
//! a role only through a row, which only an accepted invite creates.

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde_json::json;

use super::store::ConsoleStore;
use super::tenancy_store::{TENANT_DELETED, TENANT_PENDING_DELETION, TENANT_PURGING};
use crate::authz::catalogue::role_policy;

/// Request header that picks which tenant a member acts in. Absent, the
/// caller acts in the tenant named by its own user id.
pub const TENANT_HEADER: &str = "x-agentid-tenant";
pub const ROLE_NONE: &str = "none";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// Reads the console; changes nothing.
    Viewer,
    Member,
    Admin,
    Owner,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Member => "member",
            Role::Admin => "admin",
            Role::Owner => "owner",
        }
    }

    pub fn parse(raw: &str) -> Option<Role> {
        match raw {
            "viewer" => Some(Role::Viewer),
            "member" => Some(Role::Member),
            "admin" => Some(Role::Admin),
            "owner" => Some(Role::Owner),
            _ => None,
        }
    }
}

/// Whether a user holding `holder` may hand out `granted`: admins invite
/// members, only owners invite admins and owners.
pub fn may_grant(holder: Option<Role>, granted: Role) -> bool {
    match holder {
        Some(Role::Owner) => true,
        Some(Role::Admin) => granted <= Role::Member,
        _ => false,
    }
}

/// The founder-as-owner shortcut, checked against membership: `true` when
/// `user` holds at least `needed` in its own tenant. Without a console
/// store a user is always the owner of its own tenant.
pub async fn holds_own_tenant(
    console: Option<&dyn ConsoleStore>,
    user: &str,
    needed: Role,
) -> anyhow::Result<bool> {
    let Some(store) = console else {
        return Ok(true);
    };
    Ok(effective_role(store, user, user)
        .await?
        .is_some_and(|r| r >= needed)
        && lifecycle_block(store, user).await?.is_none())
}

pub fn selected_tenant(headers: &HeaderMap, user_id: &str) -> String {
    headers
        .get(TENANT_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(user_id)
        .to_string()
}

/// Whether `user` founded `tenant`: a personal tenant's id is its founder's
/// user id. An Org id is never a user.
pub fn is_founder(tenant: &str, user: &str) -> bool {
    tenant == user && !tenant.starts_with(crate::console::orgs::ORG_PREFIX)
}

pub async fn effective_role(
    store: &dyn ConsoleStore,
    tenant: &str,
    user: &str,
) -> anyhow::Result<Option<Role>> {
    let granted = granted_role(&store.principal_grants(user).await?, user, tenant);
    Ok(match granted {
        Some(role) => Some(role),
        None if is_founder(tenant, user) && store.get_member(tenant, user).await?.is_none() => {
            Some(Role::Owner)
        }
        None => None,
    })
}

/// The highest role bundle `user` is granted Org-wide in `tenant`: the role
/// shown for a member, whatever its member row says.
pub fn granted_role(grants: &[crate::authz::Grant], user: &str, tenant: &str) -> Option<Role> {
    let scope = crate::authz::scope_of(tenant, None);
    grants
        .iter()
        .filter(|g| g.principal == user && g.scope == scope)
        .filter_map(|g| g.policy.strip_prefix("role:").and_then(Role::parse))
        .max()
}

/// Principals granted `role:owner` Org-wide in `tenant`, the implicit
/// founder included. An
/// account being purged or purged is no owner: the purge drops its member
/// rows, which would otherwise make a demoted founder implicit again.
pub async fn owners(store: &dyn ConsoleStore, tenant: &str) -> anyhow::Result<Vec<String>> {
    let scope = crate::authz::scope_of(tenant, None);
    let mut candidates: Vec<String> = store
        .org_grants(tenant)
        .await?
        .into_iter()
        .filter(|g| g.scope == scope && g.policy == role_policy(Role::Owner))
        .map(|g| g.principal)
        .collect();
    candidates.dedup();
    if is_founder(tenant, tenant)
        && store.get_member(tenant, tenant).await?.is_none()
        && !candidates.iter().any(|u| u == tenant)
    {
        candidates.push(tenant.to_string());
    }
    let mut out = Vec::with_capacity(candidates.len());
    for user in candidates {
        let status = store.account_state(&user).await?.map(|s| s.status);
        if !matches!(
            status.as_deref(),
            Some(super::account::ACCOUNT_PURGING | super::account::ACCOUNT_DELETED)
        ) {
            out.push(user);
        }
    }
    Ok(out)
}

/// `Some(status)` when the tenant is scheduled for deletion or deleted.
/// Whether `tenant` has been deleted and waits for its purge.
pub async fn is_deleted(store: &dyn ConsoleStore, tenant: &str) -> anyhow::Result<bool> {
    Ok(lifecycle_block(store, tenant)
        .await?
        .is_some_and(|s| s == super::tenancy_store::TENANT_DELETED))
}

pub async fn lifecycle_block(
    store: &dyn ConsoleStore,
    tenant: &str,
) -> anyhow::Result<Option<String>> {
    Ok(store
        .tenant_state(tenant)
        .await?
        .map(|s| s.status)
        .filter(|s| s == TENANT_PENDING_DELETION || s == TENANT_PURGING || s == TENANT_DELETED))
}

fn refuse(status: StatusCode, message: &str) -> Box<Response> {
    Box::new((status, Json(json!({ "error": message }))).into_response())
}

/// The tenant a signed-in user manages agents and services in, for the
/// identity routes outside the console: the selected tenant, where the
/// user must be an admin or owner and the tenant must not be scheduled for
/// deletion. Without a console store only the user's own tenant exists.
pub async fn managed_tenant(
    console: Option<&dyn ConsoleStore>,
    headers: &HeaderMap,
    user_id: &str,
) -> Result<String, Box<Response>> {
    let tenant = selected_tenant(headers, user_id);
    let Some(store) = console else {
        return if tenant == user_id {
            Ok(tenant)
        } else {
            Err(refuse(StatusCode::FORBIDDEN, "not a member of that tenant"))
        };
    };
    let internal = |e: anyhow::Error| {
        tracing::error!(error = %e, "tenancy lookup");
        refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
    };
    let role = effective_role(store, &tenant, user_id)
        .await
        .map_err(internal)?;
    if !role.is_some_and(|r| r >= Role::Admin) {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            "managing agents needs the admin or owner role in that tenant",
        ));
    }
    if lifecycle_block(store, &tenant)
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            "the tenant is scheduled for deletion",
        ));
    }
    Ok(tenant)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_order_member_admin_owner() {
        assert!(Role::Owner > Role::Admin && Role::Admin > Role::Member);
        assert!(Role::Member > Role::Viewer);
        assert!(may_grant(Some(Role::Admin), Role::Viewer));
        assert!(!may_grant(Some(Role::Viewer), Role::Viewer));
        assert_eq!(Role::parse(ROLE_NONE), None);
        assert_eq!(Role::parse("owner"), Some(Role::Owner));
    }

    #[test]
    fn the_header_selects_and_absence_means_own_tenant() {
        let mut h = HeaderMap::new();
        assert_eq!(selected_tenant(&h, "usr_a"), "usr_a");
        h.insert(TENANT_HEADER, "usr_b".parse().unwrap());
        assert_eq!(selected_tenant(&h, "usr_a"), "usr_b");
    }
}
