//! `reports_to`: every member of the tenant, human or agent, may report to
//! one other member. Cycles are refused. When a member is removed, the people
//! who reported to them move up to that member's manager, or to an Admin when
//! there was none.

use std::collections::HashMap;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use super::model::{Fail, perm};
use crate::console::routes::{
    Access, Owner, Reply, Scope, console_store, fail, flatten, internal, owner,
};
use crate::console::tenancy::Role;
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

/// `true` when making `manager` the manager of `subject` would close a loop.
pub fn would_cycle(edges: &HashMap<String, String>, subject: &str, manager: &str) -> bool {
    let mut at = manager;
    for _ in 0..=edges.len() {
        if at == subject {
            return true;
        }
        match edges.get(at) {
            Some(next) => at = next,
            None => return false,
        }
    }
    true
}

/// Everyone who can hold a manager: the tenant's members (the founder
/// included) and its agents.
pub async fn tenant_subjects(
    ctx: &AuthCtx,
    tenant: &str,
) -> Result<Vec<(String, Option<Role>)>, Fail> {
    let console = console_store(ctx)?;
    let mut out: Vec<(String, Option<Role>)> = console
        .list_members(tenant)
        .await
        .map_err(|e| internal("list members", e))?
        .into_iter()
        .filter(|m| m.role != crate::console::tenancy::ROLE_NONE)
        .map(|m| (m.user_id, Role::parse(&m.role)))
        .collect();
    if !out.iter().any(|(s, _)| s == tenant) {
        out.push((tenant.to_string(), Some(Role::Owner)));
    }
    let agents = crate::agent_identity::identity_store(ctx)?
        .list_instances(tenant, None)
        .await
        .map_err(|e| internal("list agents", e))?;
    for a in agents {
        if !out.iter().any(|(s, _)| *s == a.did) {
            out.push((a.did, None));
        }
    }
    Ok(out)
}

/// Where the reports of a removed member go: their manager, else an Admin
/// (an Owner when no Admin remains).
pub fn successor(
    edges: &HashMap<String, String>,
    subjects: &[(String, Option<Role>)],
    removed: &str,
) -> Option<String> {
    if let Some(m) = edges.get(removed) {
        return Some(m.clone());
    }
    let holding = |role: Role| {
        subjects
            .iter()
            .find(|(s, r)| s != removed && *r == Some(role))
            .map(|(s, _)| s.clone())
    };
    holding(Role::Admin).or_else(|| holding(Role::Owner))
}

/// Re-home everyone who reported to `removed` and forget `removed`.
pub async fn reparent_on_removal(ctx: &AuthCtx, tenant: &str, removed: &str) -> Result<(), Fail> {
    let store = perm(ctx)?;
    let edges: HashMap<_, _> = store
        .list_reports_to(tenant)
        .await
        .map_err(|e| internal("list reports_to", e))?
        .into_iter()
        .collect();
    let subjects = tenant_subjects(ctx, tenant).await?;
    let to = successor(&edges, &subjects, removed);
    let mut rest = edges.clone();
    rest.remove(removed);
    for (child, _) in edges.iter().filter(|(_, m)| *m == removed) {
        rest.remove(child);
        let target = to.as_deref().filter(|t| !would_cycle(&rest, child, t));
        store
            .set_reports_to(tenant, child, target)
            .await
            .map_err(|e| internal("reparent report", e))?;
        if let Some(t) = target {
            rest.insert(child.clone(), t.to_string());
        }
    }
    store
        .reparent_reports(tenant, removed, None)
        .await
        .map_err(|e| internal("forget removed member", e))
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let o = owner(&headers, &ctx, &keys, Access::Read(Scope::GrantsRead)).await?;
            let rows = perm(&ctx)?
                .list_reports_to(&o.tenant_id)
                .await
                .map_err(|e| internal("list reports_to", e))?;
            let rows: Vec<_> = rows
                .into_iter()
                .map(
                    |(subject, reports_to)| json!({ "subject": subject, "reports_to": reports_to }),
                )
                .collect();
            Ok(Json(json!({ "reports_to": rows })).into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetBody {
    pub subject: String,
    pub reports_to: Option<String>,
}

pub async fn set(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<SetBody>,
) -> Response {
    flatten(set_inner(&ctx, &keys, &headers, body).await)
}

async fn set_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: SetBody,
) -> Reply {
    let o = owner(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    set_as(ctx, &o, body).await
}

/// Set or clear whom `body.subject` reports to, as `o`.
pub async fn set_as(ctx: &AuthCtx, o: &Owner, body: SetBody) -> Reply {
    let subjects = tenant_subjects(ctx, &o.tenant_id).await?;
    let known = |s: &str| subjects.iter().any(|(k, _)| k == s);
    if !known(&body.subject) {
        return Err(fail(
            StatusCode::NOT_FOUND,
            "subject is not a member of this tenant",
        ));
    }
    let store = perm(ctx)?;
    if let Some(m) = body.reports_to.as_deref() {
        if !known(m) {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "the manager is not a member of this tenant",
            ));
        }
        let edges: HashMap<_, _> = store
            .list_reports_to(&o.tenant_id)
            .await
            .map_err(|e| internal("list reports_to", e))?
            .into_iter()
            .collect();
        if would_cycle(&edges, &body.subject, m) {
            return Err(fail(
                StatusCode::CONFLICT,
                "that would make a reporting loop",
            ));
        }
    }
    store
        .set_reports_to(&o.tenant_id, &body.subject, body.reports_to.as_deref())
        .await
        .map_err(|e| internal("set reports_to", e))?;
    Ok(Json(json!({ "subject": body.subject, "reports_to": body.reports_to })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edges(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn a_loop_of_any_length_is_refused() {
        let e = edges(&[("b", "a"), ("c", "b")]);
        assert!(would_cycle(&e, "a", "a"), "self");
        assert!(would_cycle(&e, "a", "b"), "a reports to its own report");
        assert!(would_cycle(&e, "a", "c"), "two steps down");
        assert!(!would_cycle(&e, "c", "a"), "moving down the chain is fine");
        assert!(!would_cycle(&e, "x", "c"), "an unrelated subject");
    }

    #[test]
    fn an_existing_loop_cannot_hang_the_check() {
        let e = edges(&[("a", "b"), ("b", "a")]);
        assert!(would_cycle(&e, "z", "a"));
    }

    #[test]
    fn reports_go_to_the_manager_else_an_admin_else_an_owner() {
        let subjects = vec![
            ("o".to_string(), Some(Role::Owner)),
            ("adm".to_string(), Some(Role::Admin)),
            ("m".to_string(), Some(Role::Member)),
        ];
        assert_eq!(
            successor(&edges(&[("m", "adm")]), &subjects, "m").as_deref(),
            Some("adm")
        );
        assert_eq!(
            successor(&edges(&[]), &subjects, "m").as_deref(),
            Some("adm")
        );
        assert_eq!(
            successor(&edges(&[]), &subjects, "adm").as_deref(),
            Some("o")
        );
    }
}
