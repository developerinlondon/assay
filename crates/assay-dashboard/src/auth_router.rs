//! Auth-console asset router (`/auth/...`).
//!
//! Serves the SPA shell + JS components that talk to the engine's
//! `/auth/admin/*` and `/auth/admin/oidc/*` HTTP endpoints, plus the
//! `/auth/login` browser landing for OIDC authorization-code redirects.
//!
//! Stateless on purpose — every asset is baked in via `include_str!`
//! and the index template substitution reuses the workflow dashboard's
//! whitelabel knobs.

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;

use crate::assets::{
    AUTH_API_JS, AUTH_APP_JS, AUTH_AUDIT_JS, AUTH_ICONS_SVG, AUTH_INDEX_HTML, AUTH_KEYS_JS,
    AUTH_LANDING_HTML, AUTH_LOGIN_CSS, AUTH_LOGIN_HTML, AUTH_LOGIN_JS, AUTH_OIDC_CLIENTS_JS,
    AUTH_OIDC_UPSTREAM_JS, AUTH_RECOVERY_HTML, AUTH_RECOVERY_JS, AUTH_SESSIONS_JS,
    AUTH_SIGNUP_HTML, AUTH_SIGNUP_JS, AUTH_STYLE_CSS, AUTH_USERS_JS, AUTH_WEBAUTHN_JS,
    AUTH_ZANZIBAR_JS, FAVICON_SVG,
};

/// Build the auth-console asset router. Stateless `Router<()>` ready
/// to merge into the engine's composed router.
///
/// All assets serve with `Cache-Control: no-cache` so a redeploy
/// invalidates client cache without manual busting (matches the
/// workflow dashboard's `router::NO_CACHE`).
pub fn router() -> Router<()> {
    console_router().merge(public_router())
}

/// Operator-only auth console assets. Public deployments can omit this
/// router while retaining browser sign-in and recovery.
pub fn console_router() -> Router<()> {
    Router::new()
        .route("/auth/console", get(index))
        .route("/auth/console/", get(index))
        .route("/auth/style.css", get(style_css))
        .route("/auth/app.js", get(app_js))
        .route("/auth/components/api.js", get(api_js))
        .route("/auth/components/users.js", get(users_js))
        .route("/auth/components/sessions.js", get(sessions_js))
        .route("/auth/components/oidc_clients.js", get(oidc_clients_js))
        .route("/auth/components/oidc_upstream.js", get(oidc_upstream_js))
        .route("/auth/components/zanzibar.js", get(zanzibar_js))
        .route("/auth/components/keys.js", get(keys_js))
        .route("/auth/components/audit.js", get(audit_js))
}

/// Browser-facing authentication assets. This excludes every operator
/// console route and is safe to mount on a public auth origin.
pub fn public_router() -> Router<()> {
    public_router_at("/auth")
}

/// [`public_router`] for an engine whose OIDC spec endpoints are mounted
/// at `oidc_mount` (`""` is the host root) rather than `/auth`.
pub fn public_router_at(oidc_mount: &str) -> Router<()> {
    let login_js_body = AUTH_LOGIN_JS.replace("__OIDC_MOUNT__", oidc_mount);
    Router::new()
        .route("/auth/landing", get(landing_index))
        .route("/auth/login", get(login_index))
        .route("/auth/login/", get(login_index))
        .route(
            "/auth/login.js",
            get(move || async move { asset("application/javascript", login_js_body) }),
        )
        .route("/auth/login.css", get(login_css))
        .route("/auth/signup", get(signup_index))
        .route("/auth/signup/", get(signup_index))
        .route("/auth/signup.js", get(signup_js))
        .route("/auth/webauthn.js", get(webauthn_js))
        .route("/auth/recovery", get(recovery_index))
        .route("/auth/recovery/", get(recovery_index))
        .route("/auth/recovery.js", get(recovery_js))
        .route("/auth/icons.svg", get(icons_svg))
        .route("/auth/favicon.svg", get(favicon))
}

const NO_CACHE: &str = "no-cache, no-store, must-revalidate";

