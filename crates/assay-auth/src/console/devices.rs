//! Coarse device and browser labels for a sign-in, kept instead of the
//! user-agent string.

use axum::http::{HeaderMap, header};

use super::store::SessionMeta;
use crate::ctx::AuthCtx;

pub const METHOD_PASSWORD: &str = "password";
pub const METHOD_PASSKEY: &str = "passkey";
pub const METHOD_OIDC: &str = "oidc";
/// A session minted by redeeming a sign-up invite; it checked no credential.
pub const METHOD_INVITE: &str = "invite";

const BROWSERS: [(&str, &str); 7] = [
    ("Edg/", "Edge"),
    ("OPR/", "Opera"),
    ("Firefox/", "Firefox"),
    ("Chrome/", "Chrome"),
    ("Safari/", "Safari"),
    ("curl/", "curl"),
    ("python-requests/", "Python"),
];

const DEVICES: [(&str, &str); 7] = [
    ("iPhone", "iPhone"),
    ("iPad", "iPad"),
    ("Android", "Android"),
    ("CrOS", "ChromeOS"),
    ("Windows", "Windows"),
    ("Macintosh", "macOS"),
    ("Linux", "Linux"),
];

fn first(ua: &str, table: &[(&str, &'static str)]) -> Option<String> {
    table
        .iter()
        .find(|(needle, _)| ua.contains(needle))
        .map(|(_, label)| (*label).to_string())
}

pub fn describe(ua: &str) -> (Option<String>, Option<String>) {
    (first(ua, &DEVICES), first(ua, &BROWSERS))
}

/// Best effort; a failure is logged and never blocks the sign-in.
pub async fn record_sign_in(
    ctx: &AuthCtx,
    session_id: &str,
    user_id: &str,
    method: &str,
    headers: &HeaderMap,
) {
    let Some(store) = ctx.console.as_ref() else {
        return;
    };
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let (device, browser) = describe(ua);
    let meta = SessionMeta {
        session_id: session_id.to_string(),
        user_id: user_id.to_string(),
        method: method.to_string(),
        device,
        browser,
        created_at: crate::agent_identity::now_secs(),
    };
    if let Err(e) = store.put_session_meta(&meta).await {
        tracing::warn!(error = %e, "console: could not record sign-in");
    }
    let from = [meta.browser.as_deref(), meta.device.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" on ");
    let body = format!(
        "Your NeutronID account signed in with {method}{}.\n\nIf this was not you, sign out every session under Account in the NeutronID console.",
        if from.is_empty() {
            String::new()
        } else {
            format!(" from {from}")
        }
    );
    super::notify::user_event(ctx, user_id, "new_sign_in", "NeutronID: new sign-in", &body).await;
}

#[cfg(test)]
mod tests {
    use super::describe;

    #[test]
    fn edge_on_windows_is_not_read_as_chrome() {
        let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36 Edg/131.0";
        assert_eq!(describe(ua), (Some("Windows".into()), Some("Edge".into())));
        let iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 Version/18.0 Mobile/15E148 Safari/604.1";
        assert_eq!(
            describe(iphone),
            (Some("iPhone".into()), Some("Safari".into()))
        );
        assert_eq!(describe(""), (None, None));
    }
}
