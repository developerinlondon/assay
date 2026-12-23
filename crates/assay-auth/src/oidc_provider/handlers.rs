//! Concrete axum handlers for the OIDC provider.
//!
//! Phase 8 wiring — every helper module (authorize / token / userinfo /
//! revoke / introspect / federation) ships pure validation/build logic;
//! this file glues them to `axum::extract::State<AuthCtx>` so the
//! engine binary's router can serve real HTTP responses.
//!
//! Conventions:
//!
//! - Every handler returns an `axum::response::Response` so we can mix
//!   redirects, JSON bodies, and HTML pages without bespoke wrappers.
//! - Errors map to `(StatusCode, Json<...>)` tuples shaped like the
//!   relevant RFC's error body (OIDC Core, OAuth 2 §5.2, RFC 7009/7662).
//! - Session cookies are read off the `Cookie` header by name; we don't
//!   use `axum-extra::CookieJar` to keep the dep set lean.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Redirect, Response};
use serde::Deserialize;
use serde_json::json;

use crate::ctx::AuthCtx;

use super::authorize::{self as authz, AuthorizeRequest, AuthorizeValidation};
use super::consent::{ConsentPage, scopes_already_granted};
use super::org_consent;
use subtle::ConstantTimeEq;

use super::introspect::{IntrospectRequest, IntrospectResponse};
use super::revoke::RevokeRequest;
use super::token::{self as tok, TokenErrorBody, TokenRequest, TokenResponse, errors};
use super::types::{ConsentGrant, OidcSession};
use super::userinfo::{self, ProviderAccessTokenClaims};

/// Resume cookie carrying the in-flight authorize request: host-locked and
/// `Secure` on an https issuer, plain on an http one (development), where
/// a `Secure` cookie would never come back.
pub(crate) fn resume_cookie(provider: &super::OidcProviderConfig) -> (&'static str, &'static str) {
    if is_plain_http(&provider.public_url) {
        ("assay_oidc_resume", "")
    } else {
        ("__Host-assay_oidc_resume", " Secure;")
    }
}

/// Cookie name carrying the raw upstream-OIDC binding token. Set on
/// `/oidc/upstream/{slug}/start`'s 302; checked by `/callback` against
/// the state row's `binding_hash`. Cleared on every callback response
/// (success or failure).
const UPSTREAM_BINDING_COOKIE: &str = "assay_oidc_binding";

/// Cookie carrying the signup invite code from `/start` to `/callback`
/// when the provider requires invites for new-user auto-provisioning.
const UPSTREAM_SIGNUP_INVITE_COOKIE: &str = "assay_signup_invite";

// =====================================================================
//   /authorize
// =====================================================================

/// `GET /authorize` — orchestrates: validate → check session → render
/// consent (or skip on prior grant) → mint code → 302 to the consumer.
pub async fn authorize_get(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    peer: super::mcp::PeerIp,
    Query(req): Query<AuthorizeRequest>,
) -> Response {
    authorize(ctx, headers, peer, req, authz::LoginNotice::default()).await
}

/// The routed `/authorize`: [`authorize_get`] plus the upstream sign-in error
/// to show on the login form.
pub(crate) async fn authorize_routed(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    peer: super::mcp::PeerIp,
    Query(req): Query<AuthorizeRequest>,
    notice: Result<Query<authz::LoginNotice>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let notice = notice.map(|q| q.0).unwrap_or_default();
    authorize(ctx, headers, peer, req, notice).await
}

async fn authorize(
    ctx: AuthCtx,
    headers: HeaderMap,
    peer: super::mcp::PeerIp,
    req: AuthorizeRequest,
    notice: authz::LoginNotice,
) -> Response {
    let provider = match ctx.oidc_provider.as_ref() {
        Some(p) => p,
        None => return server_misconfigured("oidc_provider is not enabled"),
    };

    let caller = super::mcp::caller_key(&ctx, &headers, &peer).await;
    let client = match super::mcp::lookup_client_for(provider, &req.client_id, &caller).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_html(
                StatusCode::BAD_REQUEST,
                &format!("unknown client_id {:?}", req.client_id),
            );
        }
        Err(e) => return server_error_html(&format!("client lookup failed: {e}")),
    };

    // Anyone can register a dynamic client with any https redirect, so its
    // error redirects would make this an open redirector for anonymous
    // visitors; they get an error page instead.
    let may_redirect = client.redirect_matches(&req.redirect_uri)
        && (has_live_session(&ctx, &headers).await
            || !super::mcp::is_dynamic_client(provider, &client.client_id)
                .await
                .unwrap_or(true));
    let agent_flow = match agent_flow_target(provider, &req, &client).await {
        Ok(v) => v,
        Err(description) if may_redirect => {
            return redirect_error(provider, &req, "invalid_target", &description);
        }
        Err(description) => return error_html(StatusCode::BAD_REQUEST, &description),
    };
    match authz::validate_for(&req, &client, agent_flow) {
        AuthorizeValidation::Ok { scopes } if agent_flow => {
            agent_authorize(
                ctx.clone(),
                &headers,
                req,
                client,
                scopes,
                may_redirect,
                &notice,
            )
            .await
        }
        AuthorizeValidation::Ok { scopes } => {
            authorize_post_validate(ctx.clone(), &headers, req, client, scopes, &notice).await
        }
        AuthorizeValidation::Fatal { reason } => error_html(StatusCode::BAD_REQUEST, &reason),
        AuthorizeValidation::Redirect { error, description } if may_redirect => {
            redirect_error(provider, &req, error, &description)
        }
        AuthorizeValidation::Redirect { description, .. } => {
            error_html(StatusCode::BAD_REQUEST, &description)
        }
    }
}

async fn has_live_session(ctx: &AuthCtx, headers: &HeaderMap) -> bool {
    match parse_cookie(headers, crate::session::SESSION_COOKIE) {
        Some(sid) => matches!(
            ctx.sessions.get(&sid).await,
            Ok(Some(s)) if s.expires_at > now_secs()
        ),
        None => false,
    }
}

fn redirect_error(
    provider: &super::OidcProviderConfig,
    req: &AuthorizeRequest,
    error: &str,
    description: &str,
) -> Response {
    let url =
        authz::redirect_with_error(&req.redirect_uri, error, description, req.state.as_deref());
    Redirect::to(&authz::append_iss(&url, &provider.issuer)).into_response()
}

/// Whether this request is for the MCP resource. A `resource` naming
/// anything else is refused; a dynamically registered client is always
/// bound to the MCP resource, even when it omits the parameter.
pub(crate) async fn agent_flow_target(
    provider: &super::OidcProviderConfig,
    req: &AuthorizeRequest,
    client: &super::types::OidcClient,
) -> Result<bool, String> {
    let Some(mcp) = provider.mcp.as_ref() else {
        return match req.resource {
            Some(_) => Err("resource indicators are not supported here".to_string()),
            None => Ok(false),
        };
    };
    match req.resource.as_deref() {
        Some(r) if mcp.is_resource(r) => Ok(true),
        Some(_) => Err("unknown resource".to_string()),
        None => super::mcp::is_dynamic_client(provider, &client.client_id)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "registration lookup");
                "client lookup failed".to_string()
            }),
    }
}