fn asset<B: IntoResponse>(content_type: &'static str, body: B) -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, NO_CACHE),
        ],
        body,
    )
}

async fn index() -> impl IntoResponse {
    // Substitute the same template tokens the workflow router fills.
    // Page title / footer use the unified "Assay Engine — Auth"
    // wording so operators reading the tab title can tell the three
    // consoles apart at a glance.
    let body = {
        let asset_version = env!("CARGO_PKG_VERSION");
        crate::whitelabel::render_index(
            AUTH_INDEX_HTML,
            asset_version,
            &crate::whitelabel::WHITELABEL,
        )
        .replace("Assay Workflow Dashboard", "Assay Engine — Auth")
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, NO_CACHE),
        ],
        body,
    )
}

async fn style_css() -> impl IntoResponse {
    asset("text/css", AUTH_STYLE_CSS)
}
async fn app_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_APP_JS)
}
async fn api_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_API_JS)
}
async fn users_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_USERS_JS)
}
async fn sessions_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_SESSIONS_JS)
}
async fn oidc_clients_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_OIDC_CLIENTS_JS)
}
async fn oidc_upstream_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_OIDC_UPSTREAM_JS)
}
async fn zanzibar_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_ZANZIBAR_JS)
}
async fn keys_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_KEYS_JS)
}
async fn audit_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_AUDIT_JS)
}
async fn favicon() -> impl IntoResponse {
    asset("image/svg+xml", FAVICON_SVG)
}

async fn icons_svg() -> impl IntoResponse {
    asset("image/svg+xml", AUTH_ICONS_SVG)
}

async fn landing_index() -> impl IntoResponse {
    let body = crate::whitelabel::render_index(
        AUTH_LANDING_HTML,
        env!("CARGO_PKG_VERSION"),
        &crate::whitelabel::WHITELABEL,
    );
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, NO_CACHE),
        ],
        body,
    )
}

const GENERIC_SIGN_IN_ERROR: &str =
    "Sign-in did not complete. Try again, or ask the operator of this service for help.";

fn sign_in_error_message(code: &str) -> &'static str {
    match code {
        "invite_required" => {
            "This account needs an invite before it can sign in with this provider. \
             Ask the person who invited you for an invite link."
        }
        "invite_invalid" => "That invite code is not valid.",
        "invite_used" => "That invite code has already been used.",
        "invite_expired" => "That invite code has expired. Ask for a new one.",
        "invite_revoked" => "That invite code was revoked. Ask for a new one.",
        _ => GENERIC_SIGN_IN_ERROR,
    }
}

/// The banner for an upstream sign-in that ended in an error. Only fixed
/// messages and a hex reference are ever written, so nothing from the
/// query string is reflected.
fn login_notice(query: &std::collections::HashMap<String, String>) -> String {
    let Some(code) = query.get("error") else {
        return String::new();
    };
    let reference = query
        .get("error_reference")
        .filter(|r| (1..=16).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_hexdigit()));
    let reference = reference
        .map(|r| format!(" Reference: <code>{r}</code>"))
        .unwrap_or_default();
    format!(
        r#"<p class="login-status login-status-error" id="sign-in-notice" role="alert">{}{reference}</p>"#,
        sign_in_error_message(code)
    )
}

/// A post-sign-in destination that stays on this site, returned as a
/// root-relative `path?query#fragment`. Accepts a root-relative path, or an
/// absolute URL whose authority is the request's own `Host` (the origin is
/// then dropped). The path must be already normalized: no empty or dot
/// segments and no encoded dots, slashes or backslashes, because a browser
/// collapses those and a result starting with `//` leaves the site.
/// Anything else yields `None`, so it can never become an open redirect.
fn same_site_return_to(raw: &str, host: Option<&str>) -> Option<String> {
    if raw.is_empty() || raw.len() > 2048 || raw.chars().any(|c| c.is_control() || c == '\\') {
        return None;
    }
    let local = match raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
    {
        Some(rest) => {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let (authority, tail) = rest.split_at(end);
            if authority.contains('@') || !authority.eq_ignore_ascii_case(host?) {
                return None;
            }
            if tail.is_empty() || !tail.starts_with('/') {
                format!("/{tail}")
            } else {
                tail.to_string()
            }
        }
        None => raw.to_string(),
    };
    if !local.starts_with('/') {
        return None;
    }
    let path = &local[..local.find(['?', '#']).unwrap_or(local.len())];
    let lower = path.to_ascii_lowercase();
    let segments: Vec<&str> = path[1..].split('/').collect();
    let last = segments.len() - 1;
    let bad_segment = segments
        .iter()
        .enumerate()
        .any(|(i, seg)| *seg == "." || *seg == ".." || (seg.is_empty() && i != last));
    let encoded = ["%2e", "%2f", "%5c"].iter().any(|e| lower.contains(e));
    if bad_segment || encoded {
        return None;
    }
    Some(local)
}

