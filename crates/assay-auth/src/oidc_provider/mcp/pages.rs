//! Shared look of the server-rendered OAuth pages: consent, device entry,
//! outcomes and errors. One stylesheet, no script; every interpolated
//! value goes through `esc` at the call site.

use std::sync::OnceLock;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use sha2::{Digest, Sha256};

use crate::oidc_provider::handlers::html_escape_simple as esc;

const CSS: &str = include_str!("pages.css");

/// Only the one inline stylesheet, pinned by hash, may apply: no script,
/// no image or other fetch, no inline style attribute, no `<base>`. No
/// `form-action`: the approval redirects to loopback and custom-scheme
/// clients.
pub fn content_security_policy() -> &'static str {
    static CSP: OnceLock<String> = OnceLock::new();
    CSP.get_or_init(|| {
        let hash = data_encoding::BASE64.encode(&Sha256::digest(CSS.as_bytes()));
        format!(
            "default-src 'none'; style-src 'sha256-{hash}'; base-uri 'none'; frame-ancestors 'none'"
        )
    })
}

/// A page from [`document`] that may not be framed or cached.
pub fn respond(status: StatusCode, html: String) -> Response {
    let mut r = (status, Html(html)).into_response();
    let h = r.headers_mut();
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    if let Ok(v) = HeaderValue::from_str(content_security_policy()) {
        h.insert(header::CONTENT_SECURITY_POLICY, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

#[derive(Clone, Copy)]
pub enum Icon {
    Warn,
    Info,
    Shield,
    Check,
    Lock,
    Mail,
    Refresh,
    Plus,
    Clock,
    Device,
    Arrow,
    Key,
    Cross,
}

pub fn icon(i: Icon) -> String {
    let paths = match i {
        Icon::Warn => r#"<path d="M12 4l9 16H3z"/><path d="M12 10v4M12 17h.01"/>"#,
        Icon::Info => r#"<circle cx="12" cy="12" r="9"/><path d="M12 11v5M12 8h.01"/>"#,
        Icon::Shield => {
            r#"<path d="M12 3l7 3v5c0 4.5-3 8.2-7 10-4-1.8-7-5.5-7-10V6z"/><path d="M9 12l2 2 4-4"/>"#
        }
        Icon::Check => r#"<circle cx="12" cy="12" r="9"/><path d="M8 12.5l2.7 2.7L16 9.5"/>"#,
        Icon::Lock => {
            r#"<rect x="5" y="11" width="14" height="9" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/>"#
        }
        Icon::Mail => {
            r#"<rect x="3" y="5" width="18" height="14" rx="2.5"/><path d="M3.5 7.5l8.5 6 8.5-6"/>"#
        }
        Icon::Refresh => {
            r#"<path d="M20 11a8 8 0 0 0-14-4M4 4v4h4M4 13a8 8 0 0 0 14 4M20 20v-4h-4"/>"#
        }
        Icon::Plus => r#"<path d="M12 5v14M5 12h14"/>"#,
        Icon::Clock => r#"<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/>"#,
        Icon::Device => {
            r#"<rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/>"#
        }
        Icon::Arrow => r#"<path d="M5 12h14M13 6l6 6-6 6"/>"#,
        Icon::Key => r#"<circle cx="8" cy="15" r="4"/><path d="M11 12l8-8M16 7l3 3M14 9l2 2"/>"#,
        Icon::Cross => r#"<circle cx="12" cy="12" r="9"/><path d="M9 9l6 6M15 9l-6 6"/>"#,
    };
    format!(
        r#"<svg class="ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">{paths}</svg>"#
    )
}

const BRAND: &str = "NeutronID";

fn wordmark() -> String {
    format!(r#"<span class="wm">{BRAND}</span>"#)
}

/// A full page: wordmark, the signed-in owner when known, then `body`.
/// The switch-account link assumes the spec router is mounted at `/auth`;
/// use [`document_at`] when the issuer is known.
pub fn document(title: &str, owner: Option<&str>, wide: bool, body: &str) -> String {
    document_at(title, "/auth", owner, wide, body)
}

/// [`document`] with the switch-account link under `issuer` (the spec
/// router's mount, absolute or root-relative).
pub fn document_at(
    title: &str,
    issuer: &str,
    owner: Option<&str>,
    wide: bool,
    body: &str,
) -> String {
    layout(title, issuer, owner, wide, body, &wordmark())
}

pub(in crate::oidc_provider) fn consent_document(
    title: &str,
    issuer: &str,
    owner: Option<&str>,
    body: &str,
) -> String {
    let mark = format!(
        r#"<span class="consent-label">{}Sign-in request</span>"#,
        icon(Icon::Shield)
    );
    layout(title, issuer, owner, true, body, &mark)
}

fn layout(
    title: &str,
    issuer: &str,
    owner: Option<&str>,
    wide: bool,
    body: &str,
    wm: &str,
) -> String {
    let who = owner
        .map(|o| {
            format!(
                r#"<span class="who">Signed in as <b><!--email_off-->{}<!--/email_off--></b><br><a href="{}/logout">Not you? Switch account</a></span>"#,
                esc(o),
                esc(issuer)
            )
        })
        .unwrap_or_default();
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta name="color-scheme" content="light dark"><title>{title}</title><style>{CSS}</style></head><body>
<main class="shell{wide}"><div class="top">{wm}{who}</div>{body}</main></body></html>"#,
        title = esc(title),
        wide = if wide { " wide" } else { "" },
    )
}

#[derive(Clone, Copy)]
pub enum Tone {
    Red,
    Amber,
    Green,
    Neutral,
}

/// A centred outcome card. `actions` is trusted markup built by the caller.
pub fn status_card(
    tone: Tone,
    ic: Icon,
    title: &str,
    lede: &str,
    detail: Option<&str>,
    actions: &str,
) -> String {
    let tone = match tone {
        Tone::Red => "r",
        Tone::Amber => "a",
        Tone::Green => "g",
        Tone::Neutral => "n",
    };
    let detail = detail
        .map(|d| format!(r#"<code class="detail">{}</code>"#, esc(d)))
        .unwrap_or_default();
    let actions = if actions.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="row2">{actions}</div>"#)
    };
    format!(
        r#"<div class="card pad center"><span class="bigic {tone}">{ic}</span><h1 class="md">{title}</h1><p class="lede">{lede}</p>{detail}{actions}</div>"#,
        ic = icon(ic),
        title = esc(title),
        lede = esc(lede),
    )
}

/// A 5x5 mirrored pattern and hue derived from `seed`, so an agent keeps
/// the same picture everywhere without storing one.
pub fn identicon(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let hue = digest[0] % 24;
    let mut cells = String::new();
    for y in 0..5u8 {
        for x in 0..3u8 {
            let bit = y * 3 + x;
            if digest[1 + (bit / 8) as usize] >> (bit % 8) & 1 == 0 {
                continue;
            }
            for cx in if x == 2 { vec![2] } else { vec![x, 4 - x] } {
                cells.push_str(&format!(
                    r#"<rect x="{cx}" y="{y}" width="1" height="1" rx=".22"/>"#
                ));
            }
        }
    }
    format!(
        r#"<span class="ic ic-gen hx{hue}" aria-hidden="true"><svg viewBox="0 0 5 5" fill="currentColor">{cells}</svg></span>"#
    )
}

/// `did:web:…:<slug>`: enough to tell agents apart without the tenant id.
pub fn short_did(did: &str) -> String {
    match did.rsplit_once(':') {
        Some((_, slug)) => format!("did:web:…:{slug}"),
        None => did.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_email_is_shielded_from_edge_obfuscation() {
        let page = document_at(
            "t",
            "https://i.example",
            Some("owner@example.com"),
            false,
            "",
        );
        assert!(page.contains("<!--email_off-->owner@example.com<!--/email_off-->"));
    }

    #[test]
    fn wordmark_is_the_brand_not_the_did_domain() {
        let page = document("t", None, false, "");
        assert!(page.contains(r#"<span class="wm">NeutronID</span>"#));
        assert!(!page.contains("identity.example.test"));
    }

    #[test]
    fn switch_account_link_follows_the_issuer_mount() {
        let root = document_at(
            "t",
            "https://auth.example.com",
            Some("o@example.com"),
            false,
            "",
        );
        assert!(root.contains(r#"href="https://auth.example.com/logout""#));
        let nested = document_at(
            "t",
            "https://a.example/auth",
            Some("o@example.com"),
            false,
            "",
        );
        assert!(nested.contains(r#"href="https://a.example/auth/logout""#));
    }

    #[test]
    fn csp_pins_exactly_the_inline_stylesheet() {
        let html = document_at("t", "https://i.example", None, false, "");
        let start = html.find("<style>").unwrap() + "<style>".len();
        let end = html.find("</style>").unwrap();
        let hash = data_encoding::BASE64.encode(&Sha256::digest(&html.as_bytes()[start..end]));
        let csp = content_security_policy();
        assert!(csp.contains(&format!("style-src 'sha256-{hash}'")));
        assert!(csp.starts_with("default-src 'none'"));
        assert!(csp.contains("base-uri 'none'"));
        assert!(!csp.contains("script-src") && !csp.contains("form-action"));
        assert!(!csp.contains("img-src"), "identicons are inline SVG");
    }

    #[test]
    fn identicon_is_stable_and_seed_specific() {
        assert_eq!(identicon("did:a"), identicon("did:a"));
        assert_ne!(identicon("did:a"), identicon("did:b"));
    }

    #[test]
    fn short_did_keeps_only_the_slug() {
        assert_eq!(
            short_did("did:web:identity.example.test:usr_x:pgxyu4h9994z"),
            "did:web:…:pgxyu4h9994z"
        );
    }

    #[test]
    fn document_escapes_owner_and_title() {
        let html = document_at("<t>", "https://i.example", Some("<o>"), false, "");
        assert!(!html.contains("<t>") && !html.contains("<o>"));
        assert!(html.contains("&lt;o&gt;"));
    }
}