/// Agent flow: always ask the owner (each approval names or picks an
/// agent), with the request parked in the resume cookie.
async fn agent_authorize(
    ctx: AuthCtx,
    headers: &HeaderMap,
    req: AuthorizeRequest,
    client: super::types::OidcClient,
    scopes: Vec<String>,
    may_redirect: bool,
    notice: &authz::LoginNotice,
) -> Response {
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return server_misconfigured("oidc_provider is not enabled");
    };
    let Some(mcp) = provider.mcp.as_ref() else {
        return server_misconfigured("mcp is not enabled");
    };
    let scopes = match super::mcp::grant::resolve_scopes(&scopes.join(" "), mcp) {
        Ok(s) => s,
        Err(e) if may_redirect => return redirect_error(provider, &req, "invalid_scope", &e),
        Err(e) => return error_html(StatusCode::BAD_REQUEST, &e),
    };
    let session = match parse_cookie(headers, crate::session::SESSION_COOKIE) {
        Some(sid) => ctx
            .sessions
            .get(&sid)
            .await
            .ok()
            .flatten()
            .filter(|s| s.expires_at > now_secs()),
        None => None,
    };
    let Some(session) = session else {
        let original = rebuild_authorize_url(&ctx, &req);
        return Redirect::to(&authz::login_url(&original, notice)).into_response();
    };
    let resume = encode_resume(&req);
    let mut response = super::mcp::consent::render_for_authorize(
        &ctx, &client, &req, &session, &scopes, &resume, None,
    )
    .await;
    if let Ok(value) = resume_set_cookie(provider, &resume).parse() {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

/// Branch of [`authorize_get`] for the validated path. Resolves the
/// session cookie; if no live session, redirects to `/auth/login`. If
/// authenticated, mints either the consent page or the code directly.
async fn authorize_post_validate(
    ctx: AuthCtx,
    headers: &HeaderMap,
    req: AuthorizeRequest,
    client: super::types::OidcClient,
    scopes: Vec<String>,
    notice: &authz::LoginNotice,
) -> Response {
    // Resolve the session cookie.
    let session_id = parse_cookie(headers, crate::session::SESSION_COOKIE);
    let session = match session_id {
        Some(sid) => match ctx.sessions.get(&sid).await {
            Ok(Some(s)) if s.expires_at > now_secs() => Some(s),
            _ => None,
        },
        None => None,
    };

    // No session → redirect to login with the original URL stashed.
    let Some(session) = session else {
        let original = rebuild_authorize_url(&ctx, &req);
        return Redirect::to(&authz::login_url(&original, notice)).into_response();
    };

    // Authenticated. Decide whether consent is required.
    let provider = match ctx.oidc_provider.as_ref() {
        Some(p) => p,
        None => return server_misconfigured("oidc_provider is not enabled"),
    };

    if org_consent::wants_org(&scopes) {
        return org_consent::authorize(
            &ctx,
            headers,
            req,
            &client,
            scopes,
            &session.user_id,
            &session.csrf_token,
        )
        .await;
    }

    let needs_consent = if !client.require_consent {
        false
    } else {
        // Skip consent when the user has previously granted these (or
        // wider) scopes for this client.
        match provider
            .consents
            .get(&session.user_id, &client.client_id)
            .await
        {
            Ok(Some(grant)) => !scopes_already_granted(&scopes, &grant.scopes),
            _ => true,
        }
    };

    if needs_consent {
        let resume = encode_resume(&req);
        let signed = signed_resume(&session.csrf_token, &resume);
        let page = ConsentPage {
            client_name: &client.name,
            issuer: &provider.issuer,
            scopes: &scopes,
            csrf_token: &session.csrf_token,
            resume_token: &signed,
        };
        let owner = super::mcp::consent::owner_label(&ctx, &session.user_id).await;
        let mut response = page.response(owner.as_deref(), None, None);
        // Set the resume cookie so the consent POST can rebuild the
        // authorize request without trusting form payload alone.
        if let Ok(value) = resume_set_cookie(provider, &resume).parse() {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
        return response;
    }

    // No consent required — issue the code.
    issue_authorization_code(&ctx, req, &session.user_id, scopes, None).await
}

/// Common path: build + persist an [`AuthorizationCode`] row, then
/// 302 the user back to the consumer's `redirect_uri`.
pub(crate) async fn issue_authorization_code(
    ctx: &AuthCtx,
    req: AuthorizeRequest,
    user_id: &str,
    scopes: Vec<String>,
    org_id: Option<String>,
) -> Response {
    let provider = match ctx.oidc_provider.as_ref() {
        Some(p) => p,
        None => return server_misconfigured("oidc_provider is not enabled"),
    };
    let code = authz::build_code(user_id, &req, scopes);
    if let Err(e) = provider.codes.create_bound(&code, org_id.as_deref()).await {
        return server_error_html(&format!("persist authorization code: {e}"));
    }
    let redirect = authz::redirect_with_code(&req.redirect_uri, &code.code, req.state.as_deref());
    Redirect::to(&authz::append_iss(&redirect, &provider.issuer)).into_response()
}

/// Reconstruct the original `/authorize` URL so the post-login flow
/// can resume. We use the OIDC provider's issuer as the base.
fn rebuild_authorize_url(ctx: &AuthCtx, req: &AuthorizeRequest) -> String {
    let issuer = ctx
        .oidc_provider
        .as_ref()
        .map(|p| p.issuer.as_str())
        .unwrap_or("");
    let mut url = format!(
        "{issuer}/authorize?response_type={}",
        url_encode(&req.response_type)
    );
    url.push_str(&format!("&client_id={}", url_encode(&req.client_id)));
    url.push_str(&format!("&redirect_uri={}", url_encode(&req.redirect_uri)));
    url.push_str(&format!("&scope={}", url_encode(&req.scope)));
    if let Some(s) = &req.state {
        url.push_str(&format!("&state={}", url_encode(s)));
    }
    if let Some(n) = &req.nonce {
        url.push_str(&format!("&nonce={}", url_encode(n)));
    }
    if let Some(c) = &req.code_challenge {
        url.push_str(&format!("&code_challenge={}", url_encode(c)));
    }
    if let Some(m) = &req.code_challenge_method {
        url.push_str(&format!("&code_challenge_method={}", url_encode(m)));
    }
    if let Some(prompt) = &req.prompt {
        url.push_str(&format!("&prompt={}", url_encode(prompt)));
    }
    if let Some(r) = &req.resource {
        url.push_str(&format!("&resource={}", url_encode(r)));
    }
    url
}

// =====================================================================
//   /authorize/consent
// =====================================================================

/// `POST /authorize/consent` — user clicked Allow / Deny on the consent
/// page. We rebuild the original `AuthorizeRequest` from the resume
/// cookie, persist the consent (on Allow), then issue the code or the
/// `error=access_denied` redirect.
pub async fn consent_post(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Form(form): Form<org_consent::ConsentForm>,
) -> Response {
    let (submission, org) = (form.base, form.org);
    let provider = match ctx.oidc_provider.as_ref() {
        Some(p) => p,
        None => return server_misconfigured("oidc_provider is not enabled"),
    };

    // CSRF first: the session's token also keys the signed form resume
    // below, so authentication precedes any resume handling.
    let session = match parse_cookie(&headers, crate::session::SESSION_COOKIE) {
        Some(sid) => ctx.sessions.get(&sid).await.ok().flatten(),
        None => None,
    };
    let Some(session) = session else {
        return error_html(StatusCode::UNAUTHORIZED, "no active session");
    };
    if !bool::from(
        session
            .csrf_token
            .as_bytes()
            .ct_eq(submission.csrf_token.as_bytes()),
    ) {
        return error_html(StatusCode::FORBIDDEN, "csrf mismatch");
    }
    // Resume payload: the cookie when present (the form token must then
    // match it, signed or raw — a cookie overwritten by a later authorize
    // navigation must not be approved), otherwise the HMAC-signed form
    // token alone, for browsers that drop the cookie between render and
    // POST. Both present but disagreeing is refused.
    let cookie_resume = parse_cookie(&headers, resume_cookie(provider).0);
    let signed = verify_signed_resume(&session.csrf_token, &submission.resume_token);
    let resume = match (cookie_resume, signed) {
        (Some(c), Some(f)) if c == f => c,
        (Some(c), _) if bool::from(c.as_bytes().ct_eq(submission.resume_token.as_bytes())) => c,
        (Some(_), _) => {
            return error_html(
                StatusCode::BAD_REQUEST,
                "this approval no longer matches the request it showed",
            );
        }
        (None, Some(f)) => f,
        (None, None) => {
            return error_html(StatusCode::BAD_REQUEST, "consent flow has no resume state");
        }
    };
    let req = match decode_resume(&resume) {
        Some(r) => r,
        None => {
            return error_html(
                StatusCode::BAD_REQUEST,
                "consent resume payload is malformed",
            );
        }
    };

    let client = match provider.clients.get(&req.client_id).await {
        Ok(Some(c)) if c.redirect_matches(&req.redirect_uri) => c,
        _ => return error_html(StatusCode::BAD_REQUEST, "unknown client or redirect_uri"),
    };
    // Dynamic clients only ever receive agent-subject codes.
    if !matches!(agent_flow_target(provider, &req, &client).await, Ok(false)) {
        return error_html(
            StatusCode::BAD_REQUEST,
            "this client must use agent consent",
        );
    }
    let scopes: Vec<String> = req
        .scope
        .split_whitespace()
        .map(|s| s.to_string())
        .collect();

    if !submission.allowed() {
        // Deny → redirect with error=access_denied.
        return redirect_error(provider, &req, "access_denied", "user denied consent");
    }
    if org_consent::wants_org(&scopes) {
        return org_consent::approve(&ctx, req, &session.user_id, scopes, org.as_deref()).await;
    }

    // Persist the consent grant.
    let grant = ConsentGrant {
        user_id: session.user_id.clone(),
        client_id: client.client_id.clone(),
        scopes: scopes.clone(),
        granted_at: now_secs(),
    };
    if let Err(e) = provider.consents.upsert(&grant).await {
        return server_error_html(&format!("persist consent: {e}"));
    }

    issue_authorization_code(&ctx, req, &session.user_id, scopes, None).await
}

// =====================================================================
//   /token
// =====================================================================

/// `POST /token` — dispatch to `authorization_code` or `refresh_token`.
/// `client_credentials` is reserved (returns `unsupported_grant_type`).
pub async fn token_post(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Form(req): Form<TokenRequest>,
) -> Response {
    let _provider = match ctx.oidc_provider.as_ref() {
        Some(p) => p,
        None => return server_misconfigured("oidc_provider is not enabled"),
    };

    // Authenticate the client (basic / post / none-PKCE).
    let client = match authenticate_client(&ctx, &headers, &req).await {
        Ok(c) => c,
        Err((status, body)) => return (status, Json(body)).into_response(),
    };

    match req.grant_type.as_str() {
        "authorization_code" => grant_authorization_code(&ctx, &client, &req).await,
        "refresh_token" => grant_refresh(&ctx, &client, &req).await,
        super::mcp::DEVICE_CODE_GRANT if client.allows_grant(super::mcp::DEVICE_CODE_GRANT) => {
            super::mcp::device::device_token(&ctx, &client, &req).await
        }
        other => token_err(
            StatusCode::BAD_REQUEST,
            errors::UNSUPPORTED_GRANT_TYPE,
            Some(format!("grant_type {other:?} is not supported")),
        ),
    }
}

/// Authenticate the client — supports `client_secret_basic`,
/// `client_secret_post`, or PKCE-only `none`. Returns either the loaded
/// client row or a wire-shaped error tuple.
async fn authenticate_client(
    ctx: &AuthCtx,
    headers: &HeaderMap,
    req: &TokenRequest,
) -> Result<super::types::OidcClient, (StatusCode, TokenErrorBody)> {
    let provider = ctx.oidc_provider.as_ref().ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            err_body(errors::SERVER_ERROR, None),
        )
    })?;

    // Basic header: "Basic base64(client_id:client_secret)".
    let basic = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Basic "))
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("basic "))
        })
        .and_then(|enc| data_encoding::BASE64.decode(enc.as_bytes()).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|s| {
            let (id, secret) = s.split_once(':')?;
            Some((id.to_string(), secret.to_string()))
        });

    let (client_id, presented_secret) = match (basic, &req.client_id) {
        (Some((id, secret)), _) => (id, Some(secret)),
        (None, Some(id)) => (id.clone(), req.client_secret.clone()),
        (None, None) => {
            return Err((
                StatusCode::UNAUTHORIZED,
                err_body(errors::INVALID_CLIENT, Some("client_id missing".into())),
            ));
        }
    };

    let client = match super::mcp::lookup_client(provider, &client_id).await {
        Ok(Some(c)) => c,
        _ => {
            return Err((
                StatusCode::UNAUTHORIZED,
                err_body(errors::INVALID_CLIENT, Some("unknown client".into())),
            ));
        }
    };

    match client.token_endpoint_auth_method {
        super::types::TokenAuthMethod::None => {
            // Public PKCE-only client — no shared secret.
            Ok(client)
        }
        super::types::TokenAuthMethod::ClientSecretBasic
        | super::types::TokenAuthMethod::ClientSecretPost => {
            let presented = presented_secret
                .as_deref()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let stored = client.client_secret_hash.as_deref().unwrap_or("");
            if !verify_client_secret(&presented, stored) {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    err_body(errors::INVALID_CLIENT, Some("bad secret".into())),
                ));
            }
            Ok(client)
        }
        super::types::TokenAuthMethod::PrivateKeyJwt => {
            // Reserved for v0.2.0+; reject for now.
            Err((
                StatusCode::BAD_REQUEST,
                err_body(
                    errors::INVALID_CLIENT,
                    Some("private_key_jwt not yet supported".into()),
                ),
            ))
        }
    }
}