fn return_to_param(
    query: &std::collections::HashMap<String, String>,
    headers: &HeaderMap,
) -> Option<String> {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    query
        .get("return_to")
        .and_then(|raw| same_site_return_to(raw, host))
}

fn url_encode(raw: &str) -> String {
    raw.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn html_attr(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn signup_link(return_to: Option<&str>) -> String {
    let href = match return_to {
        Some(r) => format!("/auth/signup?return_to={}", url_encode(r)),
        None => "/auth/signup".to_string(),
    };
    format!(
        r#"<p class="login-subtitle" id="signup-prompt">New to NeutronID? You'll need an invite code from an existing member. <a class="login-link" id="signup-link" href="{}">Create an account</a></p>"#,
        html_attr(&href)
    )
}

async fn login_index(
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> impl IntoResponse {
    let query = query.map(|q| q.0).unwrap_or_default();
    let signup_link = signup_link(return_to_param(&query, &headers).as_deref());
    // The title token is literal in the template; only the sign-in notice
    // is substituted after rendering.
    let body = {
        let asset_version = env!("CARGO_PKG_VERSION");
        crate::whitelabel::render_index(
            AUTH_LOGIN_HTML,
            asset_version,
            &crate::whitelabel::WHITELABEL,
        )
        .replace("__LOGIN_NOTICE__", &login_notice(&query))
        .replace("__SIGNUP_LINK__", &signup_link)
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, NO_CACHE),
        ],
        body,
    )
}

async fn login_css() -> impl IntoResponse {
    asset("text/css", AUTH_LOGIN_CSS)
}

async fn signup_index(
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> impl IntoResponse {
    let query = query.map(|q| q.0).unwrap_or_default();
    let return_to = return_to_param(&query, &headers).unwrap_or_default();
    let body = {
        let asset_version = env!("CARGO_PKG_VERSION");
        crate::whitelabel::render_index(
            AUTH_SIGNUP_HTML,
            asset_version,
            &crate::whitelabel::WHITELABEL,
        )
        .replace("__SIGNUP_RETURN_TO__", &html_attr(&return_to))
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, NO_CACHE),
        ],
        body,
    )
}

async fn signup_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_SIGNUP_JS)
}

async fn webauthn_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_WEBAUTHN_JS)
}

async fn recovery_index() -> impl IntoResponse {
    let body = crate::whitelabel::render_index(
        AUTH_RECOVERY_HTML,
        env!("CARGO_PKG_VERSION"),
        &crate::whitelabel::WHITELABEL,
    );
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, NO_CACHE),
        ],
        body,
    )
}

