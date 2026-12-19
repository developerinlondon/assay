//! Every permission a console or mail route checks, and the curated role
//! bundles granted on joining an Org. A bundle holds each action whose
//! least role is at or below the bundle's role, so the four roles keep
//! exactly the access they had when roles were checked directly.

use crate::console::tenancy::Role;

/// A route the caller uses only on its own behalf; the handler scopes it.
pub const SELF: &str = "self";
/// A route with no tenant caller: public, or the operator's admin key.
pub const OPEN: &str = "open";

/// Each permission and the least role whose bundle holds it.
/// Subscribe the caller's Org to a service, as consent on its client does.
pub const INSTALL_SERVICE: &str = "services.install";

pub const ACTIONS: &[(&str, Role)] = &[
    ("org.read", Role::Viewer),
    ("org.leave", Role::Viewer),
    ("org.member", Role::Member),
    ("org.admin", Role::Admin),
    ("org.owner", Role::Owner),
    ("org.rename", Role::Owner),
    ("org.delete", Role::Owner),
    ("groups.read", Role::Viewer),
    ("groups.manage", Role::Admin),
    ("grants.read", Role::Viewer),
    ("grants.manage", Role::Admin),
    ("access.explain", Role::Owner),
    ("audit.read", Role::Viewer),
    ("audit.govern", Role::Owner),
    ("clients.manage", Role::Admin),
    ("members.read", Role::Member),
    ("members.patch", Role::Member),
    ("members.remove", Role::Member),
    ("members.activity", Role::Admin),
    ("members.title", Role::Admin),
    ("members.evict", Role::Admin),
    ("members.evict_admin", Role::Owner),
    ("members.role", Role::Owner),
    ("invites.manage", Role::Admin),
    ("roles.elevate", Role::Owner),
    ("danger.manage", Role::Owner),
    ("agents.read", Role::Viewer),
    ("agents.manage", Role::Admin),
    ("agents.rename", Role::Admin),
    ("agents.remove", Role::Owner),
    ("subscriptions.manage", Role::Admin),
    ("org_links.read", Role::Member),
    ("org_links.manage", Role::Admin),
    ("services.read", Role::Member),
    ("services.add", Role::Admin),
    (INSTALL_SERVICE, Role::Admin),
    ("services.unpublish", Role::Owner),
    ("joins.manage", Role::Admin),
    ("authz.read", Role::Admin),
    ("authz.manage", Role::Owner),
    ("mail.read", Role::Admin),
    ("mail.manage", Role::Admin),
    ("mail.delete", Role::Admin),
    ("notifications.read", Role::Member),
    ("storage.read", Role::Admin),
    ("storage.write", Role::Admin),
    ("files.delete", Role::Admin),
    ("bindings.read", Role::Member),
    ("bindings.manage", Role::Admin),
];

/// The least role holding `action`; `None` for an unknown action.
pub fn least_role(action: &str) -> Option<Role> {
    ACTIONS.iter().find(|(a, _)| *a == action).map(|(_, r)| *r)
}

/// The policy name of `role`'s bundle.
pub fn role_policy(role: Role) -> String {
    format!("role:{}", role.as_str())
}

/// The actions a policy allows: a role bundle, or `action:<name>` for one
/// permission. An unknown policy allows nothing.
pub fn policy_actions(policy: &str) -> Vec<String> {
    if let Some(role) = policy.strip_prefix("role:").and_then(Role::parse) {
        return ACTIONS
            .iter()
            .filter(|(_, least)| *least <= role)
            .map(|(a, _)| (*a).to_string())
            .collect();
    }
    match policy.strip_prefix("action:") {
        Some(a) if least_role(a).is_some() => vec![a.to_string()],
        _ => Vec::new(),
    }
}
