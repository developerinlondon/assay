use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;

use super::page::{self, View};
use super::{OrgChoice, membership, user_orgs};
use crate::authz::catalogue::INSTALL_SERVICE;
use crate::authz::gate::{Ask, decide};
use crate::ctx::AuthCtx;
use crate::oidc_provider::authorize::AuthorizeRequest;
use crate::oidc_provider::consent::scopes_already_granted;
use crate::oidc_provider::handlers::{
    encode_resume, error_html, issue_authorization_code, resume_set_cookie, server_error_html,
    signed_resume,
};
use crate::oidc_provider::types::{ConsentGrant, OidcClient};

/// `prompt=consent` or `prompt=select_account` shows the picker even
/// when a remembered grant would cover the request.
fn asks_to_choose(prompt: Option<&str>) -> bool {
    prompt
        .unwrap_or_default()
        .split_whitespace()
        .any(|p| p == "consent" || p == "select_account")
}

fn wants_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("application/json"))
}

/// The authorize step for a request carrying the `org` scope: reuse the
/// remembered (client, Org) grant when it still covers the request and
/// the user is still a member, otherwise show the Org picker.
pub(crate) async fn authorize(
    ctx: &AuthCtx,
    headers: &HeaderMap,
    req: AuthorizeRequest,
    client: &OidcClient,
    scopes: Vec<String>,
    user_id: &str,
    csrf_token: &str,
) -> Response {
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return server_error_html("oidc_provider is not enabled");
    };
    let orgs = match user_orgs(ctx, user_id).await {
        Ok(o) => o,
        Err(e) => return server_error_html(&format!("list orgs: {e}")),
    };
    let choose = ctx.organisation_only() && orgs.len() != 1;
    let remembered = match provider
        .consents
        .latest_org(user_id, &client.client_id)
        .await
    {
        Ok(Some(org)) => membership(ctx, user_id, &org).await.ok().flatten(),
        _ => None,
    };
    if !choose
        && !asks_to_choose(req.prompt.as_deref())
        && let Some(org) = &remembered
        && let Ok(Some(grant)) = provider
            .consents
            .get_org(user_id, &client.client_id, &org.id)
            .await
        && scopes_already_granted(&scopes, &grant.scopes)
    {
        match service_gate(ctx, &client.client_id, user_id, org, false).await {
            Ok(Gate::Open) => {
                return issue_authorization_code(ctx, req, user_id, scopes, Some(org.id.clone()))
                    .await;
            }
            Ok(Gate::Install) => {}
            Err(page) => return page,
        }
    }
    let resume = encode_resume(&req);
    let default_org = if choose {
        None
    } else {
        remembered
            .map(|o| o.id)
            .or_else(|| orgs.first().map(|o| o.id.clone()))
    };
    let owner = crate::oidc_provider::mcp::consent::owner_label(ctx, user_id).await;
    let signed = signed_resume(csrf_token, &resume);
    let view = View {
        client_id: &client.client_id,
        client_name: &client.name,
        form_action: format!("{}/authorize/consent", provider.issuer),
        issuer: &provider.issuer,
        scopes: &scopes,
        orgs: &orgs,
        default_org: default_org.as_deref(),
        csrf_token,
        resume_token: &signed,
        owner: owner.as_deref(),
    };
    let mut response = if wants_json(headers) {
        page::json(&view)
    } else {
        let service = match provider.clients.service(&client.client_id).await {
            Ok(link) => link.map(|(_, slug)| slug),
            Err(_) => return server_error_html("Could not check the requested service."),
        };
        page::html(&view, service.as_deref())
    };
    if let Ok(value) = resume_set_cookie(provider, &resume).parse() {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

/// The Allow step: `org` must be one of the signed-in user's own Orgs,
/// checked here and not trusted from the form. A refusal issues no code.
pub(crate) async fn approve(
    ctx: &AuthCtx,
    req: AuthorizeRequest,
    user_id: &str,
    scopes: Vec<String>,
    org: Option<&str>,
) -> Response {
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return server_error_html("oidc_provider is not enabled");
    };
    let Some(org) = org.map(str::trim).filter(|o| !o.is_empty()) else {
        return error_html(StatusCode::BAD_REQUEST, "Pick the Org to sign in as.");
    };
    let choice = match membership(ctx, user_id, org).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_html(
                StatusCode::FORBIDDEN,
                "You are not a member of that Org. Nothing was shared.",
            );
        }
        Err(e) => return server_error_html(&format!("check membership: {e}")),
    };
    if let Err(page) = service_gate(ctx, &req.client_id, user_id, &choice, true).await {
        return page;
    }
    let grant = ConsentGrant {
        user_id: user_id.to_string(),
        client_id: req.client_id.clone(),
        scopes: scopes.clone(),
        granted_at: crate::oidc_provider::handlers::now_secs(),
    };
    if let Err(e) = provider.consents.upsert_org(&grant, &choice.id).await {
        return server_error_html(&format!("persist consent: {e}"));
    }
    issue_authorization_code(ctx, req, user_id, scopes, Some(choice.id)).await
}

