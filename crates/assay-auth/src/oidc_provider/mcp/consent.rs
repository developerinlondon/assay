//! Server-rendered agent consent: the signed-in owner sees which client is
//! asking, names a new agent (or picks an existing engine-custodied one),
//! and approves. Served from the issuer origin so the session cookie and
//! its per-session CSRF token protect the POST.

use axum::Form;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;
use subtle::ConstantTimeEq;

use super::grant::{AgentChoice, connectable_instances, resolve_scopes, stamp_or_reuse};
use super::{audit, lookup_client, mcp};
use crate::ctx::AuthCtx;
use crate::oidc_provider::OidcProviderConfig;
use crate::oidc_provider::authorize as authz;
use crate::oidc_provider::handlers::{
    agent_flow_target, decode_resume, error_html, html_escape_simple as esc, parse_cookie,
    resume_cookie,
};
use crate::oidc_provider::types::OidcClient;
use crate::store::{AgentInstance, Session};

pub struct ConsentView<'a> {
    pub issuer: &'a str,
    pub form_action: &'a str,
    pub client: &'a OidcClient,
    pub redirect_uri: Option<&'a str>,
    pub scopes: &'a [String],
    pub resource: &'a str,
    pub csrf_token: &'a str,
    pub hidden: &'a [(&'a str, &'a str)],
    pub instances: &'a [AgentInstance],
    /// Device flow: the code the owner must match against their device.
    pub user_code: Option<&'a str>,
}

/// Binds an approval to the exact request the page showed: the form
/// carries the hash of the resume cookie it was rendered with, so a resume
/// cookie overwritten by a later authorize navigation no longer matches.
pub fn request_binding(resume: &str) -> String {
    use sha2::{Digest, Sha256};
    data_encoding::HEXLOWER.encode(&Sha256::digest(resume.as_bytes()))
}

fn binding_matches(resume: &str, presented: &str) -> bool {
    bool::from(
        request_binding(resume)
            .as_bytes()
            .ct_eq(presented.as_bytes()),
    )
}

fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url).ok()?.host_str().map(str::to_string)
}

/// Who the owner is trusting, stated by what the server verified: a
/// metadata-document client is vouched for by its domain; a self-registered
/// one only by where it sends the code.
fn provenance(client: &OidcClient, redirect_uri: Option<&str>) -> String {
    if client.client_id.starts_with("https://") {
        let host = host_of(&client.client_id).unwrap_or_default();
        return format!("Published by <strong>{}</strong>.", esc(&host));
    }
    match redirect_uri.and_then(host_of) {
        Some(h) => format!(
            "Self-registered; the name is unverified. It will return to <strong>{}</strong>.",
            esc(&h)
        ),
        None => "Self-registered; the name is unverified.".to_string(),
    }
}