/// Constant-time secret check. The stored hash is either an Argon2 PHC
/// string (`$argon2id$...`) or — for the simpler v0.2.0 surface — the
/// plaintext secret. We try Argon2 first and fall back to bytewise
/// compare so the migration path to PHC-only doesn't require a flag-day.
fn verify_client_secret(presented: &str, stored: &str) -> bool {
    if stored.starts_with("$argon2") {
        let hasher = crate::password::PasswordHasher::default();
        return hasher.verify(presented, stored).unwrap_or(false);
    }
    // Plaintext fallback — constant-time bytewise compare.
    let a = presented.as_bytes();
    let b = stored.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// `authorization_code` grant — consume the code, verify PKCE, mint
/// id_token + access_token (+ optionally refresh_token), record the
/// SSO session row.
async fn grant_authorization_code(
    ctx: &AuthCtx,
    client: &super::types::OidcClient,
    req: &TokenRequest,
) -> Response {
    let provider = match ctx.oidc_provider.as_ref() {
        Some(p) => p,
        None => {
            return token_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                errors::SERVER_ERROR,
                None,
            );
        }
    };
    let Some(code_str) = req.code.as_deref() else {
        return token_err(
            StatusCode::BAD_REQUEST,
            errors::INVALID_REQUEST,
            Some("code is required".into()),
        );
    };
    let (consumed, code_org) = match provider.codes.consume_bound(code_str).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return token_err(
                StatusCode::BAD_REQUEST,
                errors::INVALID_GRANT,
                Some("code is unknown or already used".into()),
            );
        }
        Err(e) => {
            return token_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                errors::SERVER_ERROR,
                Some(format!("consume code: {e}")),
            );
        }
    };
    if consumed.expires_at <= now_secs() {
        return token_err(
            StatusCode::BAD_REQUEST,
            errors::INVALID_GRANT,
            Some("code expired".into()),
        );
    }
    if consumed.client_id != client.client_id {
        return token_err(
            StatusCode::BAD_REQUEST,
            errors::INVALID_GRANT,
            Some("code does not belong to this client".into()),
        );
    }
    if let Some(redirect) = &req.redirect_uri
        && redirect != &consumed.redirect_uri
    {
        return token_err(
            StatusCode::BAD_REQUEST,
            errors::INVALID_GRANT,
            Some("redirect_uri mismatch".into()),
        );
    }
    if consumed.code_challenge.is_empty()
        && client.token_endpoint_auth_method == super::types::TokenAuthMethod::None
    {
        return token_err(
            StatusCode::BAD_REQUEST,
            errors::INVALID_GRANT,
            Some("public clients must use PKCE".into()),
        );
    }
    // PKCE verify (S256 only — challenge_method always normalised).
    if !consumed.code_challenge.is_empty() {
        let verifier = req.code_verifier.as_deref().unwrap_or("");
        if !tok::verify_pkce_s256(verifier, &consumed.code_challenge) {
            return token_err(
                StatusCode::BAD_REQUEST,
                errors::INVALID_GRANT,
                Some("PKCE verifier mismatch".into()),
            );
        }
    }

    if super::mcp::grant::is_agent_subject(&consumed.user_id) {
        if let Some(r) = &req.resource
            && !provider.mcp.as_ref().is_some_and(|m| m.is_resource(r))
        {
            return token_err(
                StatusCode::BAD_REQUEST,
                "invalid_target",
                Some("code was issued for a different resource".into()),
            );
        }
        if let Some(transfer) = &consumed.custody_transfer {
            let Some(store) = ctx.agent_identity.as_ref() else {
                return token_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    errors::SERVER_ERROR,
                    None,
                );
            };
            if let Err(msg) = super::mcp::grant::complete_transfer(
                ctx,
                store.as_ref(),
                transfer,
                &consumed.user_id,
                &client.client_id,
            )
            .await
            {
                return token_err(
                    StatusCode::BAD_REQUEST,
                    errors::INVALID_GRANT,
                    Some(msg.into()),
                );
            }
            let issued =
                super::mcp::grant::issue_tokens(ctx, client, &consumed.user_id, &consumed.scopes)
                    .await;
            if !issued.status().is_success() {
                let mut response = token_err(
                    issued.status(),
                    errors::SERVER_ERROR,
                    Some(
                        "the agent was moved to engine custody but token issuance failed; \
                         connect again"
                            .into(),
                    ),
                );
                response.extensions_mut().insert(crate::error::PublicDetail);
                return response;
            }
            return issued;
        }
        return super::mcp::grant::issue_tokens(ctx, client, &consumed.user_id, &consumed.scopes)
            .await;
    }
    if req.resource.is_some() {
        return token_err(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            Some("code was not issued for a resource".into()),
        );
    }

    issue_token_pair(
        ctx,
        client,
        &consumed.user_id,
        &consumed.scopes,
        consumed.nonce.as_deref(),
        code_org.as_deref(),
    )
    .await
}