async fn recovery_js() -> impl IntoResponse {
    asset("application/javascript", AUTH_RECOVERY_JS)
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use crate::assets::{
        AUTH_LANDING_HTML, AUTH_LOGIN_CSS, AUTH_LOGIN_HTML, AUTH_LOGIN_JS, AUTH_RECOVERY_HTML,
        AUTH_RECOVERY_JS,
    };

    use super::public_router;

    #[test]
    fn public_landing_exposes_only_account_entry_points() {
        assert!(AUTH_LANDING_HTML.contains("Assay Auth"));
        assert!(AUTH_LANDING_HTML.contains("href=\"/auth/login\""));
        assert!(AUTH_LANDING_HTML.contains("href=\"/auth/recovery\""));
        assert!(!AUTH_LANDING_HTML.contains("/workflow/"));
        assert!(!AUTH_LANDING_HTML.contains("admin_api_keys"));
    }

    async fn login_page(query: &str) -> String {
        let reply = public_router()
            .oneshot(
                Request::get(format!("/auth/login{query}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        let body = to_bytes(reply.into_body(), 256 * 1024).await.unwrap();
        String::from_utf8_lossy(&body).into_owned()
    }

    async fn get_page(path: &str, host: &str) -> String {
        let reply = public_router()
            .oneshot(
                Request::get(path)
                    .header("host", host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reply.status(), StatusCode::OK);
        let body = to_bytes(reply.into_body(), 256 * 1024).await.unwrap();
        String::from_utf8_lossy(&body).into_owned()
    }

    const DEVICE_LOCAL: &str = "/auth/device?user_code=ABCD-EFGH";
    const DEVICE_LOCAL_ENC: &str = "%2Fauth%2Fdevice%3Fuser_code%3DABCD-EFGH";
    const DEVICE_BACK_ENC: &str =
        "https%3A%2F%2Fauth.neutronid.ai%2Fauth%2Fdevice%3Fuser_code%3DABCD-EFGH";

    #[tokio::test]
    async fn login_page_create_account_link_keeps_return_to() {
        let page = get_page(
            &format!("/auth/login?return_to={DEVICE_BACK_ENC}"),
            "auth.neutronid.ai",
        )
        .await;
        assert!(
            page.contains(
                "New to NeutronID? You'll need an invite code from an existing member. <a class=\"login-link\" id=\"signup-link\""
            ),
            "{page}"
        );
        assert!(
            page.contains(&format!(
                r#"href="/auth/signup?return_to={DEVICE_LOCAL_ENC}""#
            )),
            "{page}"
        );
        assert!(!page.contains("__SIGNUP_LINK__"));
        let bare = get_page("/auth/login", "auth.neutronid.ai").await;
        assert!(bare.contains(r#"href="/auth/signup""#), "{bare}");
    }

    #[tokio::test]
    async fn signup_page_carries_only_a_same_site_return_to() {
        let ok = get_page(
            &format!("/auth/signup?return_to={DEVICE_BACK_ENC}"),
            "auth.neutronid.ai",
        )
        .await;
        assert!(
            ok.contains(&format!(r#"data-return-to="{DEVICE_LOCAL}""#)),
            "{ok}"
        );
        assert!(ok.contains("Create your NeutronID account"));
        assert!(ok.contains("Org name"));
        assert!(
            ok.contains("NeutronID is invite-only. Ask an existing member for an invite code.")
        );
        assert!(!ok.contains("Workspace name") && !ok.contains("tenant"));
        for evil in [
            "https%3A%2F%2Fevil.example%2Fx",
            "%2F%2Fevil.example%2Fx",
            "https%3A%2F%2Fauth.neutronid.ai.evil.example%2Fx",
            "https%3A%2F%2Fauth.neutronid.ai%40evil.example%2Fx",
            "javascript%3Aalert(1)",
            "%2F%5Cevil.example",
            "%2F.%2F%2Fevil.example%2Fx",
            "%2F%2e%2F%2Fevil.example%2Fx",
            "%2Fx%2F..%2F%2Fevil.example%2Fx",
            "https%3A%2F%2Fauth.neutronid.ai%2F%2Fevil.example%2Fx",
        ] {
            let page = get_page(
                &format!("/auth/signup?return_to={evil}"),
                "auth.neutronid.ai",
            )
            .await;
            assert!(page.contains(r#"data-return-to="""#), "{evil}: {page}");
            let login = get_page(
                &format!("/auth/login?return_to={evil}"),
                "auth.neutronid.ai",
            )
            .await;
            assert!(login.contains(r#"href="/auth/signup""#), "{evil}: {login}");
        }
    }

    #[test]
    fn same_site_return_to_keeps_clean_paths_and_drops_the_origin() {
        let host = Some("auth.neutronid.ai");
        for (raw, want) in [
            ("/auth/device?user_code=A-B", "/auth/device?user_code=A-B"),
            ("/dir/", "/dir/"),
            ("/", "/"),
            ("/a?next=http://x.example/y", "/a?next=http://x.example/y"),
            ("https://auth.neutronid.ai", "/"),
            ("https://AUTH.neutronid.ai/p#f", "/p#f"),
        ] {
            assert_eq!(
                super::same_site_return_to(raw, host).as_deref(),
                Some(want),
                "{raw}"
            );
        }
        for raw in [
            "/.//e.example/x",
            "/%2e//e.example/x",
            "/x/..//e.example/x",
            "/a/./b",
            "/a//b",
            "https://auth.neutronid.ai//e.example/x",
        ] {
            assert_eq!(super::same_site_return_to(raw, host), None, "{raw}");
        }
    }

    #[test]
    fn login_hands_upstream_sign_in_a_relative_return_to() {
        assert!(AUTH_LOGIN_JS.contains("encodeURIComponent(relativeReturnTo)"));
        assert!(!AUTH_LOGIN_JS.contains("encodeURIComponent(returnTo)"));
    }

    #[test]
    fn signup_redirects_to_return_to_only_after_the_passkey_is_registered() {
        let js = crate::assets::AUTH_SIGNUP_JS;
        assert!(js.contains("target.origin !== window.location.origin"));
        let finish = js.find("passkey/register/finish").unwrap();
        let redirect = js.find("window.location.assign(returnTo)").unwrap();
        assert!(redirect > finish);
    }

    #[tokio::test]
    async fn login_form_explains_an_invite_required_sign_in_with_its_reference() {
        let page =
            login_page("?return_to=%2F&error=invite_required&error_reference=0a1b2c3d").await;
        assert!(
            page.contains("needs an invite before it can sign in with this provider"),
            "{page}"
        );
        assert!(page.contains("Reference: <code>0a1b2c3d</code>"), "{page}");
        assert!(!page.contains("__LOGIN_NOTICE__"));
        assert!(!login_page("").await.contains("sign-in-notice"));
    }

    #[tokio::test]
    async fn login_form_shows_a_generic_message_for_an_unknown_error_and_reflects_nothing() {
        let page =
            login_page("?error=%3Cscript%3Ealert(1)%3C%2Fscript%3E&error_reference=%3Cb%3Ezz")
                .await;
        assert!(page.contains("Sign-in did not complete"), "{page}");
        for reflected in ["<script>alert", "<b>zz", "alert(1)"] {
            assert!(!page.contains(reflected), "{reflected}");
        }
        assert!(!page.contains("Reference:"));
    }

    #[tokio::test]
    async fn login_form_renders_for_a_malformed_query_string() {
        for query in ["?%ZZ=%&&=&error", "?error=%FF%FE", "?a=b=c&&&%"] {
            let page = login_page(query).await;
            assert!(page.contains("id=\"password-login\""), "{query}");
        }
    }

    #[tokio::test]
    async fn public_router_serves_landing_but_not_the_operator_console() {
        let landing = public_router()
            .oneshot(Request::get("/auth/landing").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(landing.status(), StatusCode::OK);
        let body = to_bytes(landing.into_body(), 64 * 1024).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("Secure sign-in"));

        let console = public_router()
            .oneshot(Request::get("/auth/console").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(console.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn login_script_points_upstream_links_at_the_oidc_mount() {
        async fn script(mount: Option<&str>) -> String {
            let router = match mount {
                Some(m) => super::public_router_at(m),
                None => public_router(),
            };
            let reply = router
                .oneshot(Request::get("/auth/login.js").body(Body::empty()).unwrap())
                .await
                .unwrap();
            let body = to_bytes(reply.into_body(), 256 * 1024).await.unwrap();
            String::from_utf8(body.to_vec()).unwrap()
        }
        assert!(script(None).await.contains("const OIDC_MOUNT = '/auth';"));
        let root = script(Some("")).await;
        assert!(root.contains("const OIDC_MOUNT = '';"));
        assert!(!root.contains("__OIDC_MOUNT__"));
    }

    #[test]
    fn login_page_keeps_first_party_password_auth_available() {
        assert!(AUTH_LOGIN_HTML.contains("<form id=\"password-login\""));
        assert!(AUTH_LOGIN_HTML.contains("type=\"email\""));
        assert!(AUTH_LOGIN_HTML.contains("type=\"password\""));
        assert!(AUTH_LOGIN_HTML.contains("aria-live=\"polite\""));
    }

    #[test]
    fn password_login_posts_json_with_same_origin_credentials() {
        assert!(AUTH_LOGIN_JS.contains("fetch('/api/v1/engine/auth/login'"));
        assert!(AUTH_LOGIN_JS.contains("credentials: 'same-origin'"));
        assert!(AUTH_LOGIN_JS.contains("'Content-Type': 'application/json'"));
        assert!(AUTH_LOGIN_JS.contains("email: emailInput.value"));
        assert!(AUTH_LOGIN_JS.contains("password: passwordInput.value"));
    }

    #[test]
    fn password_login_rejects_external_return_targets() {
        assert!(AUTH_LOGIN_JS.contains("function safeReturnTo"));
        assert!(AUTH_LOGIN_JS.contains("target.origin !== window.location.origin"));
        assert!(AUTH_LOGIN_JS.contains("return '/';"));
        assert!(AUTH_LOGIN_JS.contains("window.location.assign(returnTo)"));
    }

    #[test]
    fn login_page_links_to_password_recovery() {
        assert!(AUTH_LOGIN_HTML.contains("href=\"/auth/recovery\""));
    }

    // The story panel is a whitelabel token, never markup baked into the
    // page — an operator who configures nothing must still get a login.
    #[test]
    fn login_page_carries_the_story_as_a_token_not_as_literal_copy() {
        assert!(AUTH_LOGIN_HTML.contains("__LOGIN_STORY__"));
        assert!(AUTH_LOGIN_HTML.contains("__ACCENT_STYLE__"));
        assert!(!AUTH_LOGIN_HTML.contains("AI workforce"));
        assert!(!AUTH_LOGIN_HTML.contains("story-panel"));
    }

    // Every field keeps a real <label for=…>, and the error region stays
    // announced — the redesign must not cost the form its semantics.
    #[test]
    fn login_form_keeps_labelled_fields_and_an_announced_error_region() {
        assert!(AUTH_LOGIN_HTML.contains("<label class=\"login-label\" for=\"email\""));
        assert!(AUTH_LOGIN_HTML.contains("<label class=\"login-label\" for=\"password\""));
        assert!(AUTH_LOGIN_HTML.contains("id=\"password-error\""));
        assert!(AUTH_LOGIN_HTML.contains("role=\"alert\""));
        assert!(AUTH_LOGIN_HTML.contains("autocomplete=\"username\""));
        assert!(AUTH_LOGIN_HTML.contains("autocomplete=\"current-password\""));
    }

    // The reveal only ever flips the input's type, and a failed attempt
    // re-masks the field rather than leaving it in plain text.
    #[test]
    fn password_reveal_is_additive_and_remasks_after_a_failed_attempt() {
        assert!(AUTH_LOGIN_HTML.contains("id=\"password-reveal\""));
        assert!(AUTH_LOGIN_HTML.contains("aria-controls=\"password\""));
        assert!(AUTH_LOGIN_JS.contains("passwordInput.type = shown ? 'password' : 'text'"));
        let error_fn = AUTH_LOGIN_JS
            .find("function showPasswordError")
            .expect("error handler exists");
        let remask = AUTH_LOGIN_JS[error_fn..]
            .find("passwordInput.type = 'password'")
            .expect("failed attempt re-masks the field");
        let clears = AUTH_LOGIN_JS[error_fn..]
            .find("passwordInput.value = ''")
            .expect("failed attempt clears the field");
        assert!(clears < remask);
    }

    // login.css is the stylesheet for all three auth pages. Recovery and
    // landing put a bare .login-card in .login with no .login-panel around
    // it, so the sign-in layout must never assume that wrapper exists.
    #[test]
    fn the_shared_stylesheet_serves_pages_that_have_no_sign_in_panel() {
        for page in [AUTH_RECOVERY_HTML, AUTH_LANDING_HTML] {
            assert!(page.contains("/auth/login.css"));
            assert!(page.contains(r#"<main class="login">"#));
            assert!(!page.contains("login-panel"));
        }
        // The card carries its own measure for exactly those two pages.
        assert!(AUTH_LOGIN_CSS.contains(".login-card {"));
        let card = AUTH_LOGIN_CSS
            .find(".login-card {")
            .expect("card rule exists");
        let block_end = AUTH_LOGIN_CSS[card..].find('}').expect("rule closes");
        assert!(AUTH_LOGIN_CSS[card..card + block_end].contains("max-width"));
    }

    // A letter in a coloured square is the fallback, not the design: an
    // operator with a real mark gets it rendered instead.
    #[test]
    fn the_sign_in_badge_is_a_whitelabel_token_so_a_real_logo_can_replace_it() {
        assert!(AUTH_LOGIN_HTML.contains("__BRAND_BADGE__"));
        assert!(!AUTH_LOGIN_HTML.contains("__BRAND_MARK__"));
    }

    #[test]
    fn the_submit_button_reports_that_it_is_working_and_recovers_on_failure() {
        assert!(AUTH_LOGIN_JS.contains("passwordSubmit.disabled = true"));
        assert!(AUTH_LOGIN_JS.contains("Signing in"));
        assert!(AUTH_LOGIN_JS.contains("passwordSubmit.dataset.idleLabel"));
        assert!(AUTH_LOGIN_JS.contains("passwordSubmit.disabled = false"));
    }

    // recovery.js swaps its two forms by toggling `hidden`, and .password-login
    // declares a display, which beats the UA rule. Without this the reset page
    // shows both forms at once.
    #[test]
    fn the_hidden_attribute_survives_the_form_display_rule() {
        assert!(AUTH_LOGIN_CSS.contains("[hidden]"));
        assert!(AUTH_LOGIN_CSS.contains("display: none !important"));
        assert!(AUTH_RECOVERY_JS.contains("completeForm.hidden = false"));
    }

    // One stylesheet, one accent: a caller who follows "Forgot password?" must
    // not land on a page wearing a different brand colour.
    #[test]
    fn every_page_sharing_the_stylesheet_also_takes_the_accent() {
        for page in [AUTH_LOGIN_HTML, AUTH_RECOVERY_HTML, AUTH_LANDING_HTML] {
            assert!(page.contains("__ACCENT_STYLE__"));
        }
    }

    #[test]
    fn recovery_page_supports_request_and_completion_forms() {
        assert!(AUTH_RECOVERY_HTML.contains("<form id=\"recovery-request\""));
        assert!(AUTH_RECOVERY_HTML.contains("<form id=\"recovery-complete\""));
        assert!(AUTH_RECOVERY_HTML.contains("autocomplete=\"email\""));
        assert!(AUTH_RECOVERY_HTML.contains("autocomplete=\"new-password\""));
        assert!(AUTH_RECOVERY_HTML.contains("aria-live=\"polite\""));
    }

    #[test]
    fn recovery_controller_removes_fragment_before_using_token() {
        let read_fragment = AUTH_RECOVERY_JS
            .find("window.location.hash.slice(1)")
            .expect("controller reads fragment");
        let clear_fragment = AUTH_RECOVERY_JS
            .find("window.history.replaceState")
            .expect("controller clears fragment");
        let complete_request = AUTH_RECOVERY_JS
            .find("fetch('/api/v1/engine/auth/password/recovery/complete'")
            .expect("controller completes recovery");

        assert!(read_fragment < clear_fragment);
        assert!(clear_fragment < complete_request);
        assert!(AUTH_RECOVERY_JS.contains("fetch('/api/v1/engine/auth/password/recovery/request'"));
        assert!(AUTH_RECOVERY_JS.contains("credentials: 'same-origin'"));
    }
}