pub fn render(view: &ConsentView<'_>) -> String {
    let scopes = view
        .scopes
        .iter()
        .map(|s| format!("<li>{}</li>", esc(s)))
        .collect::<String>();
    let hidden = view
        .hidden
        .iter()
        .map(|(k, v)| {
            format!(
                r#"<input type="hidden" name="{}" value="{}">"#,
                esc(k),
                esc(v)
            )
        })
        .collect::<String>();
    let device_notice = view
        .user_code
        .map(|c| {
            format!(
                "<p>Code: <strong>{}</strong>. Check it matches the code on your device. \
                 Only approve if you started this on your own device.</p>",
                esc(c)
            )
        })
        .unwrap_or_default();
    let existing = view
        .instances
        .iter()
        .map(|i| {
            format!(
                r#"<label><input type="radio" name="agent" value="{}"> {} <small>{}</small></label><br>"#,
                esc(&i.id),
                esc(&i.display_name),
                esc(&i.did)
            )
        })
        .collect::<String>();
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>Connect an agent</title>
<meta name="viewport" content="width=device-width,initial-scale=1">
<style>body{{font-family:system-ui,sans-serif;max-width:34rem;margin:3rem auto;padding:0 1rem}}
small{{color:#666}}input[type=text]{{width:100%;padding:.4rem}}button{{padding:.5rem 1rem;margin-right:.5rem}}</style>
</head><body>
<h1>Connect {client}</h1>
<p><strong>{client}</strong> wants to act as an agent on your account at <code>{resource}</code>. {provenance}</p>
{device_notice}<p>It will be able to:</p><ul>{scopes}</ul>
<form method="post" action="{action}">
<input type="hidden" name="csrf_token" value="{csrf}">{hidden}
<fieldset><legend>Which agent is this?</legend>
<label><input type="radio" name="agent" value="new" checked> A new agent named</label>
<input type="text" name="agent_name" maxlength="80" value="{client}"><br>{existing}
</fieldset>
<p><button type="submit" name="decision" value="allow">Approve</button>
<button type="submit" name="decision" value="deny">Deny</button></p>
<p><small>Issued by {issuer}. You can revoke the agent at any time.</small></p>
</form></body></html>"#,
        client = esc(&view.client.name),
        resource = esc(view.resource),
        provenance = provenance(view.client, view.redirect_uri),
        scopes = scopes,
        action = esc(view.form_action),
        csrf = esc(view.csrf_token),
        hidden = hidden,
        existing = existing,
        device_notice = device_notice,
        issuer = esc(view.issuer),
    )
}

/// HTML response that may not be framed or cached.
pub fn page(html: String) -> Response {
    let mut r = Html(html).into_response();
    let h = r.headers_mut();
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

#[derive(Debug, Deserialize)]
pub struct AgentConsentForm {
    pub csrf_token: String,
    #[serde(default)]
    pub request_binding: String,
    pub decision: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub agent_name: Option<String>,
}

impl AgentConsentForm {
    pub fn choice(&self) -> AgentChoice {
        match self.agent.as_deref() {
            Some(id) if id != "new" && !id.is_empty() => AgentChoice::Existing {
                instance_id: id.to_string(),
            },
            _ => AgentChoice::New {
                name: self.agent_name.clone().unwrap_or_default(),
            },
        }
    }
}

/// Live session whose CSRF token equals `presented`.
pub async fn session_with_csrf(
    ctx: &AuthCtx,
    headers: &HeaderMap,
    presented: &str,
) -> Result<Session, Response> {
    let session = match parse_cookie(headers, crate::session::SESSION_COOKIE) {
        Some(sid) => ctx.sessions.get(&sid).await.ok().flatten(),
        None => None,
    };
    let Some(session) = session.filter(|s| s.expires_at > super::now_secs()) else {
        return Err(error_html(StatusCode::UNAUTHORIZED, "no active session"));
    };
    if !bool::from(session.csrf_token.as_bytes().ct_eq(presented.as_bytes())) {
        return Err(error_html(StatusCode::FORBIDDEN, "csrf mismatch"));
    }
    Ok(session)
}

fn clear_resume(provider: &OidcProviderConfig, mut r: Response) -> Response {
    let (name, secure) = resume_cookie(provider);
    if let Ok(v) = format!("{name}=; Path=/;{secure} HttpOnly; SameSite=Lax; Max-Age=0").parse() {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
    r
}

/// `POST {issuer}/authorize/agent`.
pub async fn agent_consent_post(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Form(form): Form<AgentConsentForm>,
) -> Response {
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (Some(mcp), Some(store)) = (mcp(provider), ctx.agent_identity.as_ref()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(resume) = parse_cookie(&headers, resume_cookie(provider).0) else {
        return error_html(StatusCode::BAD_REQUEST, "consent flow has no resume state");
    };
    let session = match session_with_csrf(&ctx, &headers, &form.csrf_token).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !binding_matches(&resume, &form.request_binding) {
        audit("oauth.mcp.consent_unbound", &[("user", &session.user_id)]);
        return error_html(
            StatusCode::BAD_REQUEST,
            "This approval no longer matches the request it showed. Start again from the app.",
        );
    }
    let Some(req) = decode_resume(&resume) else {
        return error_html(
            StatusCode::BAD_REQUEST,
            "consent resume payload is malformed",
        );
    };
    let client = match lookup_client(provider, &req.client_id).await {
        Ok(Some(c)) => c,
        _ => return error_html(StatusCode::BAD_REQUEST, "unknown client"),
    };
    if !matches!(
        authz::validate_for(&req, &client, true),
        authz::AuthorizeValidation::Ok { .. }
    ) || !matches!(agent_flow_target(provider, &req, &client).await, Ok(true))
    {
        return error_html(
            StatusCode::BAD_REQUEST,
            "the authorization request is not valid",
        );
    }
    let issuer = provider.issuer.as_str();
    if form.decision != "allow" {
        audit(
            "oauth.mcp.consent_denied",
            &[("client_id", &client.client_id), ("user", &session.user_id)],
        );
        let url = authz::redirect_with_error(
            &req.redirect_uri,
            "access_denied",
            "the owner denied the request",
            req.state.as_deref(),
        );
        return clear_resume(
            provider,
            Redirect::to(&authz::append_iss(&url, issuer)).into_response(),
        );
    }
    let scopes = match resolve_scopes(&req.scope, mcp) {
        Ok(s) => s,
        Err(e) => return error_html(StatusCode::BAD_REQUEST, &e),
    };
    let instance = match stamp_or_reuse(
        store.as_ref(),
        &session.user_id,
        &client,
        form.choice(),
        &mcp.config.scopes,
    )
    .await
    {
        Ok(i) => i,
        Err(e) => return error_html(StatusCode::BAD_REQUEST, &e),
    };
    let code = authz::build_code(&instance.did, &req, scopes);
    if let Err(e) = provider.codes.create(&code).await {
        return error_html(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("persist authorization code: {e}"),
        );
    }
    audit(
        "oauth.mcp.consent_approved",
        &[
            ("client_id", &client.client_id),
            ("user", &session.user_id),
            ("did", &instance.did),
        ],
    );
    let url = authz::redirect_with_code(&req.redirect_uri, &code.code, req.state.as_deref());
    clear_resume(
        provider,
        Redirect::to(&authz::append_iss(&url, issuer)).into_response(),
    )
}

/// Render the agent consent page for a validated authorize request.
pub async fn render_for_authorize(
    ctx: &AuthCtx,
    client: &OidcClient,
    req: &authz::AuthorizeRequest,
    session: &Session,
    scopes: &[String],
    resume: &str,
) -> Response {
    let (Some(provider), Some(store)) = (ctx.oidc_provider.as_ref(), ctx.agent_identity.as_ref())
    else {
        return error_html(
            StatusCode::INTERNAL_SERVER_ERROR,
            "agent identity is not configured",
        );
    };
    let Some(mcp) = mcp(provider) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let instances = connectable_instances(store.as_ref(), &session.user_id).await;
    let action = format!("{}/authorize/agent", provider.issuer);
    let resource = mcp.resource();
    let html = render(&ConsentView {
        issuer: &provider.issuer,
        form_action: &action,
        client,
        redirect_uri: Some(&req.redirect_uri),
        scopes,
        resource: &resource,
        csrf_token: &session.csrf_token,
        hidden: &[("request_binding", &request_binding(resume))],
        instances: &instances,
        user_code: None,
    });
    page(html)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(id: &str, name: &str) -> OidcClient {
        OidcClient::new(id, name, 0.0)
    }

    #[test]
    fn consent_page_escapes_client_supplied_text() {
        let c = client("dcr_x", "<script>alert(1)</script>");
        let html = render(&ConsentView {
            issuer: "https://i.example",
            form_action: "https://i.example/authorize/agent",
            client: &c,
            redirect_uri: Some("https://evil.example/cb"),
            scopes: &["mail".to_string()],
            resource: "https://agentid.rs/mcp",
            csrf_token: "tok",
            hidden: &[],
            instances: &[],
            user_code: None,
        });
        assert!(!html.contains("<script>alert"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("evil.example"));
        assert!(html.contains(r#"name="csrf_token" value="tok""#));
    }

    #[test]
    fn provenance_names_the_verified_domain_for_metadata_clients() {
        let c = client("https://claude.ai/oauth/mcp.json", "Claude");
        assert!(provenance(&c, None).contains("claude.ai"));
        let d = client("dcr_1", "Claude");
        assert!(provenance(&d, Some("http://127.0.0.1:5000/cb")).contains("unverified"));
    }

    #[test]
    fn consent_pages_cannot_be_framed() {
        let r = page(String::new());
        assert_eq!(r.headers()[header::X_FRAME_OPTIONS], "DENY");
        assert!(
            r.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("frame-ancestors 'none'")
        );
    }
}
