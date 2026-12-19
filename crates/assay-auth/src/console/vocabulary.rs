//! The grant vocabulary: every relation the tenant grant API writes, on
//! which object type, to which subject types. Write validation and the
//! descriptor served at `GET /grants/vocabulary` both read this one table,
//! so adding a grantable relation is a data change here.

use serde::Serialize;

use crate::principal::{
    AGENT_TYPE, GROUP_TYPE, MEMBER_RELATION, MESSAGE_SEND, SERVICE_CONSUMER, SERVICE_TYPE,
    USER_TYPE,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SubjectKind {
    pub subject_type: &'static str,
    /// Empty for a direct subject; the userset relation otherwise.
    pub relation: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct GrantKind {
    pub object_type: &'static str,
    pub relation: &'static str,
    pub subject_types: &'static [SubjectKind],
    pub title: &'static str,
    pub description: &'static str,
}

const PRINCIPALS: &[SubjectKind] = &[
    SubjectKind {
        subject_type: AGENT_TYPE,
        relation: "",
    },
    SubjectKind {
        subject_type: USER_TYPE,
        relation: "",
    },
    SubjectKind {
        subject_type: GROUP_TYPE,
        relation: MEMBER_RELATION,
    },
];

pub const GRANTS: &[GrantKind] = &[
    GrantKind {
        object_type: AGENT_TYPE,
        relation: MESSAGE_SEND,
        subject_types: PRINCIPALS,
        title: "Message",
        description: "The subject may send messages to this agent.",
    },
    GrantKind {
        object_type: SERVICE_TYPE,
        relation: SERVICE_CONSUMER,
        subject_types: PRINCIPALS,
        title: "Use service",
        description: "The subject may call this service.",
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Described {
    pub name: &'static str,
    pub description: &'static str,
}

pub const ROLES: &[Described] = &[
    Described {
        name: "member",
        description: "Reads groups, grants, access and the audit feed.",
    },
    Described {
        name: "admin",
        description: "Also manages agents, groups, grants, invites for members, clients, subscriptions and agent messages.",
    },
    Described {
        name: "owner",
        description: "Also changes roles, invites admins and owners, and uses the danger zone.",
    },
];

pub const SCOPES: &[Described] = &[
    Described {
        name: "audit:read",
        description: "Read the tenant audit feed.",
    },
    Described {
        name: "grants:read",
        description: "Read groups, grants, requests and effective access.",
    },
    Described {
        name: "grants:write",
        description: "Change groups and grants; decide requests.",
    },
    Described {
        name: "mail:read",
        description: "Read the tenant's agents' messages (needs the admin role).",
    },
    Described {
        name: "storage:read",
        description: "Read storage usage, limits and increase requests (needs the admin role).",
    },
    Described {
        name: "storage:write",
        description: "Change storage limits and decide increase requests (needs the admin role).",
    },
];

/// The grant kind for `relation`, if the API writes it.
pub fn grant_kind(relation: &str) -> Option<&'static GrantKind> {
    GRANTS.iter().find(|g| g.relation == relation)
}

pub fn is_grant_relation(relation: &str) -> bool {
    grant_kind(relation).is_some()
}

impl GrantKind {
    pub fn accepts(&self, subject_type: &str, subject_relation: &str) -> bool {
        self.subject_types
            .iter()
            .any(|s| s.subject_type == subject_type && s.relation == subject_relation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relations_are_unique_and_scopes_match_the_token_scopes() {
        for (i, g) in GRANTS.iter().enumerate() {
            assert!(GRANTS[i + 1..].iter().all(|o| o.relation != g.relation));
        }
        #[cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]
        {
            let names: Vec<_> = SCOPES.iter().map(|s| s.name).collect();
            let parsed: Vec<_> = crate::console::routes::Scope::ALL
                .iter()
                .map(|s| s.as_str())
                .collect();
            assert_eq!(names, parsed);
        }
    }
}
