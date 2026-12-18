use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;

use super::page::{self, View};
use super::{membership, user_orgs};
use crate::ctx::AuthCtx;
use crate::oidc_provider::authorize::AuthorizeRequest;
use crate::oidc_provider::consent::scopes_already_granted;
use crate::oidc_provider::handlers::{
    encode_resume, error_html, issue_authorization_code, resume_set_cookie, server_error_html,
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
    let remembered = match provider
        .consents
        .latest_org(user_id, &client.client_id)
        .await
    {
        Ok(Some(org)) => membership(ctx, user_id, &org).await.ok().flatten(),
        _ => None,
    };
    if !asks_to_choose(req.prompt.as_deref())
        && let Some(org) = &remembered
        && let Ok(Some(grant)) = provider
            .consents
            .get_org(user_id, &client.client_id, &org.id)
            .await
        && scopes_already_granted(&scopes, &grant.scopes)
    {
        return issue_authorization_code(ctx, req, user_id, scopes, Some(org.id.clone())).await;
    }
    let orgs = match user_orgs(ctx, user_id).await {
        Ok(o) => o,
        Err(e) => return server_error_html(&format!("list orgs: {e}")),
    };
    let resume = encode_resume(&req);
    let default_org = remembered
        .map(|o| o.id)
        .or_else(|| orgs.first().map(|o| o.id.clone()));
    let owner = crate::oidc_provider::mcp::consent::owner_label(ctx, user_id).await;
    let view = View {
        client_id: &client.client_id,
        client_name: &client.name,
        form_action: format!("{}/authorize/consent", provider.issuer),
        issuer: &provider.issuer,
        scopes: &scopes,
        orgs: &orgs,
        default_org: default_org.as_deref(),
        csrf_token,
        resume_token: &resume,
        owner: owner.as_deref(),
    };
    let mut response = if wants_json(headers) {
        page::json(&view)
    } else {
        page::html(&view)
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
