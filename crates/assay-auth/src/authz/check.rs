//! `authz_check`: may a principal take an action in an Org, optionally on
//! one object there? Decided by assay-authz over the principal's stored
//! grants (deny wins, nothing allows by default).

use assay_authz::{
    CheckOptions, Effect, Engine, EngineConfig, ResolvedGrant, Scope, ScopeEntry, Statement,
    Subject, SubjectEntry,
};

use super::catalogue::policy_actions;

/// One grant: `policy` for `principal` (a user id or an agent DID) at
/// `scope`, which is `org/<id>` or `org/<id>/<kind>/<object>`.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub principal: String,
    pub org: String,
    pub scope: String,
    pub policy: String,
}

impl Grant {
    pub fn new(principal: &str, org: &str, scope: &str, policy: &str) -> Self {
        Self {
            principal: principal.to_string(),
            org: org.to_string(),
            scope: scope.to_string(),
            policy: policy.to_string(),
        }
    }
}

/// The answer to one check.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    /// Some grant in the Org, none for this action here: 403.
    Forbidden,
    /// No grant at or under the Org: 404, as if it did not exist.
    Hidden,
}

/// The scope string of `org`, or of one object in it.
pub fn scope_of(org: &str, object: Option<(&str, &str)>) -> String {
    match object {
        Some((kind, id)) => format!("org/{org}/{kind}/{id}"),
        None => format!("org/{org}"),
    }
}

fn entry(scope: &str) -> ScopeEntry {
    ScopeEntry::Valid(Scope {
        kind: "org".into(),
        id: scope.to_string(),
    })
}

fn resolved(g: &Grant) -> ResolvedGrant {
    ResolvedGrant {
        policy_id: g.policy.clone(),
        policy_name: g.policy.clone(),
        subject: SubjectEntry::Valid(Subject {
            kind: "principal".into(),
            id: g.principal.clone(),
        }),
        scope: entry(&g.scope),
        statements: vec![Statement {
            effect: Effect::Allow,
            actions: policy_actions(&g.policy),
            resources: vec!["*".into()],
            conditions: None,
        }],
        bounds: None,
    }
}

/// Decide `action` for `principal` in `org` (on `object` when named) from
/// `grants`, the principal's grants.
pub fn authz_check(
    grants: &[Grant],
    principal: &str,
    action: &str,
    org: &str,
    object: Option<(&str, &str)>,
) -> Verdict {
    let base = scope_of(org, None);
    let under = format!("{base}/");
    let mine: Vec<ResolvedGrant> = grants
        .iter()
        .filter(|g| g.principal == principal && (g.scope == base || g.scope.starts_with(&under)))
        .map(resolved)
        .collect();
    if mine.is_empty() {
        return Verdict::Hidden;
    }
    let resource = scope_of(org, object);
    let mut chain = vec![entry(&base)];
    if object.is_some() {
        chain.push(entry(&resource));
    }
    let engine = Engine::new(EngineConfig {
        grants: mine,
        default_scope_chain: chain,
        ..Default::default()
    });
    let subject = SubjectEntry::Valid(Subject {
        kind: "principal".into(),
        id: principal.to_string(),
    });
    if engine
        .check(&[subject], action, &resource, &CheckOptions::default())
        .allowed
    {
        Verdict::Allow
    } else {
        Verdict::Forbidden
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authz::catalogue::{ACTIONS, role_policy};
    use crate::console::tenancy::Role;

    #[test]
    fn each_role_bundle_allows_exactly_the_rows_at_or_below_it() {
        for role in [Role::Viewer, Role::Member, Role::Admin, Role::Owner] {
            let grants = [Grant::new("p", "o", "org/o", &role_policy(role))];
            for (action, least) in ACTIONS {
                let want = if role >= *least {
                    Verdict::Allow
                } else {
                    Verdict::Forbidden
                };
                let got = authz_check(&grants, "p", action, "o", None);
                assert_eq!(got, want, "{role:?} {action}");
            }
        }
    }
}
