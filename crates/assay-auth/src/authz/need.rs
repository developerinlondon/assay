//! The permission a routed request needs, set per route by `route_table!`
//! and read by the console resolver.

use axum::extract::{FromRequestParts, RawPathParams, Request};
use axum::middleware::Next;
use axum::response::Response;

/// What one route checks: its permission, the Org named by a path
/// parameter (else the selected Org), and the object it acts on.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Need {
    pub action: &'static str,
    pub org: Option<String>,
    pub object: Option<(&'static str, String)>,
    /// The route changes state, so an allow is audited too.
    pub write: bool,
}

tokio::task_local! {
    static NEED: Need;
}

/// The routed request's [`Need`], when it runs under a route table.
pub fn current() -> Option<Need> {
    NEED.try_with(Need::clone).ok()
}

/// Run `req` with its route's [`Need`] in scope. `kind` names the path
/// parameter `param`: `org` for the Org itself, else an object's kind.
#[doc(hidden)]
pub async fn scope(
    action: &'static str,
    write: bool,
    target: Option<(&'static str, &'static str)>,
    req: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = req.into_parts();
    let value = match target {
        Some((_, param)) => RawPathParams::from_request_parts(&mut parts, &())
            .await
            .ok()
            .and_then(|p| p.iter().find(|(k, _)| *k == param).map(|(_, v)| v.to_string())),
        None => None,
    };
    let req = Request::from_parts(parts, body);
    let (org, object) = match (target, value) {
        (Some(("org", _)), org) => (org, None),
        (Some((kind, _)), Some(v)) => (None, Some((kind, v))),
        _ => (None, None),
    };
    let need = Need {
        action,
        org,
        object,
        write,
    };
    NEED.scope(need, next.run(req)).await
}
