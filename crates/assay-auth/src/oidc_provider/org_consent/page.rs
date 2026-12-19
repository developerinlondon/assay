//! The Org picker at consent, as HTML in the shared page style or as
//! JSON for a client-rendered screen.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde_json::json;

use super::OrgChoice;
use crate::oidc_provider::handlers::html_escape_simple as esc;
use crate::oidc_provider::mcp::pages::{
    Icon, Tone, document_at, icon, identicon, respond, short_did, status_card,
};

pub(super) struct View<'a> {
    pub client_id: &'a str,
    pub client_name: &'a str,
    pub form_action: String,
    pub issuer: &'a str,
    pub scopes: &'a [String],
    pub orgs: &'a [OrgChoice],
    pub default_org: Option<&'a str>,
    pub csrf_token: &'a str,
    pub resume_token: &'a str,
    pub owner: Option<&'a str>,
}

pub(super) fn json(v: &View<'_>) -> Response {
    let mut body = json!({
        "client": { "id": v.client_id, "name": v.client_name },
        "scopes": v.scopes,
        "orgs": v.orgs,
        "default_org": v.default_org,
        "csrf_token": v.csrf_token,
        "resume_token": v.resume_token,
        "form_action": v.form_action,
    });
    if v.orgs.is_empty() {
        body["error"] = json!("no_orgs");
        return (StatusCode::FORBIDDEN, Json(body)).into_response();
    }
    Json(body).into_response()
}

fn hidden(v: &View<'_>) -> String {
    format!(
        r#"<input type="hidden" name="csrf_token" value="{}"><input type="hidden" name="resume_token" value="{}">"#,
        esc(v.csrf_token),
        esc(v.resume_token)
    )
}

fn option(o: &OrgChoice, checked: bool) -> String {
    format!(
        r#"<label class="opt"><input type="radio" name="org" value="{id}"{state}>{pic}<span><span class="nm">{name}</span><code class="did" title="{did}">{short}</code></span><span class="spill">{role}</span></label>"#,
        id = esc(&o.id),
        state = if checked { " checked" } else { "" },
        pic = identicon(&o.did),
        name = esc(&o.name),
        did = esc(&o.did),
        short = esc(&short_did(&o.did)),
        role = esc(&role_label(&o.role)),
    )
}

fn role_label(role: &str) -> String {
    let mut c = role.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

fn no_orgs(v: &View<'_>) -> Response {
    let actions = format!(
        r#"<form method="post" action="{action}">{hidden}<button class="btn" type="submit" name="decision" value="deny">Back to {client}</button></form>"#,
        action = esc(&v.form_action),
        hidden = hidden(v),
        client = esc(v.client_name),
    );
    let card = status_card(
        Tone::Red,
        Icon::Warn,
        "No Org to sign in as",
        &format!(
            "{} signs you in as one of your Orgs, and you are not a member of any. Create an Org or ask to join one, then try again.",
            v.client_name
        ),
        None,
        &actions,
    );
    respond(
        StatusCode::FORBIDDEN,
        document_at(
            &format!("Sign in to {}", v.client_name),
            v.issuer,
            v.owner,
            false,
            &card,
        ),
    )
}

pub(super) fn html(v: &View<'_>) -> Response {
    if v.orgs.is_empty() {
        return no_orgs(v);
    }
    let client = esc(v.client_name);
    let options = v
        .orgs
        .iter()
        .map(|o| option(o, v.default_org == Some(o.id.as_str())))
        .collect::<String>();
    let heading = if v.orgs.len() == 1 {
        "Signing in as"
    } else {
        "Sign in as"
    };
    let scopes = v
        .scopes
        .iter()
        .map(|s| format!("<code>{}</code>", esc(s)))
        .collect::<Vec<_>>()
        .join(" ");
    let body = format!(
        r#"<div class="card"><div class="sec"><h1 class="md">Sign in to {client}</h1><p class="lede">{client} wants to know which of your Orgs you are signing in as.</p></div>
<form method="post" action="{action}" autocomplete="off">{hidden}
<div class="sec"><h2>{heading}</h2><fieldset class="opts"><legend class="sr">Which Org will you sign in to {client} as?</legend><div class="list">{options}</div></fieldset></div>
<div class="sec"><h2>{client} will receive</h2><dl class="facts">
<dt>Org</dt><dd>The one you pick: its name and DID</dd>
<dt>You</dt><dd>Your DID</dd>
<dt>Role</dt><dd>Your role in that Org</dd>
<dt>Scopes</dt><dd>{scopes}</dd>
</dl><p class="limit">{lock}<span>{client} does not receive your other Orgs, or that you have them.</span></p></div>
<div class="actions"><div class="btns"><button class="btn btn-p" type="submit" name="decision" value="allow">{check}Allow</button><button class="btn" type="submit" name="decision" value="deny">Deny</button></div></div></form></div>
<p class="issuer">Issued by {issuer}</p>"#,
        action = esc(&v.form_action),
        hidden = hidden(v),
        lock = icon(Icon::Lock),
        check = icon(Icon::Check),
        issuer = esc(v.issuer),
    );
    respond(
        StatusCode::OK,
        document_at(
            &format!("Sign in to {}", v.client_name),
            v.issuer,
            v.owner,
            true,
            &body,
        ),
    )
}
