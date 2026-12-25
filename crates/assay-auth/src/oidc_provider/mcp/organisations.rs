//! Pick an organisation before disclosing its agents. The selection step
//! carries the original request and never creates a connection.

use axum::http::StatusCode;
use axum::response::Response;

use super::connections::{agents_in, offered_agents, selected_tenant};
use super::consent::{ConsentView, form_field, page, render, render_step, request_binding};
use crate::ctx::AuthCtx;
use crate::oidc_provider::handlers::{error_html, html_escape_simple as esc};
use crate::oidc_provider::org_consent::{self, OrgChoice};

pub(super) const CHOOSE: &str = "choose_org";

fn binding(request: &str, org: &str) -> String {
    request_binding(&format!("{request}\n{org}"))
}

/// Bind the final organisation field to the request and agent list shown.
/// The caller still checks membership immediately before connecting.
pub(super) fn submitted(
    ctx: &AuthCtx,
    body: &[u8],
    decision: &str,
    request: &str,
) -> Result<Option<String>, &'static str> {
    if !ctx.organisation_only() || !matches!(decision, "allow" | CHOOSE) {
        return Ok(None);
    }
    let org = form_field(body, "org")?
        .filter(|s| !s.is_empty())
        .ok_or("Choose an organisation to continue.")?;
    if decision == "allow"
        && form_field(body, "org_binding")?.as_deref() != Some(binding(request, &org).as_str())
    {
        return Err("The organisation has changed. Start again from the app.");
    }
    Ok(Some(org))
}

async fn eligible(ctx: &AuthCtx, user: &str) -> Result<Vec<OrgChoice>, &'static str> {
    let orgs = org_consent::user_orgs(ctx, user)
        .await
        .map_err(|_| "Could not load your organisations. Try again.")?;
    let mut choices = Vec::new();
    for org in orgs {
        if selected_tenant(ctx, user, Some(&org.id)).await.is_ok() {
            choices.push(org);
        }
    }
    Ok(choices)
}

fn choose(view: &ConsentView<'_>, choices: &[OrgChoice]) -> Response {
    let options = choices
        .iter()
        .map(|org| org_consent::option(org, false))
        .collect::<String>();
    let body = format!(
        r#"<div class="sec"><h2>Choose an organisation</h2><fieldset class="opts"><legend class="sr">Where should this agent connect?</legend><div class="list">{options}</div></fieldset></div>"#
    );
    page(render_step(view, &body, CHOOSE, "Continue"))
}

pub(super) async fn present(
    ctx: &AuthCtx,
    user: &str,
    selected: Option<&str>,
    request: &str,
    view: ConsentView<'_>,
) -> Response {
    let Some(store) = ctx.agent_identity.as_deref() else {
        return error_html(StatusCode::NOT_FOUND, "Agent identities are unavailable.");
    };
    if !ctx.organisation_only() {
        let instances = offered_agents(ctx, store, user).await;
        return page(render(&ConsentView {
            instances: &instances,
            ..view
        }));
    }
    let choices = match eligible(ctx, user).await {
        Ok(o) => o,
        Err(msg) => return error_html(StatusCode::INTERNAL_SERVER_ERROR, msg),
    };
    let org = match (selected, choices.as_slice()) {
        (_, []) => {
            return error_html(
                StatusCode::FORBIDDEN,
                "Create an organisation or ask an owner for admin access before connecting an agent.",
            );
        }
        (None, [only]) => only,
        (None, many) => return choose(&view, many),
        (Some(id), orgs) => match orgs.iter().find(|o| o.id == id) {
            Some(org) => org,
            None => {
                return error_html(
                    StatusCode::FORBIDDEN,
                    "You cannot manage that organisation.",
                );
            }
        },
    };
    let instances = agents_in(ctx, store, user, &org.id).await;
    let bound = binding(request, &org.id);
    let mut hidden = view.hidden.to_vec();
    hidden.extend([("org", org.id.as_str()), ("org_binding", bound.as_str())]);
    let name = esc(&org.name);
    let did = esc(&org.did);
    let label = format!(
        r#"<div class="sec"><h2>Organisation</h2><b>{name}</b><code class="did">{did}</code></div>"#
    );
    let view = ConsentView {
        instances: &instances,
        hidden: &hidden,
        ..view
    };
    page(super::consent::render_approval(&view, &label))
}