/// `refresh_token` grant — verify, rotate (revoke old, mint new), mint
/// fresh access + id token. Replay → revoke every refresh token for the
/// user (OAuth 2.1 replay-detection nuke).
async fn grant_refresh(
    ctx: &AuthCtx,
    client: &super::types::OidcClient,
    req: &TokenRequest,
) -> Response {
    let provider = match ctx.oidc_provider.as_ref() {
        Some(p) => p,
        None => {
            return token_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                errors::SERVER_ERROR,
                None,
            );
        }
    };
    let Some(presented) = req.refresh_token.as_deref() else {
        return token_err(
            StatusCode::BAD_REQUEST,
            errors::INVALID_REQUEST,
            Some("refresh_token is required".into()),
        );
    };
    let hash = tok::hash_refresh_token(presented);
    let (row, refresh_org) = match provider.refresh.get_bound(&hash).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return token_err(
                StatusCode::BAD_REQUEST,
                errors::INVALID_GRANT,
                Some("refresh_token unknown".into()),
            );
        }
        Err(e) => {
            return token_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                errors::SERVER_ERROR,
                Some(format!("refresh lookup: {e}")),
            );
        }
    };
    if row.revoked {
        // Replay detected — revoke every token belonging to this user.
        let _ = provider.refresh.revoke_for_user(&row.user_id).await;
        return token_err(
            StatusCode::BAD_REQUEST,
            errors::INVALID_GRANT,
            Some("refresh_token revoked (replay detected)".into()),
        );
    }
    if row.expires_at <= now_secs() {
        return token_err(
            StatusCode::BAD_REQUEST,
            errors::INVALID_GRANT,
            Some("refresh_token expired".into()),
        );
    }
    if row.client_id != client.client_id {
        return token_err(
            StatusCode::BAD_REQUEST,
            errors::INVALID_GRANT,
            Some("refresh_token client mismatch".into()),
        );
    }
    match provider.refresh.revoke(&hash).await {
        Ok(true) => {}
        Ok(false) => {
            let _ = provider.refresh.revoke_for_user(&row.user_id).await;
            return token_err(
                StatusCode::BAD_REQUEST,
                errors::INVALID_GRANT,
                Some("refresh_token revoked (replay detected)".into()),
            );
        }
        Err(e) => {
            return token_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                errors::SERVER_ERROR,
                Some(format!("revoke old refresh: {e}")),
            );
        }
    }
    if super::mcp::grant::is_agent_subject(&row.user_id) {
        if let Some(r) = &req.resource
            && !provider.mcp.as_ref().is_some_and(|m| m.is_resource(r))
        {
            return token_err(
                StatusCode::BAD_REQUEST,
                "invalid_target",
                Some("refresh token was issued for a different resource".into()),
            );
        }
        if let Some(m) = provider.mcp.as_ref()
            && super::mcp::grant::resolve_scopes(&row.scopes.join(" "), m).is_err()
        {
            return token_err(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                Some("refresh token carries a scope this resource no longer offers".into()),
            );
        }
        return super::mcp::grant::issue_tokens(ctx, client, &row.user_id, &row.scopes).await;
    }
    issue_token_pair(
        ctx,
        client,
        &row.user_id,
        &row.scopes,
        None,
        refresh_org.as_deref(),
    )
    .await
}

/// Mint id_token + access_token + refresh_token (when `offline_access`
/// or refresh-token grant in the client's allow-list) and record the
/// SSO session row. Common path for both `authorization_code` and
/// `refresh_token` grants.
async fn issue_token_pair(
    ctx: &AuthCtx,
    client: &super::types::OidcClient,
    user_id: &str,
    scopes: &[String],
    nonce: Option<&str>,
    org_id: Option<&str>,
) -> Response {
    let provider = match ctx.oidc_provider.as_ref() {
        Some(p) => p,
        None => {
            return token_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                errors::SERVER_ERROR,
                None,
            );
        }
    };
    let org = match org_consent::bound_org(ctx, user_id, scopes, org_id).await {
        Ok(o) => o,
        Err(org_consent::Unbound::Lookup(e)) => {
            return token_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                errors::SERVER_ERROR,
                Some(format!("org membership: {e}")),
            );
        }
        Err(_) => {
            return token_err(
                StatusCode::BAD_REQUEST,
                errors::INVALID_GRANT,
                Some("the grant is not bound to an Org the user belongs to".into()),
            );
        }
    };
    let user = match ctx.users.get_user_by_id(user_id).await {
        Ok(Some(u)) => Some(u),
        _ => None,
    };
    let email = user.as_ref().and_then(|u| u.email.clone());
    let email_verified = user.as_ref().map(|u| u.email_verified).unwrap_or(false);
    let display_name = user.as_ref().and_then(|u| u.display_name.clone());

    let sid = tok::mint_sid();

    let mut id_claims = tok::build_id_token_claims(
        &provider.issuer,
        user_id,
        &client.client_id,
        &sid,
        scopes,
        nonce,
        email.as_deref(),
        email_verified,
        display_name.as_deref(),
    );
    let mut access_claims =
        tok::build_access_token_claims(&provider.issuer, user_id, &client.client_id, &sid, scopes);
    let actor_did = user.as_ref().map(|u| u.did());
    if let Some(org) = &org {
        org_consent::add_claims(&mut id_claims, org, actor_did.as_deref());
        org_consent::add_claims(&mut access_claims, org, actor_did.as_deref());
    }

    let jwt = match ctx.jwt.as_ref() {
        Some(j) => j,
        None => {
            return token_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                errors::SERVER_ERROR,
                Some("jwt not configured".into()),
            );
        }
    };
    let id_token = match jwt.issue(&id_claims) {
        Ok(t) => t,
        Err(e) => {
            return token_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                errors::SERVER_ERROR,
                Some(format!("sign id_token: {e}")),
            );
        }
    };
    let access_token = match jwt.issue(&access_claims) {
        Ok(t) => t,
        Err(e) => {
            return token_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                errors::SERVER_ERROR,
                Some(format!("sign access_token: {e}")),
            );
        }
    };

    // Refresh token issued when the client allows refresh_token grant
    // OR `offline_access` is in the requested scopes.
    let issue_refresh =
        client.allows_grant("refresh_token") || scopes.iter().any(|s| s == "offline_access");
    let refresh_token = if issue_refresh {
        let plaintext = tok::mint_refresh_token();
        let row = tok::build_refresh_row(user_id, &client.client_id, scopes, &plaintext);
        let bound = org.as_ref().map(|o| o.id.as_str());
        if let Err(e) = provider.refresh.create_bound(&row, bound).await {
            return token_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                errors::SERVER_ERROR,
                Some(format!("persist refresh: {e}")),
            );
        }
        Some(plaintext)
    } else {
        None
    };

    // Record SSO session — back-channel logout fans out from this row.
    let oidc_session = OidcSession {
        sid: sid.clone(),
        user_id: user_id.to_string(),
        client_id: client.client_id.clone(),
        assay_session_id: None,
        issued_at: now_secs(),
        backchannel_logout_uri: client.backchannel_logout_uri.clone(),
    };
    if let Err(e) = provider.sessions.create(&oidc_session).await {
        tracing::warn!(?e, "failed to record SSO session — continuing");
    }

    let response = TokenResponse {
        access_token,
        token_type: "Bearer",
        expires_in: tok::ACCESS_TOKEN_LIFETIME_SECS as i64,
        id_token,
        refresh_token,
        scope: scopes.join(" "),
    };
    (StatusCode::OK, Json(response)).into_response()
}

// =====================================================================
//   /userinfo
// =====================================================================

