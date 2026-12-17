//! RFC 8628 device authorization grant for headless agents. The owner signs
//! in at the verification page, enters the code, names the agent, and
//! approves; the polling client then receives the same agent token as the
//! browser flow.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Form, Json};
use serde::Deserialize;
use serde_json::json;

use super::consent::{AgentConsentForm, ConsentView, page, render, session_with_csrf};
use super::grant::{
    connectable_instances, issue_tokens, resolve_scopes, stamp_or_reuse, token_error,
};
use super::store::{DEVICE_APPROVED, DEVICE_CONSUMED, DEVICE_DENIED, DEVICE_PENDING, DeviceGrant};
use super::{
    DEVICE_CODE_GRANT, McpProvider, PeerIp, audit, client_ip, lookup_client, lookup_client_for,
    mcp, now_secs,
};
use crate::ctx::AuthCtx;
use crate::oidc_provider::authorize as authz;
use crate::oidc_provider::handlers::{error_html, html_escape_simple as esc, parse_cookie};
use crate::oidc_provider::token::{TokenRequest, hash_refresh_token};
use crate::oidc_provider::types::{OidcClient, TokenAuthMethod};

pub const DEVICE_CODE_TTL_SECS: f64 = 600.0;
pub const POLL_INTERVAL_SECS: i64 = 5;
const DEVICE_GLOBAL_PER_10_MIN: u32 = 600;
const USER_CODE_ALPHABET: &[u8] = b"BCDFGHJKLMNPQRSTVWXZ";
const USER_CODE_LEN: usize = 8;

#[derive(Debug, Deserialize)]
pub struct DeviceAuthorizationRequest {
    pub client_id: String,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub resource: Option<String>,
}

fn random_bytes<const N: usize>() -> [u8; N] {
    use rand::RngCore;
    let mut buf = [0u8; N];
    rand::rng().fill_bytes(&mut buf);
    buf
}

fn mint_user_code() -> String {
    random_bytes::<USER_CODE_LEN>()
        .iter()
        .map(|b| USER_CODE_ALPHABET[(*b as usize) % USER_CODE_ALPHABET.len()] as char)
        .collect()
}

/// Upper-case, separators removed; `None` unless it can be a user code.
pub fn normalise_user_code(raw: &str) -> Option<String> {
    let code: String = raw
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (code.len() == USER_CODE_LEN && code.bytes().all(|b| USER_CODE_ALPHABET.contains(&b)))
        .then_some(code)
}

fn display_user_code(code: &str) -> String {
    format!("{}-{}", &code[..4], &code[4..])
}

fn oauth_error(status: StatusCode, code: &str, desc: &str) -> Response {
    token_error(status, code, desc)
}

