//! Consent for browser clients, with or without an organisation picker.
//! The provider signs the resume token and validates the decision on POST.

use askama::Template;
use axum::http::StatusCode;
use axum::response::Response;

use super::handlers::html_escape_simple as esc;
use super::mcp::pages::{Icon, consent_document, icon, respond};

/// Keep the public Askama template and the HTTP handler on the same renderer.
/// Only the complete document, with all interpolated data escaped, is trusted.
#[derive(Template)]
#[template(source = "{{ self.render_html()|safe }}", ext = "html")]
pub struct ConsentPage<'a> {
    pub client_name: &'a str,
    pub issuer: &'a str,
    pub scopes: &'a [String],
    pub csrf_token: &'a str,
    pub resume_token: &'a str,
}

impl ConsentPage<'_> {
    /// Render a standalone sign-in request without a signed-in account label.
    pub fn render_html(&self) -> String {
        self.document(None, None, None)
    }

    pub(super) fn response(
        &self,
        owner: Option<&str>,
        picker: Option<&str>,
        service: Option<&str>,
    ) -> Response {
        respond(StatusCode::OK, self.document(owner, picker, service))
    }

    // Only the provider's organisation picker supplies markup. Everything else is text.
    fn document(&self, owner: Option<&str>, picker: Option<&str>, service: Option<&str>) -> String {
        let title = format!("Sign in to {}", self.client_name);
        let scope_rows = self
            .scopes
            .iter()
            .map(|s| permission(s))
            .collect::<String>();
        let privacy = if picker.is_some() {
            format!(
                r#"<p class="limit">{}<span>{} does not receive your other Orgs, or that you have them.</span></p>"#,
                icon(Icon::Lock),
                esc(self.client_name)
            )
        } else {
            String::new()
        };
        let subscription = service
            .map(|slug| {
                format!(
                    r#"<p class="warnbox">{}<span>If your organisation is not subscribed to <bdi>{}</bdi> yet, choosing Allow also subscribes it. Only members with permission to add services can do this.</span></p>"#,
                    icon(Icon::Info),
                    esc(slug)
                )
            })
            .unwrap_or_default();
        let body = format!(
            r#"<div class="card consent"><div class="sec"><h1 class="md">{title}</h1>
<p class="lede">Review the access this app is requesting before you continue.</p></div>
<form method="post" action="{issuer}/authorize/consent" autocomplete="off">
<input type="hidden" name="csrf_token" value="{csrf}">
<input type="hidden" name="resume_token" value="{resume}">
{picker}
<div class="sec"><h2>Requested access</h2><ul class="requests">{scope_rows}</ul>{privacy}{subscription}</div>
<div class="actions"><div class="btns">
<button class="btn" type="submit" name="decision" value="deny">Deny</button>
<button class="btn btn-p" type="submit" name="decision" value="allow">{check}Allow</button>
</div></div></form></div>
<p class="issuer">Issued by <bdi>{issuer}</bdi></p>"#,
            title = esc(&title),
            issuer = esc(self.issuer),
            csrf = esc(self.csrf_token),
            resume = esc(self.resume_token),
            picker = picker.unwrap_or_default(),
            check = icon(Icon::Check),
        );
        consent_document(&title, self.issuer, owner, &body)
    }
}

fn permission(scope: &str) -> String {
    let (symbol, title, detail) = match scope {
        "openid" => (
            Icon::Key,
            "Sign you in",
            "Recognise your account by its unique identifier.",
        ),
        "email" => (
            Icon::Mail,
            "Email address",
            "See your email address and whether it is verified.",
        ),
        "profile" => (Icon::Info, "Display name", "See the name on your profile."),
        "org" => (
            Icon::Shield,
            "Selected organisation",
            "See its name and IDs, your role and your decentralised identifier (DID).",
        ),
        "offline_access" => (
            Icon::Refresh,
            "Stay connected",
            "Keep access when you are away from the app.",
        ),
        "messages" => (
            Icon::Mail,
            "Messaging",
            "Read and send messages where permitted.",
        ),
        _ => (
            Icon::Key,
            "Additional permission",
            "Check with the app if you are unsure what this allows.",
        ),
    };
    format!(
        r#"<li class="perm"><span class="pi">{}</span><span><b>{title}</b><span class="d">{detail}</span></span><code>{}</code></li>"#,
        icon(symbol),
        esc(scope)
    )
}