/// `GET/POST /userinfo` — bearer access_token + scope-filtered claims.
pub async fn userinfo_get(State(ctx): State<AuthCtx>, headers: HeaderMap) -> Response {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(userinfo::parse_bearer);
    let Some(token) = bearer else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid_token"})),
        )
            .into_response();
    };
    let jwt = match ctx.jwt.as_ref() {
        Some(j) => j,
        None => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "server_error"})),
            )
                .into_response();
        }
    };
    let data = match jwt.verify_provider_token::<ProviderAccessTokenClaims>(token) {
        Ok(d) if d.claims.is_provider_access_token() => d,
        Err(_) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "invalid_token"})),
            )
                .into_response();
        }
        Ok(_) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "invalid_token"})),
            )
                .into_response();
        }
    };
    let user = match ctx.users.get_user_by_id(&data.claims.claims.sub).await {
        Ok(Some(u)) => u,
        _ => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "invalid_token"})),
            )
                .into_response();
        }
    };
    let scopes = data.claims.claims.scopes();
    let mut claims = userinfo::build_userinfo(&user, &scopes);
    let bound = jwt
        .verify_provider_token::<org_consent::OrgClaim>(token)
        .map(|d| d.claims.org_id)
        .unwrap_or_default();
    match org_consent::bound_org(&ctx, &user.id, &scopes, bound.as_deref()).await {
        Ok(Some(org)) => org_consent::add_claims(&mut claims, &org, Some(&user.did())),
        Ok(None) => {}
        Err(_) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "invalid_token"})),
            )
                .into_response();
        }
    }
    (StatusCode::OK, Json(claims)).into_response()
}

// =====================================================================
//   /revoke
// =====================================================================

/// `POST /revoke` — RFC 7009. Always returns 200 (per spec).
pub async fn revoke_post(State(ctx): State<AuthCtx>, Form(req): Form<RevokeRequest>) -> Response {
    if let Some(provider) = ctx.oidc_provider.as_ref() {
        // Try as a refresh token (the one we can actually revoke).
        let hash = tok::hash_refresh_token(&req.token);
        let _ = provider.refresh.revoke(&hash).await;
    }
    StatusCode::OK.into_response()
}

// =====================================================================
//   /introspect
// =====================================================================

/// `POST /introspect` — RFC 7662. Validates client auth then returns
/// `{active, ...}` for known/active tokens or `{active: false}` for
/// anything else.
pub async fn introspect_post(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Form(body): Form<IntrospectRequest>,
) -> Response {
    // Require client auth — synthesise a TokenRequest so the existing
    // helper does the parsing work.
    let synth = TokenRequest {
        grant_type: String::new(),
        ..Default::default()
    };
    let caller = match authenticate_client(&ctx, &headers, &synth).await {
        Ok(c) => c,
        Err(_) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(IntrospectResponse::inactive()),
            )
                .into_response();
        }
    };
    // A public client proves nothing about itself, so it may only see
    // tokens issued to it.
    let may_see = |token_client: &str| {
        caller.token_endpoint_auth_method != super::types::TokenAuthMethod::None
            || token_client == caller.client_id
    };

    let jwt = match ctx.jwt.as_ref() {
        Some(j) => j,
        None => return (StatusCode::OK, Json(IntrospectResponse::inactive())).into_response(),
    };

    // Try as an access_token JWT first.
    if let Ok(data) = jwt.verify_provider_token::<ProviderAccessTokenClaims>(&body.token)
        && data.claims.is_provider_access_token()
        && may_see(&data.claims.claims.client_id)
    {
        let claims = data.claims.claims;
        let resp = IntrospectResponse {
            active: true,
            client_id: Some(claims.client_id.clone()),
            username: Some(claims.sub.clone()),
            scope: Some(claims.scope.clone()),
            exp: Some(claims.exp),
            sub: Some(claims.sub.clone()),
            aud: Some(claims.aud.clone()),
            iat: Some(claims.iat),
            token_type: Some("Bearer".into()),
        };
        return (StatusCode::OK, Json(resp)).into_response();
    }

    // Not a JWT — try as an opaque refresh_token.
    if let Some(provider) = ctx.oidc_provider.as_ref() {
        let hash = tok::hash_refresh_token(&body.token);
        if let Ok(Some(row)) = provider.refresh.get(&hash).await
            && !row.revoked
            && row.expires_at > now_secs()
            && may_see(&row.client_id)
        {
            let resp = IntrospectResponse {
                active: true,
                client_id: Some(row.client_id.clone()),
                username: Some(row.user_id.clone()),
                scope: Some(row.scopes.join(" ")),
                exp: Some(row.expires_at as i64),
                sub: Some(row.user_id),
                aud: Some(row.client_id),
                iat: Some(row.issued_at as i64),
                token_type: Some("Bearer".into()),
            };
            return (StatusCode::OK, Json(resp)).into_response();
        }
    }

    (StatusCode::OK, Json(IntrospectResponse::inactive())).into_response()
}

// =====================================================================
//   /logout
// =====================================================================

/// Logout query params per OIDC RP-Initiated Logout 1.0.
#[derive(Deserialize)]
pub struct LogoutQuery {
    pub id_token_hint: Option<String>,
    pub post_logout_redirect_uri: Option<String>,
    pub state: Option<String>,
}