/// `POST {issuer}/device_authorization`.
pub async fn device_authorization_post(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    peer: PeerIp,
    Form(req): Form<DeviceAuthorizationRequest>,
) -> Response {
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(mcp) = mcp(provider).filter(|m| m.config.device_enabled) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let now = now_secs();
    let ip = client_ip(&headers, &peer, mcp);
    if !mcp.limiter.allow(&format!("device:{ip}"), 30, 600.0, now)
        || !mcp
            .limiter
            .allow("device:*", DEVICE_GLOBAL_PER_10_MIN, 600.0, now)
    {
        audit("oauth.device.rate_limited", &[("ip", &ip)]);
        return oauth_error(
            StatusCode::TOO_MANY_REQUESTS,
            "slow_down",
            "rate limit exceeded",
        );
    }
    if let Some(r) = &req.resource
        && !mcp.is_resource(r)
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "unknown resource",
        );
    }
    let client = match lookup_client_for(provider, &req.client_id, &format!("ip:{ip}")).await {
        Ok(Some(c)) => c,
        _ => return oauth_error(StatusCode::UNAUTHORIZED, "invalid_client", "unknown client"),
    };
    if client.token_endpoint_auth_method != TokenAuthMethod::None
        || !client.allows_grant(DEVICE_CODE_GRANT)
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "unauthorized_client",
            "client may not use the device grant",
        );
    }
    let scopes = match resolve_scopes(req.scope.as_deref().unwrap_or(""), mcp) {
        Ok(s) => s,
        Err(e) => return oauth_error(StatusCode::BAD_REQUEST, "invalid_scope", &e),
    };
    let _ = mcp.store.delete_expired_devices(now).await;
    let device_code = data_encoding::BASE64URL_NOPAD.encode(&random_bytes::<32>());
    let mut grant = DeviceGrant {
        device_code_hash: hash_refresh_token(&device_code),
        user_code: String::new(),
        client_id: client.client_id.clone(),
        scopes,
        status: DEVICE_PENDING.to_string(),
        subject: None,
        interval_secs: POLL_INTERVAL_SECS,
        last_poll_at: 0.0,
        created_at: now,
        expires_at: now + DEVICE_CODE_TTL_SECS,
    };
    let mut stored = false;
    for _ in 0..5 {
        grant.user_code = mint_user_code();
        if mcp.store.create_device(&grant).await.is_ok() {
            stored = true;
            break;
        }
    }
    if !stored {
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "could not allocate a user code",
        );
    }
    audit(
        "oauth.device.started",
        &[("client_id", &client.client_id), ("ip", &ip)],
    );
    let verification_uri = format!("{}/device", provider.issuer);
    let shown = display_user_code(&grant.user_code);
    Json(json!({
        "device_code": device_code,
        "user_code": shown,
        "verification_uri": verification_uri,
        "verification_uri_complete": format!("{verification_uri}?user_code={shown}"),
        "expires_in": DEVICE_CODE_TTL_SECS as i64,
        "interval": POLL_INTERVAL_SECS,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct DeviceQuery {
    #[serde(default)]
    pub user_code: Option<String>,
}

fn entry_page(issuer: &str, message: Option<&str>) -> Response {
    let note = message
        .map(|m| format!("<p><strong>{}</strong></p>", esc(m)))
        .unwrap_or_default();
    page(format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>Connect a device</title>
<style>body{{font-family:system-ui,sans-serif;max-width:34rem;margin:3rem auto;padding:0 1rem}}</style>
</head><body><h1>Connect a device</h1>{note}
<form method="get" action="{action}"><label>Code shown on the device<br>
<input type="text" name="user_code" autocomplete="off" placeholder="XXXX-XXXX"></label>
<button type="submit">Continue</button></form></body></html>"#,
        action = esc(&format!("{issuer}/device")),
    ))
}

async fn live_session(ctx: &AuthCtx, headers: &HeaderMap) -> Option<crate::store::Session> {
    let sid = parse_cookie(headers, crate::session::SESSION_COOKIE)?;
    ctx.sessions
        .get(&sid)
        .await
        .ok()
        .flatten()
        .filter(|s| s.expires_at > now_secs())
}

async fn pending_grant(
    mcp: &McpProvider,
    user_id: &str,
    raw_code: &str,
) -> Result<(DeviceGrant, String), &'static str> {
    let now = now_secs();
    if !mcp
        .limiter
        .allow(&format!("device_verify:{user_id}"), 20, 600.0, now)
    {
        return Err("Too many attempts. Wait a few minutes and try again.");
    }
    let code = normalise_user_code(raw_code).ok_or("That code is not valid.")?;
    match mcp.store.get_device_by_user_code(&code).await {
        Ok(Some(g)) if g.status == DEVICE_PENDING && g.expires_at > now => Ok((g, code)),
        _ => Err("That code is not valid or has expired."),
    }
}

/// `GET {issuer}/device`.
pub async fn device_get(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Query(q): Query<DeviceQuery>,
) -> Response {
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (Some(mcp), Some(store)) = (
        mcp(provider).filter(|m| m.config.device_enabled),
        ctx.agent_identity.as_ref(),
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let issuer = provider.issuer.as_str();
    let Some(session) = live_session(&ctx, &headers).await else {
        let mut back = format!("{issuer}/device");
        if let Some(code) = q.user_code.as_deref().and_then(normalise_user_code) {
            back.push_str(&format!("?user_code={code}"));
        }
        return Redirect::to(&authz::return_to_for(&back)).into_response();
    };
    let Some(raw) = q.user_code.as_deref().filter(|c| !c.trim().is_empty()) else {
        return entry_page(issuer, None);
    };
    let (grant, code) = match pending_grant(mcp, &session.user_id, raw).await {
        Ok(v) => v,
        Err(msg) => return entry_page(issuer, Some(msg)),
    };
    let client = match lookup_client(provider, &grant.client_id).await {
        Ok(Some(c)) => c,
        _ => return entry_page(issuer, Some("The device's client is no longer registered.")),
    };
    let instances = connectable_instances(store.as_ref(), &session.user_id).await;
    let action = format!("{issuer}/device");
    let resource = mcp.resource();
    page(render(&ConsentView {
        issuer,
        form_action: &action,
        client: &client,
        redirect_uri: None,
        scopes: &grant.scopes,
        resource: &resource,
        csrf_token: &session.csrf_token,
        hidden: &[("user_code", &code)],
        user_code: Some(&display_user_code(&code)),
        instances: &instances,
    }))
}

#[derive(Debug, Deserialize)]
pub struct DeviceForm {
    pub user_code: String,
    #[serde(flatten)]
    pub consent: AgentConsentForm,
}

fn done_page(message: &str) -> Response {
    page(format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>Device</title></head>
<body style="font-family:system-ui,sans-serif;max-width:34rem;margin:3rem auto"><p>{}</p></body></html>"#,
        esc(message)
    ))
}

/// `POST {issuer}/device` — the owner's decision on a pending device code.
pub async fn device_post(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Form(form): Form<DeviceForm>,
) -> Response {
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (Some(mcp), Some(store)) = (
        mcp(provider).filter(|m| m.config.device_enabled),
        ctx.agent_identity.as_ref(),
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let session = match session_with_csrf(&ctx, &headers, &form.consent.csrf_token).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let (grant, code) = match pending_grant(mcp, &session.user_id, &form.user_code).await {
        Ok(v) => v,
        Err(msg) => return error_html(StatusCode::BAD_REQUEST, msg),
    };
    let now = now_secs();
    if form.consent.decision != "allow" {
        let _ = mcp
            .store
            .decide_device(&code, DEVICE_DENIED, None, now)
            .await;
        audit(
            "oauth.device.denied",
            &[("client_id", &grant.client_id), ("user", &session.user_id)],
        );
        return done_page("Denied. The device will not be connected.");
    }
    let client = match lookup_client(provider, &grant.client_id).await {
        Ok(Some(c)) => c,
        _ => return error_html(StatusCode::BAD_REQUEST, "unknown client"),
    };
    let instance = match stamp_or_reuse(
        store.as_ref(),
        &session.user_id,
        &client,
        form.consent.choice(),
        &mcp.config.scopes,
    )
    .await
    {
        Ok(i) => i,
        Err(e) => return error_html(StatusCode::BAD_REQUEST, &e),
    };
    match mcp
        .store
        .decide_device(&code, DEVICE_APPROVED, Some(&instance.did), now)
        .await
    {
        Ok(true) => {
            audit(
                "oauth.device.approved",
                &[
                    ("client_id", &grant.client_id),
                    ("user", &session.user_id),
                    ("did", &instance.did),
                ],
            );
            done_page("Approved. You can return to your device.")
        }
        _ => error_html(StatusCode::BAD_REQUEST, "That code is no longer pending."),
    }
}

/// `grant_type=urn:ietf:params:oauth:grant-type:device_code` at `/token`.
pub async fn device_token(ctx: &AuthCtx, client: &OidcClient, req: &TokenRequest) -> Response {
    let Some(mcp) = ctx
        .oidc_provider
        .as_ref()
        .and_then(mcp)
        .filter(|m| m.config.device_enabled)
    else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "device grant is not enabled",
        );
    };
    let Some(device_code) = req.device_code.as_deref() else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "device_code is required",
        );
    };
    if let Some(r) = &req.resource
        && !mcp.is_resource(r)
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "unknown resource",
        );
    }
    let hash = hash_refresh_token(device_code);
    let grant = match mcp.store.get_device(&hash).await {
        Ok(Some(g)) if g.client_id == client.client_id => g,
        Ok(_) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "unknown device_code",
            );
        }
        Err(e) => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                &format!("device lookup: {e}"),
            );
        }
    };
    let now = now_secs();
    if grant.expires_at <= now {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "expired_token",
            "device_code expired",
        );
    }
    if now - grant.last_poll_at < grant.interval_secs as f64 {
        let slower = grant.interval_secs + 5;
        let _ = mcp.store.record_poll(&hash, now, slower).await;
        return oauth_error(StatusCode::BAD_REQUEST, "slow_down", "polling too fast");
    }
    let _ = mcp.store.record_poll(&hash, now, grant.interval_secs).await;
    match grant.status.as_str() {
        DEVICE_PENDING => oauth_error(
            StatusCode::BAD_REQUEST,
            "authorization_pending",
            "waiting for the owner",
        ),
        DEVICE_DENIED => oauth_error(StatusCode::BAD_REQUEST, "access_denied", "the owner denied"),
        DEVICE_CONSUMED => oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "already used"),
        DEVICE_APPROVED => {
            let Some(did) = grant.subject.clone() else {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "no subject");
            };
            match mcp.store.consume_device(&hash).await {
                Ok(true) => issue_tokens(ctx, client, &did, &grant.scopes).await,
                _ => oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "already used"),
            }
        }
        _ => oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "unknown state"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_codes_use_the_unambiguous_alphabet() {
        for _ in 0..100 {
            let c = mint_user_code();
            assert_eq!(normalise_user_code(&c).as_deref(), Some(c.as_str()));
        }
        assert_eq!(
            normalise_user_code("bcdf-ghjk").as_deref(),
            Some("BCDFGHJK")
        );
        assert_eq!(normalise_user_code("ABCD-EFGH"), None);
        assert_eq!(normalise_user_code("BCDF"), None);
        assert_eq!(display_user_code("BCDFGHJK"), "BCDF-GHJK");
    }
}