/// Parsed consent form submission.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct ConsentSubmission {
    pub csrf_token: String,
    pub resume_token: String,
    pub decision: String,
}

impl ConsentSubmission {
    pub fn allowed(&self) -> bool {
        self.decision == "allow"
    }
}

/// Whether the requested `scopes` are a subset of the previously-granted
/// `granted_scopes`. Used to skip the consent screen when the user has
/// already granted the same (or wider) scopes for this client.
pub fn scopes_already_granted(requested: &[String], granted: &[String]) -> bool {
    requested.iter().all(|s| granted.iter().any(|g| g == s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_renders_html_with_scopes() {
        let scopes = vec!["openid".to_string(), "email".to_string()];
        let page = ConsentPage {
            client_name: "Test App",
            issuer: "https://idp.example.com",
            scopes: &scopes,
            csrf_token: "csrf_xyz",
            resume_token: "resume_abc",
        };
        let html = page.render_html();
        assert!(html.contains("Test App"));
        assert!(html.contains("openid"));
        assert!(html.contains("email"));
        assert!(html.contains("csrf_xyz"));
        assert!(html.contains("resume_abc"));
        assert!(html.contains("action=\"https://idp.example.com/authorize/consent\""));
    }

    #[test]
    fn browser_consent_explains_only_requested_access_and_escapes_unknown_values() {
        let scopes = ["openid".into(), "profile".into(), "reports:<read>".into()];
        let page = ConsentPage {
            client_name: "Example <App>",
            issuer: "https://idp.example.com/auth",
            scopes: &scopes,
            csrf_token: "a&b",
            resume_token: "c\"d",
        };
        let html = page.render().unwrap();
        assert_eq!(html, page.render_html());
        assert!(html.contains("Sign in to Example &lt;App&gt;"));
        assert!(html.contains("Display name"));
        assert!(!html.contains("Email address"));
        assert!(html.contains("<code>reports:&lt;read&gt;</code>"));
        assert!(!html.contains("<read>"));
        assert!(html.contains(r#"action="https://idp.example.com/auth/authorize/consent""#));
        assert!(html.contains(r#"name="csrf_token" value="a&amp;b""#));
        assert!(html.contains(r#"name="resume_token" value="c&quot;d""#));
        for choice in ["allow", "deny"] {
            assert!(html.contains(&format!(r#"name="decision" value="{choice}""#)));
        }
        assert!(!html.contains("<script"));
        assert!(html.contains(r#"name="viewport""#));
    }

    #[test]
    fn submission_decision_predicate() {
        let allow = ConsentSubmission {
            csrf_token: "x".into(),
            resume_token: "y".into(),
            decision: "allow".into(),
        };
        let deny = ConsentSubmission {
            csrf_token: "x".into(),
            resume_token: "y".into(),
            decision: "deny".into(),
        };
        assert!(allow.allowed());
        assert!(!deny.allowed());
    }

    #[test]
    fn scope_subset_check_handles_subset_and_super() {
        let granted = vec![
            "openid".to_string(),
            "email".to_string(),
            "profile".to_string(),
        ];
        assert!(scopes_already_granted(
            &["openid".to_string(), "email".to_string()],
            &granted
        ));
        assert!(scopes_already_granted(&["openid".to_string()], &granted));
        // Requested wider than granted → not already granted.
        assert!(!scopes_already_granted(
            &["openid".to_string(), "groups".to_string()],
            &granted
        ));
    }
}