/// `GET /logout` — revoke the assay session, then redirect (or render).
pub async fn logout_get(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Query(q): Query<LogoutQuery>,
) -> Response {
    if let Some(sid) = parse_cookie(&headers, crate::session::SESSION_COOKIE) {
        let _ = ctx.sessions.delete(&sid).await;
        // Fan out back-channel logout to every SSO session linked to
        // this assay session (best-effort).
        if let Some(provider) = ctx.oidc_provider.as_ref() {
            if let Ok(rows) = provider.sessions.list_by_assay_session(&sid).await {
                for row in rows {
                    if let Some(uri) = row.backchannel_logout_uri {
                        // Fire-and-forget: spawn a task per URI so the
                        // logout redirect doesn't block on slow clients.
                        tokio::spawn(async move {
                            let client = reqwest::Client::new();
                            let _ = client
                                .post(&uri)
                                .form(&[("logout_token", "stub")])
                                .timeout(std::time::Duration::from_secs(5))
                                .send()
                                .await;
                        });
                    }
                }
            }
            let _ = provider.sessions.delete_by_assay_session(&sid).await;
        }
    }
    let _ = q.id_token_hint;
    let _ = q.state;
    let target = q
        .post_logout_redirect_uri
        .unwrap_or_else(|| "/".to_string());
    let mut response = Redirect::to(&target).into_response();
    // Clear the session cookie.
    if let Ok(value) = format!(
        "{}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0",
        crate::session::SESSION_COOKIE
    )
    .parse()
    {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

// =====================================================================
//   /oidc/upstream/{slug}/start + /callback
// =====================================================================

/// Query for the federation start route.
#[derive(Deserialize)]
pub struct UpstreamStartQuery {
    pub return_to: Option<String>,
    pub invite_code: Option<String>,
}

/// `GET /oidc/upstream/{slug}/start` — kick off federated login.
pub async fn upstream_start(
    State(ctx): State<AuthCtx>,
    Path(slug): Path<String>,
    Query(q): Query<UpstreamStartQuery>,
) -> Response {
    let provider = match ctx.oidc_provider.as_ref() {
        Some(p) => p,
        None => return server_misconfigured("oidc_provider is not enabled"),
    };
    let registry = match ctx.oidc.as_ref() {
        Some(r) => r,
        None => return server_misconfigured("oidc client registry is not enabled"),
    };
    let started = match super::federation::start_upstream_login(
        registry,
        &provider.upstream_states,
        &slug,
        validate_return_to(
            q.return_to,
            &provider.public_url,
            &provider.allowed_return_origins,
        ),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            return error_html(StatusCode::BAD_REQUEST, &format!("upstream start: {e}"));
        }
    };
    let mut response = Redirect::to(&started.redirect_url).into_response();
    if let Ok(value) = build_binding_cookie(&started.binding_token, &provider.public_url).parse() {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    if let Some(code) = q
        .invite_code
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        && let Ok(value) = build_signup_invite_cookie(code, &provider.public_url).parse()
    {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

/// Query for the federation callback. `iss` is RFC 9207; lenient
/// (warn-on-missing, reject-on-mismatch).
#[derive(Deserialize)]
pub struct UpstreamCallbackQuery {
    pub code: String,
    pub state: String,
    pub iss: Option<String>,
}

/// `GET /oidc/upstream/{slug}/callback` — finish federated login.
pub async fn upstream_callback(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Path(_slug): Path<String>,
    Query(q): Query<UpstreamCallbackQuery>,
) -> Response {
    let provider = match ctx.oidc_provider.as_ref() {
        Some(p) => p,
        None => return server_misconfigured("oidc_provider is not enabled"),
    };
    let registry = match ctx.oidc.as_ref() {
        Some(r) => r,
        None => return server_misconfigured("oidc client registry is not enabled"),
    };
    let binding_token = parse_cookie(&headers, UPSTREAM_BINDING_COOKIE);
    let signup_invite = parse_cookie(&headers, UPSTREAM_SIGNUP_INVITE_COOKIE);
    let info = match super::federation::complete_upstream_login(
        registry,
        &provider.upstream_states,
        &q.code,
        &q.state,
        binding_token.as_deref(),
        q.iss.as_deref(),
    )
    .await
    {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!(error = %e, "upstream sign-in could not be completed");
            let mut response = error_html(
                StatusCode::BAD_REQUEST,
                "This sign-in could not be finished. Start again from the sign-in page.",
            );
            append_clear_binding_cookie(&mut response, &provider.public_url);
            return response;
        }
    };
    if let Some(linked) = super::upstream::link::intercept(&ctx, &headers, &q.state, &info).await {
        return linked;
    }

    // Look up or create the local user. Two regimes:
    //   auto_provision=true  → first sign-in for an upstream subject
    //                          creates an `auth.users` row from the
    //                          upstream claims (legacy / open-signup).
    //   auto_provision=false → invite-only. Look up by email; if no
    //                          row exists, return 403 — operators
    //                          pre-populate `auth.users` via the admin
    //                          API or the sysops `/auth/users` page.
    let user = match ctx
        .users
        .get_user_by_upstream(&info.provider_slug, &info.subject)
        .await
    {
        Ok(Some(u)) => u,
        Ok(None) => {
            let existing = if provider.auto_provision {
                use super::upstream::email_claim::{EmailOwner, resolve_email_owner};
                let upstream = super::upstream::email_claim::Upstream {
                    provider: &info.provider_slug,
                    subject: &info.subject,
                    email: info.email.as_deref(),
                    email_verified: info.email_verified,
                    trust_email: info.trust_email,
                };
                match resolve_email_owner(&ctx, &upstream, now_secs()).await {
                    Ok(EmailOwner::Nobody) => None,
                    Ok(EmailOwner::Link(u)) => Some(u),
                    Ok(EmailOwner::Refuse(reason)) => {
                        let mut response = error_html(StatusCode::FORBIDDEN, reason.page());
                        append_clear_binding_cookie(&mut response, &provider.public_url);
                        return response;
                    }
                    Err(e) => {
                        let mut response = sign_in_failed("upstream account match", &e);
                        append_clear_binding_cookie(&mut response, &provider.public_url);
                        return response;
                    }
                }
            } else {
                // Invite-only lookup keyed on email. The upstream MUST
                // return one AND mark it verified — an attacker who
                // controls an upstream IdP that accepts unverified
                // email could otherwise claim an invited address and
                // link their upstream subject to the pre-created
                // local user.
                let email = match info.email.as_deref() {
                    Some(e) if !e.is_empty() => e,
                    _ => {
                        let mut response = error_html(
                            StatusCode::FORBIDDEN,
                            "upstream did not return an email claim; \
                             cannot match against the access list.",
                        );
                        append_clear_binding_cookie(&mut response, &provider.public_url);
                        return response;
                    }
                };
                if !info.email_verified {
                    let mut response = error_html(
                        StatusCode::FORBIDDEN,
                        "upstream returned an unverified email; \
                         cannot match against the access list. Verify \
                         the address with the upstream provider first.",
                    );
                    append_clear_binding_cookie(&mut response, &provider.public_url);
                    return response;
                }
                if !info.trust_email {
                    use super::upstream::email_claim::Refusal;
                    let mut response =
                        error_html(StatusCode::FORBIDDEN, Refusal::UntrustedProvider.page());
                    append_clear_binding_cookie(&mut response, &provider.public_url);
                    return response;
                }
                match ctx.users.get_user_by_email(email).await {
                    Ok(Some(u)) => Some(u),
                    Ok(None) => {
                        let mut response = error_html(
                            StatusCode::FORBIDDEN,
                            &format!(
                                "You signed in as {email}, but that account is \
                                 not yet authorised for this app. If you believe \
                                 this is a mistake, ask an administrator to invite \
                                 you."
                            ),
                        );
                        append_clear_binding_cookie(&mut response, &provider.public_url);
                        return response;
                    }
                    Err(e) => {
                        let mut response = sign_in_failed("user lookup by email", &e);
                        append_clear_binding_cookie(&mut response, &provider.public_url);
                        return response;
                    }
                }
            };
            let user = if let Some(u) = existing {
                u
            } else {
                let id = format!(
                    "usr_{}",
                    data_encoding::BASE64URL_NOPAD.encode(&random_bytes::<16>())
                );
                // Only an email this upstream is trusted to vouch for is held:
                // any other would block, or later claim, the real owner's.
                let vouched = info.email_verified && info.trust_email;
                let email = info.email.clone().filter(|e| vouched && !e.is_empty());
                let user = crate::store::User {
                    id: id.clone(),
                    email_verified: email.is_some(),
                    email,
                    display_name: info.display_name.clone(),
                    created_at: now_secs(),
                    did_slug: None,
                };
                if let Err(e) = ctx.users.create_user(&user).await {
                    let mut response = sign_in_failed("create user", &e);
                    append_clear_binding_cookie(&mut response, &provider.public_url);
                    return response;
                }
                if provider.upstream_signup_invite_required {
                    let code = signup_invite
                        .as_deref()
                        .map(str::trim)
                        .filter(|c| !c.is_empty());
                    let rejection = match code {
                        Some(code) => redeem_or_reason(&ctx, code, &user.id).await,
                        None => Some("invite_required"),
                    };
                    if let Some(reason) = rejection {
                        let _ = ctx.users.delete_user(&user.id).await;
                        let mut response =
                            invite_required_response(info.return_to.as_deref(), reason);
                        append_clear_binding_cookie(&mut response, &provider.public_url);
                        append_clear_signup_invite_cookie(&mut response, &provider.public_url);
                        return response;
                    }
                }
                crate::signup::provision_new_org(&ctx, &user.id).await;
                user
            };
            if let Err(e) = ctx
                .users
                .link_upstream(&user.id, &info.provider_slug, &info.subject)
                .await
            {
                let mut response = sign_in_failed("link upstream", &e);
                append_clear_binding_cookie(&mut response, &provider.public_url);
                return response;
            }
            user
        }
        Err(e) => {
            let mut response = sign_in_failed("upstream user lookup", &e);
            append_clear_binding_cookie(&mut response, &provider.public_url);
            return response;
        }
    };

    let session = match super::upstream::session::mint_for_upstream(
        &ctx,
        &user.id,
        &info.provider_slug,
        &info.subject,
    )
    .await
    {
        Ok(Some(s)) => s,
        Ok(None) => {
            let mut response = error_html(
                StatusCode::CONFLICT,
                "This account changed while you were signing in. Start again from the sign-in page.",
            );
            append_clear_binding_cookie(&mut response, &provider.public_url);
            return response;
        }
        Err(e) => {
            let mut response = sign_in_failed("create session", &e);
            append_clear_binding_cookie(&mut response, &provider.public_url);
            return response;
        }
    };
    crate::console::devices::record_sign_in(
        &ctx,
        &session.id,
        &user.id,
        crate::console::devices::METHOD_OIDC,
        &headers,
    )
    .await;
    let mut response = Redirect::to(info.return_to.as_deref().unwrap_or("/")).into_response();
    let cookie = crate::session::cookie_for(&session, &provider.public_url);
    if let Ok(value) = cookie.to_string().parse() {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    append_clear_binding_cookie(&mut response, &provider.public_url);
    append_clear_signup_invite_cookie(&mut response, &provider.public_url);
    response
}

/// Build the `Set-Cookie` value for the binding token. Omits `Secure`
/// only when the public URL is `http` to a localhost host (dev rigs).
/// Cookie `Path` for the binding cookie, derived from the OIDC public
/// URL so it matches whatever mount prefix the engine nests the spec
/// router under (typically `/auth`). Hardcoding `/oidc/upstream/` left
/// the cookie unsent on callbacks when the spec router was nested at
/// any prefix other than `/`.
fn binding_cookie_path(public_url: &url::Url) -> String {
    let base = public_url.path().trim_end_matches('/');
    format!("{base}/oidc/upstream/")
}

pub(crate) fn build_binding_cookie(raw: &str, public_url: &url::Url) -> String {
    let secure = !is_plain_http(public_url);
    let secure_attr = if secure { "; Secure" } else { "" };
    let path = binding_cookie_path(public_url);
    format!(
        "{UPSTREAM_BINDING_COOKIE}={raw}; Path={path}; HttpOnly; SameSite=Lax; \
         Max-Age=300{secure_attr}"
    )
}

/// Append a `Set-Cookie: …; Max-Age=0` header to clear the binding
/// cookie. Called on every callback response — the cookie's job ended
/// the moment the callback ran.
pub(crate) fn append_clear_binding_cookie(response: &mut Response, public_url: &url::Url) {
    let path = binding_cookie_path(public_url);
    let cleared =
        format!("{UPSTREAM_BINDING_COOKIE}=; Path={path}; Max-Age=0; HttpOnly; SameSite=Lax");
    if let Ok(value) = cleared.parse() {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

fn build_signup_invite_cookie(code: &str, public_url: &url::Url) -> String {
    let secure_attr = if is_plain_http(public_url) {
        ""
    } else {
        "; Secure"
    };
    format!(
        "{UPSTREAM_SIGNUP_INVITE_COOKIE}={code}; Path={}; HttpOnly; SameSite=Lax; \
         Max-Age=300{secure_attr}",
        binding_cookie_path(public_url)
    )
}

fn append_clear_signup_invite_cookie(response: &mut Response, public_url: &url::Url) {
    let cleared = format!(
        "{UPSTREAM_SIGNUP_INVITE_COOKIE}=; Path={}; Max-Age=0; HttpOnly; SameSite=Lax",
        binding_cookie_path(public_url)
    );
    if let Ok(value) = cleared.parse() {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

fn with_error_param(target: &str, error: &str) -> String {
    with_query_param(target, "error", error)
}

fn with_query_param(target: &str, key: &str, value: &str) -> String {
    let sep = if target.contains('?') { '&' } else { '?' };
    format!("{target}{sep}{key}={value}")
}

/// Redeem `code` for `user_id`; the reason it was refused, as the
/// `error` query value the sign-up page reads, when it was.
async fn redeem_or_reason(ctx: &AuthCtx, code: &str, user_id: &str) -> Option<&'static str> {
    let hash = crate::session::invite_code_hash(code);
    let now = now_secs();
    if ctx
        .users
        .redeem_signup_invite(&hash, user_id, now)
        .await
        .unwrap_or(false)
    {
        return None;
    }
    let invite = ctx.users.get_signup_invite(&hash).await.ok().flatten();
    Some(
        match invite.map(|i| crate::signup::InviteStatus::of(&i, now)) {
            None => "invite_invalid",
            Some(crate::signup::InviteStatus::Used) => "invite_used",
            Some(crate::signup::InviteStatus::Expired) => "invite_expired",
            Some(crate::signup::InviteStatus::Revoked) => "invite_revoked",
            Some(_) => "invite_invalid",
        },
    )
}

fn invite_required_response(return_to: Option<&str>, reason: &str) -> Response {
    let reference = crate::error::log_refusal("upstream sign-in", reason);
    match return_to {
        Some(target) => {
            let target = with_error_param(target, reason);
            let target = with_query_param(&target, "error_reference", &reference);
            Redirect::to(&target).into_response()
        }
        None => error_html(
            StatusCode::FORBIDDEN,
            &format!(
                "A valid invite code is required to create a new account. Reference: {reference}"
            ),
        ),
    }
}

fn is_plain_http(url: &url::Url) -> bool {
    url.scheme() != "https"
}

/// A root-relative target a browser will not re-interpret as another site:
/// no backslash or control character, no empty or dot segments, and no
/// encoded dot, slash or backslash in the path. The same rule is applied to
/// the sign-in and sign-up pages by `same_site_return_to` in
/// `assay-dashboard/src/auth_router.rs`; keep the two in step.
fn is_clean_local_path(s: &str) -> bool {
    if s.len() > 2048 || s.chars().any(|c| c.is_control() || c == '\\') {
        return false;
    }
    let path = &s[..s.find(['?', '#']).unwrap_or(s.len())];
    let lower = path.to_ascii_lowercase();
    if ["%2e", "%2f", "%5c"].iter().any(|e| lower.contains(e)) {
        return false;
    }
    let segments: Vec<&str> = path[1..].split('/').collect();
    let last = segments.len() - 1;
    !segments
        .iter()
        .enumerate()
        .any(|(i, seg)| *seg == "." || *seg == ".." || (seg.is_empty() && i != last))
}

/// Validate the `return_to` parameter passed to `/oidc/upstream/{slug}/start`.
/// Without this check, an attacker can craft a link to the legitimate
/// login surface that, after a successful upstream login, bounces the
/// victim to an attacker-controlled URL (open-redirect).
///
/// Acceptance rules:
///   - `None` / empty → `None`
///   - Path-only same-origin URLs (`/foo`, `/`) → accepted as-is
///   - Absolute URLs whose origin matches `public_url`'s origin → accepted
///   - Everything else (protocol-relative `//evil`, cross-origin
///     `https://evil`, schemes like `javascript:`) → `None`
pub(crate) fn validate_return_to(
    raw: Option<String>,
    public_url: &url::Url,
    allowed_origins: &[String],
) -> Option<String> {
    let s = raw?;
    if s.is_empty() {
        return None;
    }
    // Reject protocol-relative URLs — `//evil/path` resolves to a
    // cross-origin redirect when browsers see it as `<current-scheme>://evil/path`.
    if s.starts_with("//") {
        return None;
    }
    // Accept same-origin path-only redirects.
    if s.starts_with('/') {
        return is_clean_local_path(&s).then_some(s);
    }
    // Accept absolute URLs on our own origin or an operator-allowlisted one.
    match url::Url::parse(&s) {
        Ok(u)
            if u.origin() == public_url.origin()
                || allowed_origins
                    .iter()
                    .any(|o| o.trim_end_matches('/') == u.origin().ascii_serialization()) =>
        {
            Some(s)
        }
        _ => None,
    }
}

// =====================================================================
//   helpers
// =====================================================================

/// Encode the resume payload — base64-url of the JSON-serialised
/// AuthorizeRequest. Symmetric (no signing) — anchored on the
/// HttpOnly cookie + the CSRF token check.
pub(crate) fn encode_resume(req: &AuthorizeRequest) -> String {
    let json = serde_json::to_vec(req).unwrap_or_default();
    data_encoding::BASE64URL_NOPAD.encode(&json)
}

/// Lifetime of the resume cookie. A session cookie (no Max-Age) dies
/// with the browser session, so a webview restarted between the consent
/// render and the POST would lose the flow; ten minutes matches the
/// OAuth challenge lifetime the consent completes within.
pub(crate) const RESUME_COOKIE_MAX_AGE_SECS: u32 = 600;

pub(crate) fn resume_set_cookie(provider: &super::OidcProviderConfig, resume: &str) -> String {
    let (name, secure) = resume_cookie(provider);
    format!(
        "{name}={resume}; Path=/; Max-Age={RESUME_COOKIE_MAX_AGE_SECS};{secure} HttpOnly; SameSite=Lax"
    )
}

/// The resume payload MAC'd with the session CSRF token, carried as a
/// hidden form field. The cookie stays the primary carrier; this is
/// the fallback when a browser drops it between render and POST. The
/// MAC key is per-session and unguessable, so a tampered payload fails
/// verification before any of it is trusted. This is the fallback path taken
/// when an in-app webview restarts mid-flow and loses session cookies.
pub(crate) fn signed_resume(csrf_token: &str, resume: &str) -> String {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    type HmacSha256 = Hmac<Sha256>;
    let mut mac =
        HmacSha256::new_from_slice(csrf_token.as_bytes()).expect("hmac accepts any key length");
    mac.update(resume.as_bytes());
    let sig = mac.finalize().into_bytes();
    format!("{resume}.{}", data_encoding::HEXLOWER.encode(&sig[..16]))
}

/// The payload of a signed resume, iff the MAC verifies under this
/// session's CSRF token.
pub(crate) fn verify_signed_resume(csrf_token: &str, presented: &str) -> Option<String> {
    let (resume, sig) = presented.rsplit_once('.')?;
    if sig.len() != 32 {
        return None;
    }
    let expected = signed_resume(csrf_token, resume);
    let expected_sig = &expected[resume.len() + 1..];
    if bool::from(sig.as_bytes().ct_eq(expected_sig.as_bytes())) {
        Some(resume.to_string())
    } else {
        None
    }
}

pub(crate) fn decode_resume(s: &str) -> Option<AuthorizeRequest> {
    let bytes = data_encoding::BASE64URL_NOPAD.decode(s.as_bytes()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Pull a single cookie value off the `Cookie` request header by name.
pub(crate) fn parse_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for kv in raw.split(';') {
        let kv = kv.trim();
        if let Some((k, v)) = kv.split_once('=')
            && k == name
        {
            return Some(v.to_string());
        }
    }
    None
}

/// `(StatusCode, Json<TokenErrorBody>)` builder for `/token` errors.
fn token_err(status: StatusCode, code: &str, desc: Option<String>) -> Response {
    (status, Json(err_body(code, desc))).into_response()
}

fn err_body(code: &str, desc: Option<String>) -> TokenErrorBody {
    TokenErrorBody {
        error: code.to_string(),
        error_description: desc,
    }
}

/// Render a plain-text error page with the given status. Used for the
/// non-redirect-safe authorize errors (bad client_id, bad redirect_uri).
pub(crate) fn error_html(status: StatusCode, message: &str) -> Response {
    use super::mcp::pages::{Icon, Tone, document, respond, status_card};
    let (title, tone, icon) = match status {
        StatusCode::FORBIDDEN => ("Access denied", Tone::Red, Icon::Cross),
        StatusCode::UNAUTHORIZED => ("Sign-in required", Tone::Neutral, Icon::Lock),
        StatusCode::BAD_REQUEST => ("Bad request", Tone::Amber, Icon::Warn),
        StatusCode::INTERNAL_SERVER_ERROR => ("Server error", Tone::Red, Icon::Warn),
        _ => ("Error", Tone::Amber, Icon::Warn),
    };
    let card = status_card(
        tone,
        icon,
        title,
        message,
        None,
        r#"<a class="btn" href="/auth/login">Try a different account</a>"#,
    );
    respond(status, document(title, None, false, &card))
}

/// Minimal HTML-escape for the strings interpolated into `error_html`.
/// Sufficient because we only interpolate into element text bodies, not
/// into attribute contexts, and the messages are operator-controlled.
pub(crate) fn html_escape_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// A sign-in step failed on our side. The page stays generic: the error can
/// name tables, constraints or upstream responses.
fn sign_in_failed(step: &str, error: &dyn std::fmt::Display) -> Response {
    fault_page(
        step,
        error,
        "Sign-in could not be completed. Try again in a minute; if it keeps \
         failing, contact the operator of this service.",
    )
}

pub(crate) fn server_error_html(message: &str) -> Response {
    fault_page(
        "authorization",
        &message,
        "This request could not be completed. Try again in a minute; if it \
         keeps failing, contact the operator of this service.",
    )
}

fn server_misconfigured(reason: &str) -> Response {
    fault_page(
        "configuration",
        &reason,
        "This service is not set up for sign-in. Contact its operator.",
    )
}

/// Logs the failure under a reference and shows only `text` and that
/// reference, so the operator can find the log line from a screenshot.
fn fault_page(context: &str, error: &dyn std::fmt::Display, text: &str) -> Response {
    let reference = crate::error::log_fault(context, error);
    let mut response = error_html(
        StatusCode::INTERNAL_SERVER_ERROR,
        &format!("{text} Reference: {reference}"),
    );
    if let Ok(value) = reference.parse() {
        response
            .headers_mut()
            .insert(crate::error::FAULT_REFERENCE_HEADER, value);
    }
    response
}

pub(crate) fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// URL-encode helper — narrow port of [`super::authorize::url_encode`];
/// duplicated here because that function is private to the authorize
/// module and we'd rather not expand its public surface for a tiny
/// helper.
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

fn random_bytes<const N: usize>() -> [u8; N] {
    use rand::RngCore;
    let mut buf = [0u8; N];
    rand::rng().fill_bytes(&mut buf);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cookie_handles_multi_pair_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "assay_session=sess_abc; assay_csrf=csrf_xyz; other=1"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            parse_cookie(&headers, "assay_session").as_deref(),
            Some("sess_abc")
        );
        assert_eq!(
            parse_cookie(&headers, "assay_csrf").as_deref(),
            Some("csrf_xyz")
        );
        assert_eq!(parse_cookie(&headers, "missing"), None);
    }

    #[test]
    fn resume_round_trip() {
        let req = AuthorizeRequest {
            response_type: "code".into(),
            client_id: "c1".into(),
            redirect_uri: "https://app/cb".into(),
            scope: "openid email".into(),
            state: Some("s1".into()),
            nonce: None,
            code_challenge: Some("ch".into()),
            code_challenge_method: Some("S256".into()),
            prompt: None,
            max_age: None,
            resource: None,
        };
        let encoded = encode_resume(&req);
        let decoded = decode_resume(&encoded).unwrap();
        assert_eq!(decoded, req);
    }

    #[test]
    fn verify_client_secret_handles_plaintext() {
        assert!(verify_client_secret("secret", "secret"));
        assert!(!verify_client_secret("wrong", "secret"));
        assert!(!verify_client_secret("secret", "differentlength"));
    }

    #[test]
    fn url_encode_handles_reserved_bytes() {
        assert_eq!(url_encode("a b/c"), "a%20b%2Fc");
        assert_eq!(url_encode("Plain-Text_1.0~"), "Plain-Text_1.0~");
    }

    fn return_to_issuer() -> url::Url {
        url::Url::parse("https://app.example.com/auth").unwrap()
    }

    #[test]
    fn validate_return_to_accepts_relative_path() {
        let u = return_to_issuer();
        assert_eq!(
            validate_return_to(Some("/".into()), &u, &[]),
            Some("/".into())
        );
        assert_eq!(
            validate_return_to(Some("/dashboard".into()), &u, &[]),
            Some("/dashboard".into())
        );
        assert_eq!(
            validate_return_to(Some("/a?b=c#d".into()), &u, &[]),
            Some("/a?b=c#d".into())
        );
    }

    #[test]
    fn validate_return_to_accepts_same_origin_absolute() {
        let u = return_to_issuer();
        let here = "https://app.example.com/some/path".to_string();
        assert_eq!(validate_return_to(Some(here.clone()), &u, &[]), Some(here));
    }

    #[test]
    fn validate_return_to_rejects_paths_a_browser_reads_as_another_site() {
        let u = url::Url::parse("https://auth.example.com").unwrap();
        for evil in [
            "/\\evil.example",
            "/.//evil.example/x",
            "/%2e//evil.example/x",
            "/x/..//evil.example/x",
            "/a//b",
            "/a/./b",
            "/a\nb",
        ] {
            assert_eq!(
                validate_return_to(Some(evil.into()), &u, &[]),
                None,
                "{evil}"
            );
        }
        assert_eq!(
            validate_return_to(Some("/dir/?a=//x".into()), &u, &[]),
            Some("/dir/?a=//x".into())
        );
    }

    #[test]
    fn validate_return_to_rejects_cross_origin() {
        let u = return_to_issuer();
        assert_eq!(
            validate_return_to(Some("https://evil.com".into()), &u, &[]),
            None
        );
        assert_eq!(
            validate_return_to(Some("https://evil.com/path".into()), &u, &[]),
            None
        );
        // Different subdomain — also cross-origin.
        assert_eq!(
            validate_return_to(Some("https://other.example.com/x".into()), &u, &[]),
            None
        );
    }

    #[test]
    fn validate_return_to_accepts_allowlisted_origin() {
        let u = return_to_issuer();
        let allowed = vec!["https://agentid.example".to_string()];
        let target = "https://agentid.example/auth/done".to_string();
        assert_eq!(
            validate_return_to(Some(target.clone()), &u, &allowed),
            Some(target)
        );
        assert_eq!(
            validate_return_to(
                Some("https://agentid.example.evil.com/auth/done".to_string()),
                &u,
                &allowed
            ),
            None
        );
    }

    #[test]
    fn with_error_param_appends_query() {
        assert_eq!(
            with_error_param("https://agentid.example/auth/signup", "invite_required"),
            "https://agentid.example/auth/signup?error=invite_required"
        );
        assert_eq!(
            with_error_param("https://agentid.example/auth/signup?x=1", "invite_required"),
            "https://agentid.example/auth/signup?x=1&error=invite_required"
        );
    }

    #[test]
    fn validate_return_to_rejects_protocol_relative() {
        let u = return_to_issuer();
        assert_eq!(
            validate_return_to(Some("//evil.com/x".into()), &u, &[]),
            None
        );
        assert_eq!(validate_return_to(Some("//evil.com".into()), &u, &[]), None);
    }

    #[test]
    fn validate_return_to_rejects_javascript_and_data_schemes() {
        let u = return_to_issuer();
        assert_eq!(
            validate_return_to(Some("javascript:alert(1)".into()), &u, &[]),
            None
        );
        assert_eq!(
            validate_return_to(Some("data:text/html,<script>".into()), &u, &[]),
            None
        );
    }

    #[test]
    fn validate_return_to_passes_through_none_and_empty() {
        let u = return_to_issuer();
        assert_eq!(validate_return_to(None, &u, &[]), None);
        assert_eq!(validate_return_to(Some(String::new()), &u, &[]), None);
    }
}
