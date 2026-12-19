//! Every console route refuses an agent with no role in its tenant, and no
//! console handler judges agents itself: that is the resolver's job alone.

use super::harness::*;
use super::lab::{Auth, OWNER};
use assay_auth::authz::catalogue::{OPEN, SELF, least_role};
use assay_auth::console::routes::ROUTES;
use axum::http::StatusCode;
use serde_json::json;

/// Routes an agent calls only on its own behalf, with no tenant role: they
/// must still refuse an unauthenticated caller. `/actor` describes the
/// caller itself; every other actor route keeps the role judgement.
const SELF_ROUTES: [&str; 3] = ["/actor", "/agents/me/avatar", "/grant-requests"];

#[tokio::test]
async fn every_console_route_refuses_an_agent_without_a_role() {
    let l = console_lab().await;
    let stray = l.agent(OWNER, "stray", 9).await;
    let token = l.token(&stray.did, &stray.key).await;
    assert!(ROUTES.len() > 90, "the route table lists every route");
    for (method, path, ..) in ROUTES {
        let own_behalf = SELF_ROUTES.contains(path);
        let concrete: String = path
            .split('/')
            .map(|s| if s.starts_with('{') { "x" } else { s })
            .collect::<Vec<_>>()
            .join("/");
        let method = method.to_uppercase();
        let body = (method != "GET").then(|| json!({}));
        let auth = if own_behalf {
            Auth::None
        } else {
            Auth::Bearer(&token)
        };
        let r = l
            .call(&method, &format!("/api{concrete}"), auth, body)
            .await;
        assert!(
            matches!(
                r.status,
                StatusCode::FORBIDDEN
                    | StatusCode::NOT_FOUND
                    | StatusCode::UNAUTHORIZED
                    | StatusCode::UNPROCESSABLE_ENTITY
                    | StatusCode::BAD_REQUEST
            ),
            "{method} {path} let a role-less agent through: {} {:?}",
            r.status,
            r.body
        );
    }
}

#[test]
fn only_the_resolver_recognises_agents() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/src/console");
    let judged = [
        "agent_caller(",
        "live_agent(",
        "is_agent_did(",
        "authorize_mcp_bearer(",
    ];
    let mut stack = vec![std::path::PathBuf::from(root)];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.ends_with("routes/owner.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for needle in judged {
                assert!(
                    !text.contains(needle),
                    "{} judges agents itself ({needle}); use the resolver in routes/owner.rs",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn every_route_names_a_known_permission() {
    for (method, path, permission, _) in ROUTES {
        assert!(
            [SELF, OPEN].contains(permission) || least_role(permission).is_some(),
            "{method} {path} names unknown permission {permission}"
        );
    }
}
