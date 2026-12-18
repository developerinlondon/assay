//! The services and actions the permissions console grants. Messaging is
//! backed by real `message_send` tuples; other services record allow
//! entries that the service reads back, and planned services are listed but
//! cannot be granted yet.

use serde::Serialize;

pub const MESSAGING: &str = "agentid-send";
pub const MESSAGE_SEND_ACTION: &str = "message.send";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ActionDef {
    pub name: &'static str,
    /// What the scope field means for this action.
    pub scope_kind: &'static str,
    /// Completes "X will be able to ..." in change impact sentences.
    pub phrase: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ServiceDef {
    pub slug: &'static str,
    pub title: &'static str,
    /// `live`, `planned` or `future`. Only live services accept grants.
    pub status: &'static str,
    pub blurb: &'static str,
    pub scope_noun: &'static str,
    pub actions: &'static [ActionDef],
}

const fn action(name: &'static str, scope_kind: &'static str, phrase: &'static str) -> ActionDef {
    ActionDef {
        name,
        scope_kind,
        phrase,
    }
}

pub const SERVICES: &[ServiceDef] = &[
    ServiceDef {
        slug: "peg",
        title: "Peg",
        status: "live",
        blurb: "project management \u{b7} peg.rs",
        scope_noun: "project",
        actions: &[
            action("items.read", "project", "read Peg items"),
            action("items.claim", "project", "claim Peg items"),
            action("items.comment", "project", "comment on Peg items"),
            action(
                "items.move_to_review",
                "project",
                "move Peg items to review",
            ),
            action("cost.report", "project", "report cost on Peg items"),
            action("planning.manage", "project", "manage Peg planning"),
        ],
    },
    ServiceDef {
        slug: MESSAGING,
        title: "Messaging relay",
        status: "live",
        blurb: "agentid-send \u{b7} one grant per recipient",
        scope_noun: "recipient",
        actions: &[action(MESSAGE_SEND_ACTION, "recipient", "message")],
    },
    ServiceDef {
        slug: "browser-pool",
        title: "Browser pool",
        status: "planned",
        blurb: "browser.deepbrain.space",
        scope_noun: "profile",
        actions: &[
            action("lease.open", "profile", "open browser leases"),
            action("cdp.connect", "profile", "connect over CDP"),
            action("jobs.run", "profile", "run browser jobs"),
            action("profiles.named", "profile", "use named profiles"),
        ],
    },
    ServiceDef {
        slug: "openbao",
        title: "OpenBao",
        status: "future",
        blurb: "secret.read per path",
        scope_noun: "secret path",
        actions: &[action("secret.read", "secret_path", "read secrets")],
    },
];

pub fn service(slug: &str) -> Option<&'static ServiceDef> {
    SERVICES.iter().find(|s| s.slug == slug)
}

pub fn action_def(
    service_slug: &str,
    name: &str,
) -> Option<(&'static ServiceDef, &'static ActionDef)> {
    let s = service(service_slug)?;
    s.actions.iter().find(|a| a.name == name).map(|a| (s, a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_and_actions_are_unique() {
        for (i, s) in SERVICES.iter().enumerate() {
            assert!(SERVICES[i + 1..].iter().all(|o| o.slug != s.slug));
            for (j, a) in s.actions.iter().enumerate() {
                assert!(s.actions[j + 1..].iter().all(|o| o.name != a.name));
            }
        }
    }

    #[test]
    fn only_live_services_have_grantable_actions() {
        assert_eq!(service("peg").unwrap().status, "live");
        assert_ne!(service("openbao").unwrap().status, "live");
        assert!(action_def("peg", "items.read").is_some());
        assert!(action_def("peg", "nope").is_none());
    }
}