enum Gate {
    /// The client has no service, or the Org already holds it.
    Open,
    /// The Org is not subscribed and this member may subscribe it.
    Install,
}

/// Whether `org` may sign in to the service this client belongs to, if any.
/// Any member may sign in once the Org is subscribed; subscribing it needs
/// `services.install`. With `install` set, a permitted member subscribes the
/// Org here; without it the caller is told to take the consent screen.
/// A linked service that is not published refuses everyone, subscribed or not.
async fn service_gate(
    ctx: &AuthCtx,
    client_id: &str,
    user_id: &str,
    org: &OrgChoice,
    install: bool,
) -> Result<Gate, Response> {
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return Ok(Gate::Open);
    };
    let (tenant, slug) = match provider.clients.service(client_id).await {
        Ok(Some(link)) => link,
        Ok(None) => return Ok(Gate::Open),
        Err(e) => return Err(server_error_html(&format!("load client service: {e}"))),
    };
    let Some(identity) = ctx.agent_identity.as_ref() else {
        return Err(server_error_html("agent identity store not configured"));
    };
    let identity = identity.as_ref();
    let service = match crate::agent_identity::active_service(identity, &tenant, &slug).await {
        Ok(service) => service,
        Err(r) if r.status() == StatusCode::NOT_FOUND => {
            return Err(error_html(
                StatusCode::NOT_FOUND,
                &format!("{slug} isn't available right now."),
            ));
        }
        Err(r) => return Err(server_error_html(&format!("load service: {}", r.status()))),
    };
    let held = crate::agent_identity::has_active_subscription(identity, &service.did, &org.id)
        .await
        .map_err(|e| server_error_html(&format!("list subscriptions: {e}")))?;
    if held {
        return Ok(Gate::Open);
    }
    let ask = Ask {
        action: INSTALL_SERVICE,
        object: None,
    };
    if let Err(r) = decide(ctx, user_id, &org.id, &ask).await {
        if r.status() != StatusCode::FORBIDDEN {
            return Err(server_error_html(&format!(
                "check {INSTALL_SERVICE}: {}",
                r.status()
            )));
        }
        return Err(error_html(
            StatusCode::FORBIDDEN,
            &format!(
                "{} isn't on for {} yet. Ask an admin to turn it on.",
                service.display_name, org.name
            ),
        ));
    }
    if !install {
        return Ok(Gate::Install);
    }
    match crate::agent_identity::subscribe(identity, &org.id, &tenant, &slug).await {
        Ok(_) => Ok(Gate::Open),
        Err(r) if r.status() == StatusCode::CONFLICT => Ok(Gate::Open),
        Err(r) => Err(server_error_html(&format!(
            "install service: {}",
            r.status()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::asks_to_choose;

    #[test]
    fn select_account_and_consent_force_the_picker() {
        assert!(asks_to_choose(Some("select_account")));
        assert!(asks_to_choose(Some("login consent")));
        assert!(!asks_to_choose(Some("login")));
        assert!(!asks_to_choose(None));
    }
}
