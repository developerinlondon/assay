//! RFC 8628 device authorization grant for headless agents. The owner signs
//! in at the verification page, enters the code, names the agent, and
//! approves; the polling client then receives the same agent token as the
//! browser flow.

use axum::extract::{Query, RawForm, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Form, Json};
use serde::Deserialize;
use serde_json::json;

use super::consent::{AgentConsentForm, ConsentView, owner_label, page, session_with_csrf};
use super::grant::{issue_tokens, resolve_scopes, token_error};
use super::organisations;
use super::pages::{Icon, Tone, document_at, icon, status_card};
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

fn entry_page(issuer: &str, owner: Option<&str>, message: Option<&str>) -> Response {
    let (input_class, note) = match message {
        Some(m) => (
            "codein bad",
            format!(
                r#"<p class="errline" role="alert">{}{}</p>"#,
                icon(Icon::Warn),
                esc(m)
            ),
        ),
        None => ("codein", String::new()),
    };
    let body = format!(
        r#"<div class="card pad"><span class="bigic b">{device}</span><h1 class="md">Connect a device</h1>
<p class="lede">Enter the code your terminal or app is showing.</p>
<form class="mt20" method="get" action="{action}"><label class="l mt0" for="uc">Device code</label>
<input class="{input_class}" id="uc" type="text" name="user_code" autocomplete="off" autocapitalize="characters" spellcheck="false" maxlength="9" placeholder="XXXX-XXXX" autofocus>{note}
<button class="btn btn-p btn-w mt18" type="submit">Continue{arrow}</button></form>
<ul class="help"><li>{clock}<span>Codes expire after 10 minutes.</span></li><li>{shield}<span>You will check what the device can do before anything is approved.</span></li></ul></div>"#,
        device = icon(Icon::Device),
        action = esc(&format!("{issuer}/device")),
        arrow = icon(Icon::Arrow),
        clock = icon(Icon::Clock),
        shield = icon(Icon::Shield),
    );
    page(document_at("Connect a device", issuer, owner, false, &body))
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
    let (Some(mcp), Some(_)) = (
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
    let owner = owner_label(&ctx, &session.user_id).await;
    let Some(raw) = q.user_code.as_deref().filter(|c| !c.trim().is_empty()) else {
        return entry_page(issuer, owner.as_deref(), None);
    };
    let (grant, code) = match pending_grant(mcp, &session.user_id, raw).await {
        Ok(v) => v,
        Err(msg) => return entry_page(issuer, owner.as_deref(), Some(msg)),
    };
    let _ = mcp
        .store
        .claim_device(&code, &session.user_id, now_secs())
        .await;
    device_consent(&ctx, mcp, &session, owner.as_deref(), &grant, &code, None).await
}

async fn device_consent(
    ctx: &AuthCtx,
    mcp: &McpProvider,
    session: &crate::store::Session,
    owner: Option<&str>,
    grant: &DeviceGrant,
    code: &str,
    org: Option<&str>,
) -> Response {
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let issuer = provider.issuer.as_str();
    let client = match lookup_client(provider, &grant.client_id).await {
        Ok(Some(c)) => c,
        _ => {
            return entry_page(
                issuer,
                owner,
                Some("The device's client is no longer registered."),
            );
        }
    };
    let action = format!("{issuer}/device");
    let resource = mcp.resource();
    let display = display_user_code(code);
    let view = ConsentView {
        issuer,
        form_action: &action,
        client: &client,
        redirect_uri: None,
        scopes: &grant.scopes,
        resource: &resource,
        resource_name: mcp.config.resource_name.as_deref(),
        csrf_token: &session.csrf_token,
        hidden: &[("user_code", code)],
        user_code: Some(&display),
        instances: &[],
        owner,
        unconfirmed_transfer: None,
    };
    organisations::present(ctx, &session.user_id, org, code, view).await
}

fn done_page(issuer: &str, owner: Option<&str>, approved: bool) -> Response {
    let card = if approved {
        status_card(
            Tone::Green,
            Icon::Check,
            "Device approved",
            "You can return to your device. It will finish connecting in a few seconds.",
            None,
            "",
        )
    } else {
        status_card(
            Tone::Neutral,
            Icon::Cross,
            "Request denied",
            "The device was not connected and no access was granted.",
            None,
            "",
        )
    };
    page(document_at("Device", issuer, owner, false, &card))
}

/// `POST {issuer}/device` — the owner's decision on a pending device code.
pub async fn device_post(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    RawForm(body): RawForm,
) -> Response {
    let consent = match AgentConsentForm::parse(&body) {
        Ok(f) => f,
        Err(e) => return error_html(StatusCode::BAD_REQUEST, e),
    };
    let user_code = consent.user_code.clone().unwrap_or_default();
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (Some(mcp), Some(_)) = (
        mcp(provider).filter(|m| m.config.device_enabled),
        ctx.agent_identity.as_ref(),
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (session, epoch) = match session_with_csrf(&ctx, &headers, &consent.csrf_token).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let (grant, code) = match pending_grant(mcp, &session.user_id, &user_code).await {
        Ok(v) => v,
        Err(msg) => return error_html(StatusCode::BAD_REQUEST, msg),
    };
    let owner = owner_label(&ctx, &session.user_id).await;
    let org = match organisations::submitted(&ctx, &body, &consent.decision, &code) {
        Ok(o) => o,
        Err(msg) => return error_html(StatusCode::BAD_REQUEST, msg),
    };
    if consent.decision == organisations::CHOOSE && org.is_some() {
        return device_consent(
            &ctx,
            mcp,
            &session,
            owner.as_deref(),
            &grant,
            &code,
            org.as_deref(),
        )
        .await;
    }
    match decide_grant(
        &ctx,
        (&session.user_id, org.as_deref()),
        epoch,
        &grant,
        &code,
        consent.decision == "allow",
        consent.choice(),
    )
    .await
    {
        Ok(Decided::Denied) => done_page(&provider.issuer, owner.as_deref(), false),
        Ok(Decided::Approved(_)) => done_page(&provider.issuer, owner.as_deref(), true),
        Err((status, msg)) => error_html(status, &msg),
    }
}

pub(crate) enum Decided {
    Denied,
    /// The DID of the agent instance the device was bound to.
    Approved(String),
}

/// The owner's decision on a pending device code: deny it, or bind an agent
/// (stamped or existing, per `choice`) and approve it.
pub(crate) async fn decide_grant(
    ctx: &AuthCtx,
    (user_id, org): (&str, Option<&str>),
    epoch: i64,
    grant: &DeviceGrant,
    code: &str,
    allow: bool,
    choice: super::grant::AgentChoice,
) -> Result<Decided, (StatusCode, String)> {
    let bad = |status, msg: &str| (status, msg.to_string());
    let (Some(provider), Some(store)) = (ctx.oidc_provider.as_ref(), ctx.agent_identity.as_ref())
    else {
        return Err(bad(StatusCode::NOT_FOUND, "not configured"));
    };
    let Some(mcp) = mcp(provider) else {
        return Err(bad(StatusCode::NOT_FOUND, "not configured"));
    };
    let now = now_secs();
    if !allow {
        let _ = mcp
            .store
            .decide_device(code, DEVICE_DENIED, None, now)
            .await;
        audit(
            "oauth.device.denied",
            &[("client_id", &grant.client_id), ("user", user_id)],
        );
        return Ok(Decided::Denied);
    }
    let client = match lookup_client(provider, &grant.client_id).await {
        Ok(Some(c)) => c,
        _ => return Err(bad(StatusCode::BAD_REQUEST, "unknown client")),
    };
    let tenant = super::connections::selected_tenant(ctx, user_id, org)
        .await
        .map_err(|msg| (StatusCode::FORBIDDEN, msg))?;
    let instance = super::connections::connect_agent(
        mcp,
        store.as_ref(),
        &tenant,
        user_id,
        epoch,
        &client,
        choice,
        &mcp.config.scopes,
        false,
    )
    .await
    .map(|b| b.instance)
    .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    match mcp
        .store
        .decide_device(code, DEVICE_APPROVED, Some(&instance.did), now)
        .await
    {
        Ok(true) => {
            audit(
                "oauth.device.approved",
                &[
                    ("client_id", &grant.client_id),
                    ("user", user_id),
                    ("did", &instance.did),
                ],
            );
            Ok(Decided::Approved(instance.did))
        }
        _ => Err(bad(
            StatusCode::BAD_REQUEST,
            "That code is no longer pending.",
        )),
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
