//! Server-rendered agent consent: the signed-in owner sees which client is
//! asking, names a new agent (or picks an existing engine-custodied one),
//! and approves. Served from the issuer origin so the session cookie and
//! its per-session CSRF token protect the POST.

use axum::extract::{RawForm, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use subtle::ConstantTimeEq;

use super::grant::{AgentChoice, BindError, ConnectableAgent, resolve_scopes};
use super::organisations;
use super::pages::{Icon, document_at, icon, identicon, short_did};
use super::{audit, lookup_client, mcp};
use crate::ctx::AuthCtx;
use crate::oidc_provider::OidcProviderConfig;
use crate::oidc_provider::authorize as authz;
use crate::oidc_provider::handlers::{
    agent_flow_target, decode_resume, error_html, html_escape_simple as esc, parse_cookie,
    resume_cookie, signed_resume, verify_signed_resume,
};
use crate::oidc_provider::types::{CustodyTransfer, OidcClient};
use crate::store::Session;

pub struct ConsentView<'a> {
    pub issuer: &'a str,
    pub form_action: &'a str,
    pub client: &'a OidcClient,
    pub redirect_uri: Option<&'a str>,
    pub scopes: &'a [String],
    pub resource: &'a str,
    pub resource_name: Option<&'a str>,
    pub csrf_token: &'a str,
    pub hidden: &'a [(&'a str, &'a str)],
    pub instances: &'a [ConnectableAgent],
    /// Device flow: the code the owner must match against their device.
    pub user_code: Option<&'a str>,
    /// The signed-in owner, as shown in the page header.
    pub owner: Option<&'a str>,
    /// Re-render after a refused approval: preselect this agent and say
    /// the custody transfer was not confirmed.
    pub unconfirmed_transfer: Option<&'a str>,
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

fn verified(client: &OidcClient) -> bool {
    client.client_id.starts_with("https://")
}

/// Who the owner is trusting, stated by what the server verified: a
/// metadata-document client is vouched for by its domain; a self-registered
/// one only by where it sends the code.
fn provenance(client: &OidcClient, redirect_uri: Option<&str>) -> String {
    if verified(client) {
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

fn verify_tag(client: &OidcClient) -> String {
    if verified(client) {
        format!(
            r#"<span class="tag tag-live">{}Verified</span>"#,
            icon(Icon::Check)
        )
    } else {
        format!(
            r#"<span class="tag tag-warn">{}Unverified</span>"#,
            icon(Icon::Warn)
        )
    }
}

fn header(view: &ConsentView<'_>) -> String {
    let name = esc(&view.client.name);
    let initial = esc(&view
        .client
        .name
        .chars()
        .find(|c| c.is_alphanumeric())
        .unwrap_or('?')
        .to_uppercase()
        .to_string());
    let (tile, badge) = if verified(view.client) {
        (
            "tile app ok",
            format!(r#"<span class="bdg g">{}</span>"#, icon(Icon::Check)),
        )
    } else {
        (
            "tile app",
            format!(r#"<span class="bdg w">{}</span>"#, icon(Icon::Warn)),
        )
    };
    let (eyebrow, lede) = if view.user_code.is_some() {
        (
            "Device connection request",
            format!(
                "A device running <strong>{name}</strong> is asking to act as an agent on your account."
            ),
        )
    } else {
        (
            "App connection request",
            format!("<strong>{name}</strong> wants to act as an agent on your account."),
        )
    };
    format!(
        r#"<div class="pad pb22"><div class="hs"><span class="{tile}" aria-hidden="true">{initial}{badge}</span><span class="wire"></span><span class="tile id" aria-hidden="true">{shield}</span></div>
<p class="eyebrow">{eyebrow} {tag}</p><h1 class="md">Connect {name}?</h1>
<p class="lede">{lede} Check who is asking, then choose which agent it becomes.</p></div>"#,
        shield = icon(Icon::Shield),
        tag = verify_tag(view.client),
    )
}

fn device_code_section(code: &str) -> String {
    format!(
        r#"<div class="sec"><h2>Match this code</h2><div class="code">{}</div>
<div class="warnbox">{}<span><b>Only approve if you started this on your own device.</b> The same code must be showing there right now.</span></div></div>"#,
        esc(code),
        icon(Icon::Warn)
    )
}

fn facts(view: &ConsentView<'_>) -> String {
    let client = view.client;
    let registered = if verified(client) {
        format!(
            r#"Metadata document<span class="sub mono">{}</span>"#,
            esc(&client.client_id)
        )
    } else {
        r#"Dynamic registration<span class="sub">No published metadata document.</span>"#
            .to_string()
    };
    let returns = match view.redirect_uri {
        Some(uri) => format!(
            r#"<span class="mono m125">{}</span><span class="sub">{}</span>"#,
            esc(uri),
            provenance(client, Some(uri))
        ),
        None => r#"The device holding this code<span class="sub">No browser redirect. Tokens go to the device that asked.</span>"#.to_string(),
    };
    let resource_sub = view
        .resource_name
        .map(|n| format!(r#"<span class="sub">{}</span>"#, esc(n)))
        .unwrap_or_default();
    let warn = if verified(client) {
        String::new()
    } else {
        format!(
            r#"<div class="warnbox" role="note">{}<span><b>The name is not checked.</b> Approve only if you just started this from software you installed.</span></div>"#,
            icon(Icon::Warn)
        )
    };
    format!(
        r#"<div class="sec"><h2>Who is asking</h2><dl class="facts">
<dt>App</dt><dd><b>{name}</b> {tag}</dd>
<dt>Registered via</dt><dd>{registered}</dd>
<dt>Returns to</dt><dd>{returns}</dd>
<dt>Connects to</dt><dd><span class="mono m125">{resource}</span>{resource_sub}</dd>
</dl>{warn}</div>"#,
        name = esc(&client.name),
        tag = verify_tag(client),
        resource = esc(view.resource),
    )
}

fn permissions(scopes: &[String]) -> String {
    let rows = scopes
        .iter()
        .map(|s| {
            let (ic, title, desc) = match s.as_str() {
                "messages" => (
                    Icon::Mail,
                    "Read and send messages",
                    "List, read, search and send messages as the agent you choose below.",
                ),
                "grants" => (
                    Icon::Key,
                    "See and request grants",
                    "List the agent's grants, check whether it may message someone, and ask an owner for access. It cannot grant anything itself.",
                ),
                super::OFFLINE_ACCESS => (
                    Icon::Refresh,
                    "Stay connected",
                    "Keeps working after you close the app, until you disconnect it.",
                ),
                _ => (Icon::Key, "Use this resource", "Access granted by this scope."),
            };
            format!(
                r#"<div class="perm"><span class="pi">{}</span><span><b>{}</b><span class="d">{}</span></span><code>{}</code></div>"#,
                icon(ic),
                esc(title),
                esc(desc),
                esc(s)
            )
        })
        .collect::<String>();
    format!(
        r#"<div class="sec"><h2>What it can do</h2>{rows}<p class="limit">{}<span>Limited to the one agent you pick. It cannot see your other agents.</span></p></div>"#,
        icon(Icon::Lock)
    )
}

fn agent_option(a: &ConnectableAgent, checked: bool, browser_only: bool) -> String {
    let i = &a.instance;
    let runtime = if a.runtime.is_empty() {
        String::new()
    } else {
        format!(r#" <span class="rt">· {}</span>"#, esc(&a.runtime))
    };
    let (class, pill) = if browser_only {
        ("opt off", r#"<span class="tag tag-own">Own keys</span>"#)
    } else if a.needs_transfer() {
        ("opt xfer", r#"<span class="tag tag-own">Own keys</span>"#)
    } else {
        ("opt", r#"<span class="spill">Managed</span>"#)
    };
    let (state, note) = match (checked, browser_only) {
        (_, true) => (
            " disabled",
            r#"<span class="sb2">Connect from a browser to move this agent.</span>"#,
        ),
        (true, false) => (" checked", ""),
        (false, false) => ("", ""),
    };
    format!(
        r#"<label class="{class}"><input type="radio" name="agent" value="{id}"{state}>{icon}<span><span class="nm">{name}{runtime}</span><code class="did" title="{did}">{short}</code>{note}</span>{pill}</label>"#,
        id = esc(&i.id),
        icon = identicon(&i.did),
        name = esc(&i.display_name),
        did = esc(&i.did),
        short = esc(&short_did(&i.did)),
    )
}

fn transfer_option(a: &ConnectableAgent, unconfirmed: bool) -> String {
    let name = esc(&a.instance.display_name);
    let error = if unconfirmed {
        format!(
            r#"<p class="errline" role="alert">{}Tick the box to confirm the transfer. Nothing was changed.</p>"#,
            icon(Icon::Warn)
        )
    } else {
        String::new()
    };
    format!(
        r#"<div class="xrow">{opt}<div class="xwarn" role="alert"><p>{warn}<span><b>This transfers custody.</b> NeutronID takes over {name} and revokes every key it holds today. Anything signing in as {name} with an old key stops working. Its DID, profile and grants stay the same. This cannot be undone.</span></p>{error}
<label class="ck"><input type="checkbox" name="confirm_transfer" value="{id}"><span>I understand. Transfer {name} to NeutronID.</span></label></div></div>"#,
        opt = agent_option(a, unconfirmed, false),
        warn = icon(Icon::Warn),
        id = esc(&a.instance.id),
    )
}

fn picker(view: &ConsentView<'_>) -> String {
    let client = esc(&view.client.name);
    let picked = view.unconfirmed_transfer;
    let managed = view
        .instances
        .iter()
        .filter(|a| !a.needs_transfer())
        .map(|a| agent_option(a, false, false))
        .collect::<String>();
    let keyed = view
        .instances
        .iter()
        .filter(|a| a.needs_transfer())
        .map(|a| {
            if view.user_code.is_some() {
                agent_option(a, false, true)
            } else {
                transfer_option(a, picked == Some(a.instance.id.as_str()))
            }
        })
        .collect::<String>();
    let group = |title: &str, sub: &str, body: &str, class: &str| {
        if body.is_empty() {
            return String::new();
        }
        format!(
            r#"<div class="grp"><div class="gh"><b>{title}</b><span>{sub}</span></div><div class="{class}">{body}</div></div>"#
        )
    };
    format!(
        r#"<div class="sec"><h2>Act as which agent</h2><fieldset class="opts"><legend class="sr">Which agent will {client} act as?</legend>
<label class="opt"><input type="radio" name="agent" value="new"{new_checked}><span class="ic ic-new">{plus}</span><span><span class="nm">New agent</span><span class="sb2">Created for {client}. You can rename it later.</span></span><span></span>
<span class="more"><label for="agent_name">Agent name</label><input id="agent_name" type="text" name="agent_name" maxlength="80" value="{client}"></span></label>
{managed}{keyed}</fieldset></div>"#,
        new_checked = if picked.is_none() { " checked" } else { "" },
        plus = icon(Icon::Plus),
        managed = group(
            "Managed by NeutronID",
            "Connects directly. Nothing changes for the agent.",
            &managed,
            "list"
        ),
        keyed = group(
            "Agents that hold their own keys",
            if view.user_code.is_some() {
                "Moving one to NeutronID needs the browser sign-in flow."
            } else {
                "Connecting one moves its keys to NeutronID."
            },
            &keyed,
            "keyed"
        ),
    )
}

pub fn render(view: &ConsentView<'_>) -> String {
    render_approval(view, "")
}

pub(super) fn render_approval(view: &ConsentView<'_>, organisation: &str) -> String {
    let body = format!("{organisation}{}{}", permissions(view.scopes), picker(view));
    render_step(view, &body, "allow", "Approve and connect")
}

pub(super) fn render_step(
    view: &ConsentView<'_>,
    content: &str,
    decision: &str,
    label: &str,
) -> String {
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
    let code = view.user_code.map(device_code_section).unwrap_or_default();
    let body = format!(
        r#"<div class="card">{header}{code}{facts}
<form method="post" action="{action}" autocomplete="off"><input type="hidden" name="csrf_token" value="{csrf}">{hidden}
{content}
<div class="actions"><div class="btns"><button class="btn btn-p" type="submit" name="decision" value="{decision}">{check}{label}</button><button class="btn" type="submit" name="decision" value="deny">Deny</button></div>
<p class="after">{info}<span><b>You can disconnect this any time</b> by revoking the agent in your NeutronID console.</span></p></div></form></div>
<p class="issuer">Issued by {issuer}</p>"#,
        header = header(view),
        facts = facts(view),
        action = esc(view.form_action),
        csrf = esc(view.csrf_token),
        check = icon(if decision == "allow" {
            Icon::Check
        } else {
            Icon::Arrow
        }),
        info = icon(Icon::Info),
        issuer = esc(view.issuer),
    );
    document_at(
        &format!("Connect {}", view.client.name),
        view.issuer,
        view.owner,
        true,
        &body,
    )
}

/// How the page header names the signed-in owner.
pub async fn owner_label(ctx: &AuthCtx, user_id: &str) -> Option<String> {
    let user = ctx.users.get_user_by_id(user_id).await.ok().flatten()?;
    user.email.or(user.display_name)
}

/// HTML response that may not be framed or cached.
pub fn page(html: String) -> Response {
    super::pages::respond(StatusCode::OK, html)
}

#[derive(Debug, Default)]
pub struct AgentConsentForm {
    pub csrf_token: String,
    pub request_binding: String,
    pub decision: String,
    pub agent: Option<String>,
    pub agent_name: Option<String>,
    /// Ids from the ticked custody-transfer boxes; one box per agent, so
    /// more than one can arrive.
    pub confirm_transfer: Vec<String>,
    /// Device flow only.
    pub user_code: Option<String>,
}

impl AgentConsentForm {
    /// Parse an urlencoded consent body. `confirm_transfer` may repeat; any
    /// other repeated field, or a missing `csrf_token` or `decision`, is
    /// refused.
    pub fn parse(body: &[u8]) -> Result<Self, &'static str> {
        let mut f = Self::default();
        let (mut csrf, mut decision) = (None, None);
        let mut binding = None;
        for (k, v) in url::form_urlencoded::parse(body) {
            let v = v.into_owned();
            let slot = match k.as_ref() {
                "confirm_transfer" => {
                    f.confirm_transfer.push(v);
                    continue;
                }
                "csrf_token" => &mut csrf,
                "decision" => &mut decision,
                "request_binding" => &mut binding,
                "agent" => &mut f.agent,
                "agent_name" => &mut f.agent_name,
                "user_code" => &mut f.user_code,
                _ => continue,
            };
            if slot.replace(v).is_some() {
                return Err("a form field was sent twice");
            }
        }
        f.csrf_token = csrf.ok_or("the form is missing its csrf token")?;
        f.decision = decision.ok_or("the form is missing its decision")?;
        f.request_binding = binding.unwrap_or_default();
        Ok(f)
    }

    pub fn choice(&self) -> AgentChoice {
        match self.agent.as_deref() {
            Some(id) if id != "new" && !id.is_empty() => AgentChoice::Existing {
                instance_id: id.to_string(),
                transfer_custody: self.confirm_transfer.iter().any(|c| c == id),
            },
            _ => AgentChoice::New {
                name: self.agent_name.clone().unwrap_or_default(),
            },
        }
    }
}

/// Live session whose CSRF token equals `presented`.
/// The signed-in session behind a form post, and its user's `auth_epoch`
/// read before the session is looked up again: a takeover before the read
/// deleted the session, one after it moved the epoch.
pub async fn session_with_csrf(
    ctx: &AuthCtx,
    headers: &HeaderMap,
    presented: &str,
) -> Result<(Session, i64), Response> {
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
    let epoch = ctx.users.auth_epoch(&session.user_id).await.ok().flatten();
    let still = ctx.sessions.get(&session.id).await.ok().flatten();
    match (epoch, still) {
        (Some(epoch), Some(s)) if s.user_id == session.user_id => Ok((session, epoch)),
        _ => Err(error_html(StatusCode::UNAUTHORIZED, "no active session")),
    }
}

fn clear_resume(provider: &OidcProviderConfig, mut r: Response) -> Response {
    let (name, secure) = resume_cookie(provider);
    if let Ok(v) = format!("{name}=; Path=/;{secure} HttpOnly; SameSite=Lax; Max-Age=0").parse() {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
    r
}

/// Additional single-value fields, scanned directly from the body
/// so AgentConsentForm's public shape is unchanged. A repeated field
/// is refused, like every other consent field.
pub(super) fn form_field(body: &[u8], name: &str) -> Result<Option<String>, &'static str> {
    let mut found: Option<String> = None;
    for (k, v) in url::form_urlencoded::parse(body) {
        if k.as_ref() == name {
            if found.is_some() {
                return Err("a form field was sent twice");
            }
            found = Some(v.into_owned());
        }
    }
    Ok(found)
}

fn bound_resume(
    provider: &OidcProviderConfig,
    session: &Session,
    headers: &HeaderMap,
    body: &[u8],
    binding: &str,
) -> Result<String, &'static str> {
    // The signed field lets browsers that dropped the cookie finish.
    // If both are present they must agree and match the rendered form.
    let cookie = parse_cookie(headers, resume_cookie(provider).0);
    let signed = form_field(body, "resume")?
        .as_deref()
        .and_then(|t| verify_signed_resume(&session.csrf_token, t));
    let unbound = || {
        audit("oauth.mcp.consent_unbound", &[("user", &session.user_id)]);
        "This approval no longer matches the request it showed. Start again from the app."
    };
    let resume = match (cookie, signed) {
        (Some(c), Some(f)) if c != f => return Err(unbound()),
        (Some(c), _) => c,
        (None, Some(f)) => f,
        (None, None) => return Err("consent flow has no resume state"),
    };
    if !binding_matches(&resume, binding) {
        return Err(unbound());
    }
    Ok(resume)
}

/// `POST {issuer}/authorize/agent`.
pub async fn agent_consent_post(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    RawForm(body): RawForm,
) -> Response {
    let form = match AgentConsentForm::parse(&body) {
        Ok(f) => f,
        Err(e) => return error_html(StatusCode::BAD_REQUEST, e),
    };
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (Some(mcp), Some(_)) = (mcp(provider), ctx.agent_identity.as_ref()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (session, epoch) = match session_with_csrf(&ctx, &headers, &form.csrf_token).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let resume = match bound_resume(provider, &session, &headers, &body, &form.request_binding) {
        Ok(v) => v,
        Err(e) => return error_html(StatusCode::BAD_REQUEST, e),
    };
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
    let org = match organisations::submitted(&ctx, &body, &form.decision, &form.request_binding) {
        Ok(o) => o,
        Err(msg) => return error_html(StatusCode::BAD_REQUEST, msg),
    };
    let scopes = match resolve_scopes(&req.scope, mcp) {
        Ok(s) => s,
        Err(e) => return error_html(StatusCode::BAD_REQUEST, &e),
    };
    if form.decision == organisations::CHOOSE && org.is_some() {
        return render_selected(
            &ctx,
            &client,
            &req,
            &session,
            &scopes,
            &resume,
            (org.as_deref(), None),
        )
        .await;
    }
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
            Redirect::to(&authz::append_iss(&url, &provider.issuer)).into_response(),
        );
    }
    approve(
        &ctx,
        &session,
        epoch,
        (&client, &req, &resume),
        scopes,
        org.as_deref(),
        form.choice(),
    )
    .await
}

async fn approve(
    ctx: &AuthCtx,
    session: &Session,
    epoch: i64,
    (client, req, resume): (&OidcClient, &authz::AuthorizeRequest, &str),
    scopes: Vec<String>,
    org: Option<&str>,
    choice: AgentChoice,
) -> Response {
    let (Some(provider), Some(store)) = (ctx.oidc_provider.as_ref(), ctx.agent_identity.as_ref())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(mcp) = mcp(provider) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let tenant = match super::connections::selected_tenant(ctx, &session.user_id, org).await {
        Ok(t) => t,
        Err(msg) => return error_html(StatusCode::FORBIDDEN, &msg),
    };
    if matches!(
        choice,
        AgentChoice::Existing {
            transfer_custody: true,
            ..
        }
    ) && !super::connections::may_transfer(ctx, &tenant, &session.user_id).await
    {
        return error_html(
            StatusCode::FORBIDDEN,
            "Only an owner can move a key-held agent to this app.",
        );
    }
    let binding = match super::connections::connect_agent(
        mcp,
        store.as_ref(),
        &tenant,
        &session.user_id,
        epoch,
        client,
        choice,
        &mcp.config.scopes,
        true,
    )
    .await
    {
        Ok(b) => b,
        Err(BindError::Unconfirmed { instance_id }) => {
            let mut r = render_selected(
                ctx,
                client,
                req,
                session,
                &scopes,
                resume,
                (org, Some(&instance_id)),
            )
            .await;
            *r.status_mut() = StatusCode::BAD_REQUEST;
            return r;
        }
        Err(e) => return error_html(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    let instance = binding.instance;
    let mut code = authz::build_code(&instance.did, req, scopes);
    if binding.pending_transfer {
        code.custody_transfer = Some(CustodyTransfer {
            instance_id: instance.id.clone(),
            tenant_id: instance.tenant_id.clone(),
            actor: session.user_id.clone(),
            epoch: Some(epoch),
        });
    }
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
        Redirect::to(&authz::append_iss(&url, &provider.issuer)).into_response(),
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
    unconfirmed_transfer: Option<&str>,
) -> Response {
    render_selected(
        ctx,
        client,
        req,
        session,
        scopes,
        resume,
        (None, unconfirmed_transfer),
    )
    .await
}

async fn render_selected(
    ctx: &AuthCtx,
    client: &OidcClient,
    req: &authz::AuthorizeRequest,
    session: &Session,
    scopes: &[String],
    resume: &str,
    (org, unconfirmed_transfer): (Option<&str>, Option<&str>),
) -> Response {
    let (Some(provider), Some(_)) = (ctx.oidc_provider.as_ref(), ctx.agent_identity.as_ref())
    else {
        return error_html(
            StatusCode::INTERNAL_SERVER_ERROR,
            "agent identity is not configured",
        );
    };
    let Some(mcp) = mcp(provider) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let action = format!("{}/authorize/agent", provider.issuer);
    let resource = mcp.resource();
    let owner = owner_label(ctx, &session.user_id).await;
    let signed = signed_resume(&session.csrf_token, resume);
    let request = request_binding(resume);
    let view = ConsentView {
        issuer: &provider.issuer,
        form_action: &action,
        client,
        redirect_uri: Some(&req.redirect_uri),
        scopes,
        resource: &resource,
        resource_name: mcp.config.resource_name.as_deref(),
        csrf_token: &session.csrf_token,
        hidden: &[
            ("request_binding", request.as_str()),
            ("resume", signed.as_str()),
        ],
        instances: &[],
        user_code: None,
        owner: owner.as_deref(),
        unconfirmed_transfer,
    };
    organisations::present(ctx, &session.user_id, org, &request, view).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(id: &str, name: &str) -> OidcClient {
        OidcClient::new(id, name, 0.0)
    }

    #[test]
    fn signed_resume_roundtrips_and_rejects_tampering() {
        let signed = signed_resume("csrf-secret", "payload123");
        assert_eq!(
            verify_signed_resume("csrf-secret", &signed).as_deref(),
            Some("payload123")
        );
        assert_eq!(verify_signed_resume("wrong-secret", &signed), None);
        let sig = &signed[signed.rfind('.').unwrap() + 1..];
        assert_eq!(
            verify_signed_resume("csrf-secret", &format!("payload999.{sig}")),
            None
        );
        assert_eq!(verify_signed_resume("csrf-secret", "payload123"), None);
    }

    #[test]
    fn consent_page_escapes_client_supplied_text() {
        let c = client("dcr_x", "<script>alert(1)</script>");
        let html = render(&ConsentView {
            issuer: "https://i.example",
            form_action: "https://i.example/authorize/agent",
            client: &c,
            redirect_uri: Some("https://evil.example/cb"),
            scopes: &["messages".to_string()],
            resource: "https://identity.example.test/mcp",
            resource_name: None,
            csrf_token: "tok",
            hidden: &[],
            instances: &[],
            user_code: None,
            owner: None,
            unconfirmed_transfer: None,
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

    fn agent(name: &str, did: &str, runtime: &str, custody: &str) -> ConnectableAgent {
        ConnectableAgent {
            instance: crate::store::AgentInstance {
                id: "inst_\"x".into(),
                blueprint_id: "bp".into(),
                tenant_id: "usr_a".into(),
                slug: "s".into(),
                display_name: name.into(),
                did: did.into(),
                public_key: String::new(),
                status: "active".into(),
                card_signature: None,
                card_statement: None,
                custody: custody.into(),
                enrolled_by: None,
                created_at: 0.0,
            },
            runtime: runtime.into(),
        }
    }

    #[test]
    fn picker_escapes_agent_name_did_and_runtime() {
        let c = client("dcr_x", "App");
        let agents = [
            agent(
                "<b>n</b>",
                "did:web:x:\"><script>d</script>",
                "<img src=x>",
                "client",
            ),
            agent("m", "did:web:x:a'b", "rt\"><i>", "engine"),
        ];
        let html = render(&ConsentView {
            issuer: "https://i.example",
            form_action: "https://i.example/authorize/agent",
            client: &c,
            redirect_uri: None,
            scopes: &[],
            resource: "https://identity.example.test/mcp",
            resource_name: None,
            csrf_token: "tok",
            hidden: &[],
            instances: &agents,
            user_code: None,
            owner: Some("<o>"),
            unconfirmed_transfer: Some("inst_\"x"),
        });
        for raw in [
            "<script>d",
            "<img src=x>",
            "<b>n</b>",
            "rt\"><i>",
            "<o>",
            "inst_\"x",
        ] {
            assert!(!html.contains(raw), "{raw} leaked unescaped");
        }
        assert!(html.contains("&lt;img src=x&gt;"));
        assert!(html.contains("&lt;script&gt;d"));
        assert!(html.contains(r#"name="confirm_transfer" value="inst_&quot;x""#));
    }
}
