//! Session management — opaque server-side sessions backed by
//! [`crate::store::SessionStore`].
//!
//! Plan 11 reference: "auth.session" — an opaque session id (random 32
//! bytes, base64url) plus a parallel CSRF token. The cookie value is the
//! session id; the server resolves it against the store on every
//! request. Revocation is a single DELETE — no JWT-style "wait for
//! expiry" footgun.
//!
//! `SessionManager` is the entry point. Cookie helpers ([`cookie_for`],
//! [`csrf_cookie_for`]) build the standard cookie pair (HttpOnly +
//! Secure session cookie, JS-readable CSRF cookie) used by the
//! double-submit pattern.
//!
//! Phase 8 adds a HTTP router under [`router`] that mounts the
//! session-facing endpoints (`/login`, `/logout`, `/whoami`, passkey
//! ceremony). The auth top-level router merges this in.

pub mod client_ip;
pub mod login_guard;
#[cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]
pub(crate) mod reauth;
pub mod recent;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cookie::{Cookie, SameSite, time::Duration as CookieDuration};
use rand::RngCore;
use url::Url;

use sha2::Digest;

use crate::error::Result;
use crate::store::{Session, SessionStore, User};

/// Cookie name carrying the opaque session id. HttpOnly — never read by
/// browser JS.
pub const SESSION_COOKIE: &str = "assay_session";

/// Cookie name carrying the CSRF token. NOT HttpOnly — client JS reads
/// this and echoes it in a request header (double-submit pattern).
pub const CSRF_COOKIE: &str = "assay_csrf";

/// Default session lifetime — 30 days. Matches typical "remember me"
/// expectations; per-deployment configuration overrides via
/// [`SessionManager::new`].
pub const DEFAULT_SESSION_DURATION: Duration = Duration::from_secs(60 * 60 * 24 * 30);

/// Owns the [`SessionStore`] and mints / resolves / revokes sessions.
///
/// Cheap to clone — the underlying store is reference-counted.
#[derive(Clone)]
pub struct SessionManager {
    store: Arc<dyn SessionStore>,
    default_duration: Duration,
}

impl SessionManager {
    /// Construct a manager with an explicit default session duration.
    /// Callers wanting the standard 30-day lifetime should use
    /// [`SessionManager::with_default_duration`].
    pub fn new(store: Arc<dyn SessionStore>, default_duration: Duration) -> Self {
        Self {
            store,
            default_duration,
        }
    }

    /// Construct with the [`DEFAULT_SESSION_DURATION`] (30 days).
    pub fn with_default_duration(store: Arc<dyn SessionStore>) -> Self {
        Self::new(store, DEFAULT_SESSION_DURATION)
    }

    /// Mint a fresh session for `user_id` and persist it via the store.
    /// The returned [`Session`] carries both the opaque cookie value
    /// (`id`) and the parallel CSRF token. Call sites set both cookies
    /// on the response (see [`cookie_for`] / [`csrf_cookie_for`]).
    pub async fn create(&self, user_id: &str) -> Result<Session> {
        let session = self.fresh(user_id);
        self.store.create(&session).await?;
        Ok(session)
    }

    /// Like [`Self::create`], but only while the user's `auth_epoch` is
    /// still `epoch`, as read before the credentials were checked. `None`
    /// means the account was claimed meanwhile and no session exists.
    pub async fn create_at_epoch(&self, user_id: &str, epoch: i64) -> Result<Option<Session>> {
        let session = self.fresh(user_id);
        let created = self.store.create_if_epoch(&session, epoch).await?;
        Ok(created.then_some(session))
    }

    fn fresh(&self, user_id: &str) -> Session {
        let id = format!("sess_{}", random_token());
        let csrf_token = format!("csrf_{}", random_token());
        let created_at = now_secs();
        let expires_at = created_at + self.default_duration.as_secs_f64();
        Session {
            id,
            user_id: user_id.to_string(),
            csrf_token,
            created_at,
            expires_at,
            ip_hash: None,
            user_agent_hash: None,
        }
    }

    /// Resolve a presented session id. Returns `Ok(None)` for a
    /// missing-or-expired session so callers can treat
    /// "not authenticated" uniformly. Expired rows are left in the table
    /// — the periodic [`SessionStore::purge_expired`] sweep removes them.
    pub async fn resolve(&self, id: &str) -> Result<Option<Session>> {
        let Some(session) = self.store.get(id).await? else {
            return Ok(None);
        };
        if session.expires_at <= now_secs() {
            return Ok(None);
        }
        Ok(Some(session))
    }

    /// Rotate a session id while preserving the user binding and the
    /// original `expires_at`. Used on privilege escalation
    /// (e.g. completing a step-up authentication) to defeat session
    /// fixation. Returns `Ok(None)` if the old id is unknown — caller
    /// can decide whether to surface as 401.
    pub async fn rotate(&self, old_id: &str) -> Result<Option<Session>> {
        let Some(old) = self.store.get(old_id).await? else {
            return Ok(None);
        };
        // Delete old before creating new so a crash in between can't
        // leave both sessions live for the same user with the same
        // expiry stamp.
        self.store.delete(old_id).await?;
        let new_id = format!("sess_{}", random_token());
        let csrf_token = format!("csrf_{}", random_token());
        let session = Session {
            id: new_id,
            user_id: old.user_id,
            csrf_token,
            created_at: now_secs(),
            expires_at: old.expires_at,
            ip_hash: old.ip_hash,
            user_agent_hash: old.user_agent_hash,
        };
        self.store.create(&session).await?;
        Ok(Some(session))
    }

    /// Revoke a single session — typically called from `/logout`.
    pub async fn revoke(&self, id: &str) -> Result<bool> {
        Ok(self.store.delete(id).await?)
    }

    /// Revoke every session for a user — typically called from
    /// "log out of all devices" or after a password change.
    pub async fn revoke_for_user(&self, user_id: &str) -> Result<u64> {
        Ok(self.store.delete_for_user(user_id).await?)
    }

    /// Borrow the underlying store. Phase 5/6 may want direct access
    /// (e.g. for the periodic purge sweep) without going through the
    /// manager's API surface.
    pub fn store(&self) -> &Arc<dyn SessionStore> {
        &self.store
    }
}

/// Build the HttpOnly session cookie that carries the opaque id.
///
/// `Secure; HttpOnly; SameSite=Lax; Path=/` matches the assumed
/// deployment shape — `public_url` only contributes its scheme today
/// (HTTPS in production), but is taken as a `Url` so the future
/// "domain= when running under a sub-domain" extension lands without an
/// API change.
pub fn cookie_for(session: &Session, public_url: &Url) -> Cookie<'static> {
    let max_age = max_age_for(session);
    let secure = is_secure(public_url);
    Cookie::build((SESSION_COOKIE, session.id.clone()))
        .path("/")
        .secure(secure)
        .http_only(true)
        .same_site(SameSite::Lax)
        .max_age(max_age)
        .build()
        .into_owned()
}

/// Build the parallel CSRF cookie. Same path / max-age as the session
/// cookie but NOT HttpOnly so client JS can echo the value in a request
/// header on state-changing requests (double-submit pattern).
pub fn csrf_cookie_for(session: &Session) -> Cookie<'static> {
    let max_age = max_age_for(session);
    Cookie::build((CSRF_COOKIE, session.csrf_token.clone()))
        .path("/")
        .secure(true)
        .http_only(false)
        .same_site(SameSite::Lax)
        .max_age(max_age)
        .build()
        .into_owned()
}

/// Translate the session's wall-clock `expires_at` into a cookie
/// `Max-Age`. Clamped to `>= 0` so an already-expired session yields a
/// "delete me now" cookie instead of a negative age (some browsers
/// reject negative max-age outright).
fn max_age_for(session: &Session) -> CookieDuration {
    let secs = (session.expires_at - now_secs()).max(0.0) as i64;
    CookieDuration::seconds(secs)
}

/// HTTPS deployments (production) → Secure cookies. HTTP deployments
/// (local dev) → not Secure, otherwise the browser drops them. The
/// `public_url` is the operator-supplied canonical URL so this honours
/// the actual deployment, not the bind address (which may be 0.0.0.0
/// behind a TLS reverse proxy).
fn is_secure(public_url: &Url) -> bool {
    public_url.scheme().eq_ignore_ascii_case("https")
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn random_token() -> String {
    let mut buf = [0u8; 32];
    rand::rng().fill_bytes(&mut buf);
    data_encoding::BASE64URL_NOPAD.encode(&buf)
}

// HTTP router — see `router()` below for the canonical route list.

use axum::Router;
use axum::extract::{FromRef, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{delete, get, post, put};
use serde::Deserialize;
use serde_json::json;

use crate::ctx::AuthCtx;
use crate::passkey::PasskeyManager;
use crate::passkey::ceremony::{Ceremony, CeremonyState};

/// Build the session router. Generic over a parent state `S` from
/// which `AuthCtx` is extractable via `axum::extract::FromRef`.
pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    AuthCtx: FromRef<S>,
{
    Router::new()
        .route("/login", post(login_post))
        .route("/session", delete(logout_delete))
        .route("/whoami", get(whoami_get))
        .route("/profile", put(profile_update))
        .route("/password", put(password_set))
        .route("/signup/start", post(signup_start))
        .route("/passkey/register/start", post(passkey_register_start))
        .route("/passkey/register/finish", post(passkey_register_finish))
        .route("/passkey/auth/start", post(passkey_auth_start))
        .route("/passkey/auth/finish", post(passkey_auth_finish))
        .route("/passkey/login/start", post(passkey_login_start))
        .route("/passkey/login/finish", post(passkey_login_finish))
}

#[derive(Deserialize)]
struct LoginBody {
    email: String,
    password: String,
}

async fn login_post(
    State(ctx): State<AuthCtx>,
    peer: client_ip::PeerIp,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    let address = ctx.login_guard.client_ip().resolve(&headers, &peer);
    let keys = login_guard::LoginKeys::new(&body.email, address);
    if let Some(refused) = admit(&ctx, &keys).await {
        return refused;
    }
    let (user, epoch) = match verify_password(&ctx, &body).await {
        Ok(Some(verified)) => verified,
        Ok(None) => {
            ctx.login_guard.record_failure(&keys);
            return unauthorized("invalid credentials");
        }
        Err(e) => return server_error(&format!("password login: {e:#}")),
    };
    ctx.login_guard.record_success(&keys);
    mint_session_response(
        &ctx,
        &user.id,
        user.email.clone(),
        Some(epoch),
        (crate::console::devices::METHOD_PASSWORD, &headers),
    )
    .await
}

/// `Some` refusal when `keys` has failed too often; a slowed caller waits here.
async fn admit(ctx: &AuthCtx, keys: &login_guard::LoginKeys) -> Option<Response> {
    match ctx.login_guard.verdict(keys) {
        login_guard::Verdict::Proceed => None,
        login_guard::Verdict::Slow(pause) => {
            ctx.login_guard.pause(pause).await;
            None
        }
        login_guard::Verdict::Refuse(wait) => Some(too_many_attempts(wait)),
    }
}

/// The account and its `auth_epoch` as read before the password was
/// checked, when the password is right. `Err` is our failure, not theirs.
async fn verify_password(ctx: &AuthCtx, body: &LoginBody) -> anyhow::Result<Option<(User, i64)>> {
    let Some(user) = ctx.users.get_user_by_email(&body.email).await? else {
        return Ok(None);
    };
    let Some(epoch) = ctx.users.auth_epoch(&user.id).await? else {
        return Ok(None);
    };
    let Some(stored) = ctx.users.get_password_hash(&user.id).await? else {
        return Ok(None);
    };
    let ok = crate::password::PasswordHasher::default()
        .verify(&body.password, &stored)
        .map_err(|e| anyhow::anyhow!("stored password hash for {}: {e}", user.id))?;
    Ok(ok.then_some((user, epoch)))
}

fn too_many_attempts(wait: Duration) -> Response {
    let secs = wait.as_secs().max(1);
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({"error": "too many failed sign-in attempts", "retry_after": secs})),
    )
        .into_response();
    if let Ok(value) = secs.to_string().parse() {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// Hash a plaintext sign-up invite code the way the store persists it
/// (SHA-256 hex). Shared with the admin mint endpoint so both sides
/// hash identically.
pub(crate) fn invite_code_hash(code: &str) -> String {
    data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(code.as_bytes()))
}

pub(crate) const MAX_ORG_NAME_CHARS: usize = 100;

pub(crate) fn default_org_name(display_name: &str) -> String {
    format!("{display_name}\u{2019}s Org")
}

#[derive(Deserialize)]
struct SignupStartBody {
    invite_code: String,
    display_name: String,
    /// Name of the Org created with the account; defaults to "<name>'s Org".
    org_name: Option<String>,
    email: Option<String>,
    password: Option<String>,
}

/// Self-service sign-up, step 1: redeem an invite code, create a
/// passkey-only user, and mint the session the passkey registration
/// ceremony then runs under. The invite is consumed here (single-use);
/// an abandoned sign-up leaves a passkey-less user row an operator can
/// delete — mint a fresh invite to retry.
async fn signup_start(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Json(body): Json<SignupStartBody>,
) -> Response {
    let display = body.display_name.trim();
    let code = body.invite_code.trim();
    if display.is_empty() || code.is_empty() {
        return bad_request("display_name and invite_code are required");
    }
    let org_name = body
        .org_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map_or_else(|| default_org_name(display), str::to_string);
    if org_name.chars().count() > MAX_ORG_NAME_CHARS {
        return bad_request("the Org name is too long");
    }
    #[cfg(not(feature = "auth-password"))]
    if body.password.is_some() {
        return svc_unavailable("auth-password feature not compiled in");
    }
    let password_hash = match body.password.as_deref() {
        Some(password) => {
            let email = body.email.as_deref().map(str::trim).unwrap_or("");
            if email.is_empty() || !email.contains('@') {
                return bad_request("a valid email is required to sign up with a password");
            }
            if password.len() < 10 {
                return bad_request("password must be at least 10 characters");
            }
            #[cfg(feature = "auth-password")]
            {
                match crate::password::PasswordHasher::default().hash(password) {
                    Ok(hash) => Some(hash),
                    Err(e) => return server_error(&format!("hash password: {e}")),
                }
            }
            #[cfg(not(feature = "auth-password"))]
            {
                None
            }
        }
        None => None,
    };
    let email = match body.password.as_deref() {
        Some(_) => body.email.as_deref().map(str::trim).map(str::to_string),
        None => body.email.clone(),
    };
    let email_taken = match email.as_deref() {
        Some(email) => matches!(ctx.users.get_user_by_email(email).await, Ok(Some(_))),
        None => false,
    };
    if email_taken {
        return bad_request("email already registered");
    }
    let mut id_buf = [0u8; 12];
    rand::rng().fill_bytes(&mut id_buf);
    let user = User {
        id: format!("usr_{}", data_encoding::BASE64URL_NOPAD.encode(&id_buf)),
        email: email.clone(),
        email_verified: false,
        display_name: Some(display.to_string()),
        created_at: now_secs(),
        did_slug: None,
    };
    if let Err(e) = ctx.users.create_user(&user).await {
        return server_error(&format!("create user: {e}"));
    }
    let code_hash = invite_code_hash(code);
    match ctx
        .users
        .redeem_signup_invite(&code_hash, &user.id, now_secs())
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            let _ = ctx.users.delete_user(&user.id).await;
            let invite = ctx.users.get_signup_invite(&code_hash).await.ok().flatten();
            return unauthorized(crate::signup::rejection_message(
                invite.as_ref(),
                now_secs(),
            ));
        }
        Err(e) => {
            let _ = ctx.users.delete_user(&user.id).await;
            return server_error(&format!("redeem invite: {e}"));
        }
    }
    // A new account starts at epoch 0; a takeover racing the sign-up moves
    // it, and then neither the password nor the session lands.
    if let Some(hash) = password_hash {
        match ctx
            .users
            .set_password_hash_at_epoch(&user.id, &hash, 0)
            .await
        {
            Ok(true) => {}
            Ok(false) => return account_changed(),
            Err(e) => {
                let _ = ctx.users.delete_user(&user.id).await;
                return server_error(&format!("set password: {e}"));
            }
        }
    }
    if !ctx.organisation_only()
        && let Err(e) = ctx.users.set_tenant_name(&user.id, &org_name).await
    {
        tracing::error!(error = %e, user_id = %user.id, "signup: store Org name failed");
    }
    crate::signup::provision_new_org(&ctx, &user.id).await;
    mint_session_response(
        &ctx,
        &user.id,
        user.email.clone(),
        Some(0),
        (crate::console::devices::METHOD_INVITE, &headers),
    )
    .await
}

/// Mint an authenticated session for `user_id`, set the session + CSRF
/// cookies, and return the `200 OK` body. Shared by every successful
/// authentication path (password + passkey) so they log the user in
/// identically — same store, same cookies, same attributes.
/// `epoch` is the account's `auth_epoch` read before its credentials were
/// checked; the session is minted only if no claim moved it since.
async fn mint_session_response(
    ctx: &AuthCtx,
    user_id: &str,
    email: Option<String>,
    epoch: Option<i64>,
    (method, headers): (&str, &HeaderMap),
) -> Response {
    let mgr = SessionManager::with_default_duration(ctx.sessions.clone());
    let created = match epoch {
        Some(epoch) => mgr.create_at_epoch(user_id, epoch).await,
        None => mgr.create(user_id).await.map(Some),
    };
    let session = match created {
        Ok(Some(s)) => s,
        Ok(None) => return unauthorized("invalid credentials"),
        Err(e) => return server_error(&format!("create session: {e}")),
    };
    crate::console::devices::record_sign_in(ctx, &session.id, user_id, method, headers).await;
    let public_url = ctx
        .oidc_provider
        .as_ref()
        .map(|p| p.public_url.clone())
        .unwrap_or_else(|| url::Url::parse("http://localhost").unwrap());
    let cookie = cookie_for(&session, &public_url);
    let csrf = csrf_cookie_for(&session);
    let mut response = (
        StatusCode::OK,
        Json(json!({
            "user_id": user_id,
            "email": email,
            "csrf_token": session.csrf_token,
        })),
    )
        .into_response();
    if let Ok(value) = cookie.to_string().parse() {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    if let Ok(value) = csrf.to_string().parse() {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

async fn logout_delete(State(ctx): State<AuthCtx>, headers: HeaderMap) -> Response {
    if let Some(sid) = parse_cookie(&headers, SESSION_COOKIE) {
        let _ = ctx.sessions.delete(&sid).await;
    }
    let mut response = (StatusCode::NO_CONTENT, "").into_response();
    let clear = format!(
        "{}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0",
        SESSION_COOKIE
    );
    if let Ok(v) = clear.parse() {
        response.headers_mut().append(header::SET_COOKIE, v);
    }
    response
}

/// Resolve the request's `assay_session` cookie to its live user, or the
/// 401 response to return instead.
async fn session_user(
    ctx: &AuthCtx,
    headers: &HeaderMap,
) -> std::result::Result<crate::store::User, Response> {
    let Some(sid) = parse_cookie(headers, SESSION_COOKIE) else {
        return Err(unauthorized("no session"));
    };
    let mgr = SessionManager::with_default_duration(ctx.sessions.clone());
    let session = match mgr.resolve(&sid).await {
        Ok(Some(s)) => s,
        _ => return Err(unauthorized("session unknown")),
    };
    match ctx.users.get_user_by_id(&session.user_id).await {
        Ok(Some(u)) => Ok(u),
        _ => Err(unauthorized("user unknown")),
    }
}

/// [`session_user`] plus the account's `auth_epoch` for a credential write.
/// The session is resolved again after the epoch is read: a takeover in
/// between removed it, and one after moves the epoch, so either way the
/// write cannot land on a taken-over account.
async fn session_user_at_epoch(
    ctx: &AuthCtx,
    headers: &HeaderMap,
) -> std::result::Result<(crate::store::User, i64), Response> {
    let user = session_user(ctx, headers).await?;
    let epoch = match ctx.users.auth_epoch(&user.id).await {
        Ok(Some(epoch)) => epoch,
        Ok(None) => return Err(unauthorized("user unknown")),
        Err(e) => return Err(server_error(&format!("read auth epoch: {e:#}"))),
    };
    match session_user(ctx, headers).await? {
        again if again.id == user.id => Ok((user, epoch)),
        _ => Err(unauthorized("session unknown")),
    }
}

fn account_changed() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({"error": "the account changed hands; sign in again"})),
    )
        .into_response()
}

/// A `user_id` in a passkey registration body is accepted only when it
/// names the session's own user.
fn reject_foreign_user_id(claimed: Option<&str>, user: &crate::store::User) -> Option<Response> {
    match claimed {
        Some(id) if id != user.id => Some(forbidden("user_id does not match the session")),
        _ => None,
    }
}

async fn whoami_get(State(ctx): State<AuthCtx>, headers: HeaderMap) -> Response {
    #[cfg(feature = "auth-jwt")]
    if parse_cookie(&headers, SESSION_COOKIE).is_none()
        && let Some(found) = crate::agent_lifecycle::bearer_identity(&ctx, &headers).await
    {
        use crate::agent_lifecycle::BearerIdentity;
        return match found {
            Ok(BearerIdentity::Agent(identity)) => (StatusCode::OK, Json(identity)).into_response(),
            Ok(BearerIdentity::User(id)) => match ctx.users.get_user_by_id(&id).await {
                Ok(Some(user)) => whoami_response(&ctx, &user).await,
                _ => unauthorized("user unknown"),
            },
            Err(resp) => *resp,
        };
    }
    let user = match session_user(&ctx, &headers).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    whoami_response(&ctx, &user).await
}

async fn whoami_response(ctx: &AuthCtx, user: &User) -> Response {
    #[cfg(feature = "auth-password")]
    let has_password = matches!(ctx.users.get_password_hash(&user.id).await, Ok(Some(_)));
    #[cfg(not(feature = "auth-password"))]
    let has_password = false;
    let passkey_count = ctx
        .users
        .list_passkeys(&user.id)
        .await
        .map(|v| v.len())
        .unwrap_or(0);
    let photo = match ctx.console.as_ref() {
        Some(store) => store
            .user_photo(&user.id)
            .await
            .ok()
            .flatten()
            .map(|(t, b)| format!("data:{t};base64,{}", data_encoding::BASE64.encode(&b))),
        None => None,
    };
    (
        StatusCode::OK,
        Json(json!({
            "user_id": user.id,
            "photo": photo,
            "email": user.email,
            "email_verified": user.email_verified,
            "display_name": user.display_name,
            "did": user.did(),
            "org_id": (!ctx.organisation_only()).then_some(&user.id),
            "org_name": if ctx.organisation_only() { None } else {
                ctx.users.get_tenant_name(&user.id).await.ok().flatten()
            },
            "has_password": has_password,
            "passkey_count": passkey_count,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct ProfileUpdateBody {
    display_name: String,
}

async fn profile_update(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Json(body): Json<ProfileUpdateBody>,
) -> Response {
    let mut user = match session_user(&ctx, &headers).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let name = body.display_name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return bad_request("display_name must be 1-100 characters");
    }
    let renamed = user.display_name.as_deref() != Some(name);
    user.display_name = Some(name.to_string());
    if let Err(e) = ctx.users.update_user(&user).await {
        return server_error(&format!("update profile: {e}"));
    }
    #[cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]
    if renamed {
        crate::console::routes::audit::record(
            &ctx,
            crate::console::routes::audit::Event::new(
                &user.id,
                "account",
                "account.renamed",
                &format!("user:{}", user.id),
            )
            .detail(json!({ "changed": ["display_name"] })),
        )
        .await;
    }
    #[cfg(not(all(feature = "auth-oidc-provider", feature = "auth-zanzibar")))]
    let _ = renamed;
    whoami_response(&ctx, &user).await
}

#[derive(Deserialize)]
struct PasswordSetBody {
    password: String,
    current_password: Option<String>,
}

/// Set or change the signed-in user's password. The first password (for
/// e.g. Google-provisioned accounts) needs no proof beyond the session;
/// changing an existing password requires the current one.
async fn password_set(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Json(body): Json<PasswordSetBody>,
) -> Response {
    #[cfg(not(feature = "auth-password"))]
    {
        let _ = (ctx, headers, body);
        svc_unavailable("auth-password feature not compiled in")
    }
    #[cfg(feature = "auth-password")]
    {
        let (user, epoch) = match session_user_at_epoch(&ctx, &headers).await {
            Ok(found) => found,
            Err(resp) => return resp,
        };
        if let Err(resp) =
            recent::require(&ctx, parse_cookie(&headers, SESSION_COOKIE).as_deref()).await
        {
            return resp;
        }
        if body.password.len() < 10 {
            return bad_request("password must be at least 10 characters");
        }
        let existing = match ctx.users.get_password_hash(&user.id).await {
            Ok(hash) => hash,
            Err(e) => return server_error(&format!("load password hash: {e}")),
        };
        if let Some(hash) = existing {
            let Some(current) = body.current_password.as_deref() else {
                return bad_request("current_password is required to change your password");
            };
            match crate::password::PasswordHasher::default().verify(current, &hash) {
                Ok(true) => {}
                Ok(false) => return unauthorized("current password is incorrect"),
                Err(e) => return server_error(&format!("verify password: {e}")),
            }
        }
        let new_hash = match crate::password::PasswordHasher::default().hash(&body.password) {
            Ok(hash) => hash,
            Err(e) => return server_error(&format!("hash password: {e}")),
        };
        match ctx
            .users
            .set_password_hash_at_epoch(&user.id, &new_hash, epoch)
            .await
        {
            Ok(true) => {}
            Ok(false) => return account_changed(),
            Err(e) => return server_error(&format!("store password: {e}")),
        }
        whoami_response(&ctx, &user).await
    }
}

#[derive(Deserialize)]
struct PasskeyRegisterStartBody {
    user_id: Option<String>,
    user_name: Option<String>,
    display_name: Option<String>,
}

async fn passkey_register_start(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Json(body): Json<PasskeyRegisterStartBody>,
) -> Response {
    let user = match session_user(&ctx, &headers).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    if let Some(resp) = reject_foreign_user_id(body.user_id.as_deref(), &user) {
        return resp;
    }
    if let Err(resp) =
        recent::require(&ctx, parse_cookie(&headers, SESSION_COOKIE).as_deref()).await
    {
        return resp;
    }
    let Some(mgr) = ctx.passkeys.as_ref() else {
        return svc_unavailable("passkey manager not configured");
    };
    let user_name = body
        .user_name
        .or_else(|| user.email.clone())
        .unwrap_or_else(|| user.id.clone());
    let display_name = body
        .display_name
        .or_else(|| user.display_name.clone())
        .unwrap_or_else(|| user_name.clone());
    let uuid = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, user.id.as_bytes());
    match mgr
        .start_registration_discoverable(uuid, &user_name, &display_name, Some(&user.id))
        .await
    {
        Ok((challenge, state)) => {
            ceremony_started(mgr, &user.id, CeremonyState::Register(state), &challenge).await
        }
        Err(e) => bad_request(&format!("start_registration: {e}")),
    }
}

/// Park the ceremony state server-side and answer with its nonce plus the
/// options the browser needs.
async fn ceremony_started(
    mgr: &PasskeyManager,
    user_id: &str,
    state: CeremonyState,
    challenge: &impl serde::Serialize,
) -> Response {
    let nonce = match mgr.park_ceremony(user_id, state).await {
        Ok(n) => n,
        Err(e) => return ceremony_store_error(&e),
    };
    (
        StatusCode::OK,
        Json(json!({"nonce": nonce, "challenge": challenge})),
    )
        .into_response()
}

fn ceremony_store_error(e: &anyhow::Error) -> Response {
    tracing::error!(error = %format!("{e:#}"), "passkey ceremony store");
    server_error("passkey ceremony store unavailable")
}

fn invalid_ceremony() -> Response {
    bad_request("invalid or expired passkey ceremony")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasskeyRegisterFinishBody {
    user_id: Option<String>,
    nonce: String,
    response: serde_json::Value,
}

async fn passkey_register_finish(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Json(body): Json<PasskeyRegisterFinishBody>,
) -> Response {
    let (user, epoch) = match session_user_at_epoch(&ctx, &headers).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };
    if let Some(resp) = reject_foreign_user_id(body.user_id.as_deref(), &user) {
        return resp;
    }
    let Some(mgr) = ctx.passkeys.as_ref() else {
        return svc_unavailable("passkey manager not configured");
    };
    let state = match mgr.take_ceremony(&body.nonce).await {
        Ok(Some(Ceremony {
            user_id,
            state: CeremonyState::Register(state),
        })) if user_id == user.id => state,
        Ok(_) => return invalid_ceremony(),
        Err(e) => return ceremony_store_error(&e),
    };
    let response: webauthn_rs::prelude::RegisterPublicKeyCredential =
        match serde_json::from_value(body.response) {
            Ok(r) => r,
            Err(e) => return bad_request(&format!("decode response: {e}")),
        };
    let passkey = match mgr.finish_registration(&state, &response) {
        Ok(p) => p,
        Err(e) => return bad_request(&format!("finish_registration: {e}")),
    };
    let cred = match crate::passkey::passkey_to_cred(&passkey, now_secs()) {
        Ok(c) => c,
        Err(e) => return server_error(&format!("serialise passkey: {e}")),
    };
    match ctx.users.add_passkey_at_epoch(&user.id, &cred, epoch).await {
        Ok(true) => {}
        Ok(false) => return account_changed(),
        Err(e) => return server_error(&format!("persist passkey: {e}")),
    }
    (
        StatusCode::OK,
        Json(json!({"credential_id": data_encoding::BASE64URL_NOPAD.encode(&cred.credential_id)})),
    )
        .into_response()
}

#[derive(Deserialize)]
struct PasskeyAuthStartBody {
    /// The user the client claims to be authenticating. We use it ONLY
    /// to look the user's registered credentials up in the server's
    /// store — the credential list itself is NEVER taken from the
    /// client. (A future discoverable-credential / userless flow can
    /// drop this field once `webauthn-rs` resident-key support is wired;
    /// until then the allowed-credentials list is server-resolved.)
    user_id: String,
}

async fn passkey_auth_start(
    State(ctx): State<AuthCtx>,
    Json(body): Json<PasskeyAuthStartBody>,
) -> Response {
    let Some(mgr) = ctx.passkeys.as_ref() else {
        return svc_unavailable("passkey manager not configured");
    };
    // Resolve the user's allowed credentials SERVER-SIDE from the store.
    // We never trust a client-supplied credential / passkey list — doing
    // so would let an attacker present a credential they control and
    // impersonate any account.
    let stored = match ctx.users.list_passkeys(&body.user_id).await {
        Ok(v) => v,
        Err(e) => return server_error(&format!("list passkeys: {e}")),
    };
    if stored.is_empty() {
        // Mirror the unauthorized shape so the endpoint doesn't leak
        // whether the user exists vs. simply has no passkeys.
        return unauthorized("no passkeys registered");
    }
    let mut creds: Vec<webauthn_rs::prelude::Passkey> = Vec::with_capacity(stored.len());
    for cred in &stored {
        match crate::passkey::cred_to_passkey(cred) {
            Ok(p) => creds.push(p),
            Err(e) => return server_error(&format!("rebuild stored passkey: {e}")),
        }
    }
    match mgr.start_authentication_with(&creds) {
        Ok((challenge, state)) => {
            ceremony_started(mgr, &body.user_id, CeremonyState::Auth(state), &challenge).await
        }
        Err(e) => bad_request(&format!("start_authentication: {e}")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasskeyAuthFinishBody {
    nonce: String,
    response: serde_json::Value,
}

async fn passkey_auth_finish(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Json(body): Json<PasskeyAuthFinishBody>,
) -> Response {
    let (user_id, epoch) = match verify_assertion(&ctx, &body.nonce, body.response).await {
        Ok(verified) => verified,
        Err(resp) => return resp,
    };
    mint_passkey_session(&ctx, &headers, &user_id, epoch).await
}

/// The user a passkey assertion proves, and their `auth_epoch` as read
/// before it was checked. The ceremony is spent either way.
async fn verify_assertion(
    ctx: &AuthCtx,
    nonce: &str,
    response: serde_json::Value,
) -> std::result::Result<(String, i64), Response> {
    let Some(mgr) = ctx.passkeys.as_ref() else {
        return Err(svc_unavailable("passkey manager not configured"));
    };
    let (bound_user, state) = match mgr.take_ceremony(nonce).await {
        Ok(Some(Ceremony {
            user_id,
            state: CeremonyState::Auth(state),
        })) => (user_id, state),
        Ok(_) => return Err(invalid_ceremony()),
        Err(e) => return Err(ceremony_store_error(&e)),
    };
    let epoch = match ctx.users.auth_epoch(&bound_user).await {
        Ok(Some(epoch)) => epoch,
        Ok(None) => return Err(unauthorized("unknown credential")),
        Err(e) => return Err(server_error(&format!("read auth epoch: {e}"))),
    };
    let response: webauthn_rs::prelude::PublicKeyCredential = match serde_json::from_value(response)
    {
        Ok(r) => r,
        Err(e) => return Err(bad_request(&format!("decode response: {e}"))),
    };
    // Verify the assertion. The library enforces the sign-counter here:
    // the in-progress state was built from the server-resolved stored
    // `Passkey` carrying its persisted counter, so a regression (clone /
    // replay) surfaces as an error and this fails closed.
    let result = match mgr.finish_authentication(&state, &response) {
        Ok(r) => r,
        Err(e) => return Err(unauthorized(&format!("finish_authentication: {e}"))),
    };

    let user_id = confirm_passkey(ctx, &bound_user, &result).await?;
    Ok((user_id, epoch))
}

/// Start a sign-in that names no account; the browser offers the passkeys
/// it holds for this site. The ceremony is parked under the caller's address
/// so strangers cannot evict each other's.
async fn passkey_login_start(
    State(ctx): State<AuthCtx>,
    peer: client_ip::PeerIp,
    headers: HeaderMap,
) -> Response {
    let Some(mgr) = ctx.passkeys.as_ref() else {
        return svc_unavailable("passkey manager not configured");
    };
    let bound = format!(
        "{}{}",
        crate::passkey::ceremony::ANON_PREFIX,
        ctx.login_guard.client_ip().key(&headers, &peer)
    );
    match mgr.start_discoverable_authentication() {
        Ok((challenge, state)) => {
            ceremony_started(mgr, &bound, CeremonyState::Discoverable(state), &challenge).await
        }
        Err(e) => server_error(&format!("start discoverable login: {e}")),
    }
}

async fn passkey_login_finish(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Json(body): Json<PasskeyAuthFinishBody>,
) -> Response {
    let Some(mgr) = ctx.passkeys.as_ref() else {
        return svc_unavailable("passkey manager not configured");
    };
    let state = match mgr.take_ceremony(&body.nonce).await {
        Ok(Some(Ceremony {
            state: CeremonyState::Discoverable(state),
            ..
        })) => state,
        Ok(_) => return invalid_ceremony(),
        Err(e) => return ceremony_store_error(&e),
    };
    let response: webauthn_rs::prelude::PublicKeyCredential =
        match serde_json::from_value(body.response) {
            Ok(r) => r,
            Err(e) => return bad_request(&format!("decode response: {e}")),
        };
    let cred_id = response.get_credential_id().to_vec();
    let (user_id, stored_cred) = match ctx.users.get_passkey(&cred_id).await {
        Ok(Some(pair)) => pair,
        Ok(None) => return unauthorized("unknown credential"),
        Err(e) => return server_error(&format!("get passkey: {e}")),
    };
    let handle_matches = mgr.identify_discoverable(&response).is_some_and(|handle| {
        handle == uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, user_id.as_bytes())
    });
    if !handle_matches {
        return unauthorized("unknown credential");
    }
    let epoch = match ctx.users.auth_epoch(&user_id).await {
        Ok(Some(epoch)) => epoch,
        Ok(None) => return unauthorized("unknown credential"),
        Err(e) => return server_error(&format!("read auth epoch: {e}")),
    };
    let passkey = match crate::passkey::cred_to_passkey(&stored_cred) {
        Ok(p) => p,
        Err(e) => return server_error(&format!("rebuild stored passkey: {e}")),
    };
    let result = match mgr.finish_discoverable_authentication(state, &response, &[passkey]) {
        Ok(r) => r,
        Err(e) => return unauthorized(&format!("finish_discoverable_authentication: {e}")),
    };
    if let Err(resp) = confirm_passkey(&ctx, &user_id, &result).await {
        return resp;
    }
    mint_passkey_session(&ctx, &headers, &user_id, epoch).await
}

/// Everything after a verified assertion bar the session: resolve the
/// credential's owner, check it is `expected_user`, and persist the
/// sign-counter bump. Returns the owner.
async fn confirm_passkey(
    ctx: &AuthCtx,
    expected_user: &str,
    result: &webauthn_rs::prelude::AuthenticationResult,
) -> std::result::Result<String, Response> {
    // Resolve the owning user from the credential the authenticator
    // asserted — server-side, never from the client.
    let cred_id = result.cred_id().as_ref().to_vec();
    let (user_id, stored_cred) = match ctx.users.get_passkey(&cred_id).await {
        Ok(Some(pair)) => pair,
        Ok(None) => return Err(unauthorized("unknown credential")),
        Err(e) => return Err(server_error(&format!("get passkey: {e}"))),
    };
    if user_id != expected_user {
        return Err(unauthorized("unknown credential"));
    }

    // Persist the sign-counter bump (+ backup-state) so the NEXT
    // authentication enforces against the new value. `update_credential`
    // returns the re-serialised blob; only write when it actually moved.
    //
    // Invariant: webauthn-rs sets `needs_update()` whenever the sign
    // counter advanced OR backup-eligible/backup-state flags changed.
    // Most platform passkeys use a zero counter (they sync, not clone),
    // so `needs_update()` will be false on those authenticators and we
    // skip the write — the stored blob stays valid for the next check.
    // Hardware keys that increment the counter will always trigger the
    // write, which is exactly when clone detection depends on it.
    let mut passkey = match crate::passkey::cred_to_passkey(&stored_cred) {
        Ok(p) => p,
        Err(e) => return Err(server_error(&format!("rebuild stored passkey: {e}"))),
    };
    if result.needs_update() {
        match crate::passkey::apply_auth_update(&mut passkey, result) {
            Ok(blob) => {
                if let Err(e) = ctx
                    .users
                    .update_passkey_counter(&cred_id, result.counter(), &blob)
                    .await
                {
                    return Err(server_error(&format!("persist sign counter: {e}")));
                }
            }
            Err(e) => return Err(server_error(&format!("apply auth update: {e}"))),
        }
    }

    Ok(user_id)
}

/// Mint a real authenticated session — identical to the password login
/// path. This is what actually logs the user in.
async fn mint_passkey_session(
    ctx: &AuthCtx,
    headers: &HeaderMap,
    user_id: &str,
    epoch: i64,
) -> Response {
    let email = match ctx.users.get_user_by_id(user_id).await {
        Ok(Some(u)) => u.email,
        _ => None,
    };
    mint_session_response(
        ctx,
        user_id,
        email,
        Some(epoch),
        (crate::console::devices::METHOD_PASSKEY, headers),
    )
    .await
}

fn parse_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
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

fn unauthorized(msg: &str) -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({"error": msg}))).into_response()
}
fn forbidden(msg: &str) -> Response {
    (StatusCode::FORBIDDEN, Json(json!({"error": msg}))).into_response()
}
fn bad_request(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response()
}
fn server_error(msg: &str) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": msg})),
    )
        .into_response()
}
fn svc_unavailable(msg: &str) -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": msg}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::sync::Mutex;

    /// In-memory store for fast unit tests. Mirrors the trait surface
    /// without touching sqlx.
    struct MemSessionStore(Mutex<HashMap<String, Session>>);

    impl MemSessionStore {
        fn new() -> Self {
            Self(Mutex::new(HashMap::new()))
        }
    }

    #[async_trait::async_trait]
    impl SessionStore for MemSessionStore {
        async fn create(&self, session: &Session) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap()
                .insert(session.id.clone(), session.clone());
            Ok(())
        }

        async fn create_if_epoch(&self, session: &Session, _epoch: i64) -> anyhow::Result<bool> {
            self.create(session).await.map(|()| true)
        }

        async fn get(&self, id: &str) -> anyhow::Result<Option<Session>> {
            Ok(self.0.lock().unwrap().get(id).cloned())
        }

        async fn delete(&self, id: &str) -> anyhow::Result<bool> {
            Ok(self.0.lock().unwrap().remove(id).is_some())
        }

        async fn list_for_user(&self, user_id: &str) -> anyhow::Result<Vec<Session>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .values()
                .filter(|s| s.user_id == user_id)
                .cloned()
                .collect())
        }

        async fn delete_for_user(&self, user_id: &str) -> anyhow::Result<u64> {
            let mut guard = self.0.lock().unwrap();
            let before = guard.len();
            guard.retain(|_, s| s.user_id != user_id);
            Ok((before - guard.len()) as u64)
        }

        async fn purge_expired(&self, now: f64) -> anyhow::Result<u64> {
            let mut guard = self.0.lock().unwrap();
            let before = guard.len();
            guard.retain(|_, s| s.expires_at > now);
            Ok((before - guard.len()) as u64)
        }

        async fn list_all(
            &self,
            limit: i64,
            offset: i64,
            user_filter: Option<&str>,
        ) -> anyhow::Result<Vec<Session>> {
            let guard = self.0.lock().unwrap();
            let mut all: Vec<Session> = guard
                .values()
                .filter(|s| user_filter.is_none_or(|u| s.user_id == u))
                .cloned()
                .collect();
            all.sort_by(|a, b| {
                b.created_at
                    .partial_cmp(&a.created_at)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let off = offset.max(0) as usize;
            let lim = limit.clamp(1, 500) as usize;
            Ok(all.into_iter().skip(off).take(lim).collect())
        }

        async fn count_all(&self, user_filter: Option<&str>) -> anyhow::Result<i64> {
            let guard = self.0.lock().unwrap();
            Ok(guard
                .values()
                .filter(|s| user_filter.is_none_or(|u| s.user_id == u))
                .count() as i64)
        }
    }

    fn manager() -> SessionManager {
        SessionManager::with_default_duration(Arc::new(MemSessionStore::new()))
    }

    #[tokio::test]
    async fn create_then_resolve_returns_same_session() {
        let mgr = manager();
        let created = mgr.create("user_alice").await.unwrap();
        let resolved = mgr.resolve(&created.id).await.unwrap().unwrap();
        assert_eq!(resolved.id, created.id);
        assert_eq!(resolved.user_id, "user_alice");
        assert!(created.id.starts_with("sess_"));
        assert!(created.csrf_token.starts_with("csrf_"));
    }

    #[tokio::test]
    async fn resolve_returns_none_for_unknown_id() {
        let mgr = manager();
        assert!(mgr.resolve("sess_nope").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn resolve_returns_none_for_expired_session() {
        // Build a session manually with expires_at in the past, then
        // probe through the manager.
        let store = Arc::new(MemSessionStore::new()) as Arc<dyn SessionStore>;
        let expired = Session {
            id: "sess_expired".to_string(),
            user_id: "user_x".to_string(),
            csrf_token: "csrf_expired".to_string(),
            created_at: now_secs() - 1000.0,
            expires_at: now_secs() - 1.0,
            ip_hash: None,
            user_agent_hash: None,
        };
        store.create(&expired).await.unwrap();
        let mgr = SessionManager::with_default_duration(store);
        assert!(mgr.resolve("sess_expired").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn rotate_returns_new_id_with_same_user_and_expiry() {
        let mgr = manager();
        let original = mgr.create("user_bob").await.unwrap();
        let rotated = mgr.rotate(&original.id).await.unwrap().unwrap();
        assert_ne!(rotated.id, original.id);
        assert_eq!(rotated.user_id, original.user_id);
        assert!((rotated.expires_at - original.expires_at).abs() < f64::EPSILON);
        // Old id is gone after rotation.
        assert!(mgr.resolve(&original.id).await.unwrap().is_none());
        // New id resolves.
        assert!(mgr.resolve(&rotated.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn revoke_drops_the_session() {
        let mgr = manager();
        let s = mgr.create("user_eve").await.unwrap();
        assert!(mgr.revoke(&s.id).await.unwrap());
        assert!(mgr.resolve(&s.id).await.unwrap().is_none());
        // Revoking again returns false (idempotent path).
        assert!(!mgr.revoke(&s.id).await.unwrap());
    }

    #[tokio::test]
    async fn revoke_for_user_drops_every_session_for_that_user() {
        let mgr = manager();
        let _s1 = mgr.create("user_multi").await.unwrap();
        let _s2 = mgr.create("user_multi").await.unwrap();
        let _other = mgr.create("user_other").await.unwrap();
        let dropped = mgr.revoke_for_user("user_multi").await.unwrap();
        assert_eq!(dropped, 2);
    }

    #[test]
    fn cookie_for_https_url_is_secure_httponly_lax() {
        let session = Session {
            id: "sess_abc".to_string(),
            user_id: "u".to_string(),
            csrf_token: "csrf_abc".to_string(),
            created_at: now_secs(),
            expires_at: now_secs() + 3600.0,
            ip_hash: None,
            user_agent_hash: None,
        };
        let url = Url::parse("https://app.example.com").unwrap();
        let cookie = cookie_for(&session, &url);
        assert_eq!(cookie.name(), SESSION_COOKIE);
        assert_eq!(cookie.value(), "sess_abc");
        assert_eq!(cookie.http_only(), Some(true));
        assert_eq!(cookie.secure(), Some(true));
        assert_eq!(cookie.same_site(), Some(SameSite::Lax));
        assert_eq!(cookie.path(), Some("/"));
    }

    #[test]
    fn csrf_cookie_is_not_http_only() {
        let session = Session {
            id: "sess_abc".to_string(),
            user_id: "u".to_string(),
            csrf_token: "csrf_abc".to_string(),
            created_at: now_secs(),
            expires_at: now_secs() + 3600.0,
            ip_hash: None,
            user_agent_hash: None,
        };
        let cookie = csrf_cookie_for(&session);
        assert_eq!(cookie.name(), CSRF_COOKIE);
        assert_eq!(cookie.value(), "csrf_abc");
        // CSRF token must be readable by client JS.
        assert_eq!(cookie.http_only(), Some(false));
    }

    #[test]
    fn cookie_for_http_url_is_not_secure() {
        let session = Session {
            id: "sess_abc".to_string(),
            user_id: "u".to_string(),
            csrf_token: "csrf_abc".to_string(),
            created_at: now_secs(),
            expires_at: now_secs() + 3600.0,
            ip_hash: None,
            user_agent_hash: None,
        };
        let url = Url::parse("http://localhost:3000").unwrap();
        let cookie = cookie_for(&session, &url);
        // Local-dev HTTP must not set Secure or the browser drops the cookie.
        assert_eq!(cookie.secure(), Some(false));
    }

    // ---- Passkey login security regressions (audit: session.rs) -------
    //
    // The three defects these cover:
    //   (a) trusted a client-supplied credential list
    //   (b) never enforced / persisted the sign counter
    //   (c) never minted a session on success
    //
    // A full browser ceremony needs an authenticator simulator; these
    // target the layers we own (request shape, store round-trip, session
    // minting + the server-side credential resolution path).

    use crate::ctx::AuthCtx;
    use crate::passkey::{PasskeyConfig, PasskeyManager};
    use crate::store::UserStore;
    use crate::store::types::{PasskeyCred, SignupInvite, User};

    /// Minimal in-memory user store for the handler tests. Keyed by
    /// user_id; carries passkeys + a tiny user table.
    #[derive(Default)]
    struct MemUserStore {
        users: Mutex<HashMap<String, User>>,
        passkeys: Mutex<HashMap<String, Vec<PasskeyCred>>>,
        invites: Mutex<HashMap<String, SignupInvite>>,
        tenant_names: Mutex<HashMap<String, String>>,
        passwords: Mutex<HashMap<String, String>>,
    }

    #[async_trait::async_trait]
    impl UserStore for MemUserStore {
        async fn create_user(&self, user: &User) -> anyhow::Result<()> {
            let mut stored = user.clone();
            if stored.did_slug.is_none() {
                stored.did_slug = Some(stored.did_slug());
            }
            self.users.lock().unwrap().insert(stored.id.clone(), stored);
            Ok(())
        }
        async fn get_user_by_id(&self, id: &str) -> anyhow::Result<Option<User>> {
            Ok(self.users.lock().unwrap().get(id).cloned())
        }
        async fn auth_epoch(&self, user_id: &str) -> anyhow::Result<Option<i64>> {
            Ok(self
                .users
                .lock()
                .unwrap()
                .contains_key(user_id)
                .then_some(0))
        }
        async fn set_password_hash_at_epoch(
            &self,
            user_id: &str,
            hash: &str,
            _epoch: i64,
        ) -> anyhow::Result<bool> {
            self.set_password_hash(user_id, hash).await.map(|()| true)
        }
        async fn add_passkey_at_epoch(
            &self,
            user_id: &str,
            cred: &PasskeyCred,
            _epoch: i64,
        ) -> anyhow::Result<bool> {
            self.add_passkey(user_id, cred).await.map(|()| true)
        }
        async fn get_user_by_email(&self, email: &str) -> anyhow::Result<Option<User>> {
            Ok(self
                .users
                .lock()
                .unwrap()
                .values()
                .find(|u| u.email.as_deref() == Some(email))
                .cloned())
        }
        async fn update_user(&self, user: &User) -> anyhow::Result<()> {
            self.users
                .lock()
                .unwrap()
                .insert(user.id.clone(), user.clone());
            Ok(())
        }
        async fn list_users(
            &self,
            _limit: i64,
            _offset: i64,
            _search: Option<&str>,
        ) -> anyhow::Result<Vec<User>> {
            Ok(vec![])
        }
        async fn count_users(&self, _search: Option<&str>) -> anyhow::Result<i64> {
            Ok(0)
        }
        async fn delete_user(&self, id: &str) -> anyhow::Result<bool> {
            Ok(self.users.lock().unwrap().remove(id).is_some())
        }
        async fn get_tenant_name(&self, user_id: &str) -> anyhow::Result<Option<String>> {
            Ok(self.tenant_names.lock().unwrap().get(user_id).cloned())
        }
        async fn set_tenant_name(&self, user_id: &str, name: &str) -> anyhow::Result<()> {
            self.tenant_names
                .lock()
                .unwrap()
                .insert(user_id.to_string(), name.to_string());
            Ok(())
        }
        async fn set_password_hash(&self, user_id: &str, hash: &str) -> anyhow::Result<()> {
            self.passwords
                .lock()
                .unwrap()
                .insert(user_id.to_string(), hash.to_string());
            Ok(())
        }
        async fn get_password_hash(&self, user_id: &str) -> anyhow::Result<Option<String>> {
            Ok(self.passwords.lock().unwrap().get(user_id).cloned())
        }
        async fn list_passkeys(&self, user_id: &str) -> anyhow::Result<Vec<PasskeyCred>> {
            Ok(self
                .passkeys
                .lock()
                .unwrap()
                .get(user_id)
                .cloned()
                .unwrap_or_default())
        }
        async fn add_passkey(&self, user_id: &str, cred: &PasskeyCred) -> anyhow::Result<()> {
            self.passkeys
                .lock()
                .unwrap()
                .entry(user_id.to_string())
                .or_default()
                .push(cred.clone());
            Ok(())
        }
        async fn remove_passkey(&self, _credential_id: &[u8]) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn get_passkey(
            &self,
            credential_id: &[u8],
        ) -> anyhow::Result<Option<(String, PasskeyCred)>> {
            let guard = self.passkeys.lock().unwrap();
            for (uid, creds) in guard.iter() {
                if let Some(c) = creds.iter().find(|c| c.credential_id == credential_id) {
                    return Ok(Some((uid.clone(), c.clone())));
                }
            }
            Ok(None)
        }
        async fn update_passkey_counter(
            &self,
            credential_id: &[u8],
            sign_count: u32,
            passkey_json: &str,
        ) -> anyhow::Result<bool> {
            let mut guard = self.passkeys.lock().unwrap();
            for creds in guard.values_mut() {
                if let Some(c) = creds.iter_mut().find(|c| c.credential_id == credential_id) {
                    c.sign_count = sign_count;
                    c.passkey_json = Some(passkey_json.to_string());
                    return Ok(true);
                }
            }
            Ok(false)
        }
        async fn link_upstream(
            &self,
            _user_id: &str,
            _provider: &str,
            _subject: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get_user_by_upstream(
            &self,
            _provider: &str,
            _subject: &str,
        ) -> anyhow::Result<Option<User>> {
            Ok(None)
        }
        async fn list_upstream_for_user(
            &self,
            _user_id: &str,
        ) -> anyhow::Result<Vec<(String, String)>> {
            Ok(vec![])
        }
        async fn create_signup_invite(&self, invite: &SignupInvite) -> anyhow::Result<()> {
            self.invites
                .lock()
                .unwrap()
                .insert(invite.code_hash.clone(), invite.clone());
            Ok(())
        }
        async fn redeem_signup_invite(
            &self,
            code_hash: &str,
            user_id: &str,
            now: f64,
        ) -> anyhow::Result<bool> {
            let mut guard = self.invites.lock().unwrap();
            match guard.get_mut(code_hash) {
                Some(inv)
                    if inv.used_at.is_none()
                        && inv.revoked_at.is_none()
                        && inv.expires_at.is_none_or(|exp| exp > now) =>
                {
                    inv.used_by_user_id = Some(user_id.to_string());
                    inv.used_at = Some(now);
                    Ok(true)
                }
                _ => Ok(false),
            }
        }
        async fn list_signup_invites(&self) -> anyhow::Result<Vec<SignupInvite>> {
            let mut rows: Vec<SignupInvite> =
                self.invites.lock().unwrap().values().cloned().collect();
            rows.sort_by(|a, b| b.created_at.partial_cmp(&a.created_at).unwrap());
            Ok(rows)
        }
        async fn create_signup_invite_within_quota(
            &self,
            invite: &SignupInvite,
            limit: i64,
        ) -> anyhow::Result<bool> {
            let mut guard = self.invites.lock().unwrap();
            let live = guard
                .values()
                .filter(|i| {
                    i.created_by_tenant == invite.created_by_tenant
                        && i.revoked_at.is_none()
                        && (i.used_at.is_some()
                            || i.expires_at.is_none_or(|exp| exp > invite.created_at))
                })
                .count();
            if i64::try_from(live).unwrap_or(i64::MAX) >= limit {
                return Ok(false);
            }
            guard.insert(invite.code_hash.clone(), invite.clone());
            Ok(true)
        }
        async fn get_signup_invite(&self, code_hash: &str) -> anyhow::Result<Option<SignupInvite>> {
            Ok(self.invites.lock().unwrap().get(code_hash).cloned())
        }
        async fn list_signup_invites_for_tenant(
            &self,
            tenant_id: &str,
        ) -> anyhow::Result<Vec<SignupInvite>> {
            let mut rows: Vec<SignupInvite> = self
                .invites
                .lock()
                .unwrap()
                .values()
                .filter(|i| i.created_by_tenant.as_deref() == Some(tenant_id))
                .cloned()
                .collect();
            rows.sort_by(|a, b| b.created_at.partial_cmp(&a.created_at).unwrap());
            Ok(rows)
        }
        async fn revoke_signup_invite(
            &self,
            tenant_id: &str,
            code_hash: &str,
            now: f64,
        ) -> anyhow::Result<bool> {
            let mut guard = self.invites.lock().unwrap();
            match guard.get_mut(code_hash) {
                Some(i)
                    if i.created_by_tenant.as_deref() == Some(tenant_id)
                        && i.used_at.is_none()
                        && i.revoked_at.is_none() =>
                {
                    i.revoked_at = Some(now);
                    Ok(true)
                }
                _ => Ok(false),
            }
        }
        async fn mark_signup_invite_sent(
            &self,
            tenant_id: &str,
            code_hash: &str,
            email: &str,
        ) -> anyhow::Result<bool> {
            let mut guard = self.invites.lock().unwrap();
            match guard.get_mut(code_hash) {
                Some(i)
                    if i.created_by_tenant.as_deref() == Some(tenant_id)
                        && i.used_at.is_none()
                        && i.revoked_at.is_none() =>
                {
                    i.sent_to_email = Some(email.to_string());
                    Ok(true)
                }
                _ => Ok(false),
            }
        }
    }

    const TEST_ORIGIN: &str = "http://localhost:3000";

    async fn test_passkey_manager(users: Arc<dyn UserStore>) -> PasskeyManager {
        let pool = crate::passkey::ceremony::migrated_sqlite_pool().await;
        test_passkey_manager_on(users, pool)
    }

    fn test_passkey_manager_on(
        users: Arc<dyn UserStore>,
        pool: sqlx::SqlitePool,
    ) -> PasskeyManager {
        let cfg = PasskeyConfig {
            rp_id: "localhost".to_string(),
            rp_name: "Assay Test".to_string(),
            origin: Url::parse(TEST_ORIGIN).unwrap(),
        };
        let ceremonies = crate::passkey::ceremony::SqliteCeremonyStore::new(pool).into_dyn();
        PasskeyManager::new(cfg, users, ceremonies).unwrap()
    }

    async fn body_json(resp: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
    }

    fn set_cookie_values(resp: &Response) -> Vec<String> {
        resp.headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(|s| s.to_string()))
            .collect()
    }

    /// Defect (a): the request shape no longer carries a client-supplied
    /// credential list — a stray `passkeys` array is silently ignored, so
    /// a client can never inject the credential set the server matches
    /// against. (The allowed list is resolved server-side from the store.)
    #[test]
    fn auth_start_body_ignores_client_supplied_credential_list() {
        // Old attack shape: client tries to smuggle its own credentials.
        let raw = serde_json::json!({
            "user_id": "user_victim",
            "passkeys": [{"attacker": "controlled-credential"}]
        });
        let body: PasskeyAuthStartBody =
            serde_json::from_value(raw).expect("user_id-only body deserialises");
        assert_eq!(body.user_id, "user_victim");
        // The struct has exactly one field — there is nowhere for a
        // client credential list to land. This is enforced at the type
        // level: if someone re-adds a `passkeys` field this test's
        // companion (the handler test below) still proves the store is
        // the only credential source.
    }

    /// Defect (a), behavioural: `passkey_auth_start` resolves allowed
    /// credentials SERVER-SIDE. A user with no stored passkeys gets an
    /// unauthorized response — there is no client-supplied list that
    /// could substitute for the empty server store.
    #[tokio::test]
    async fn auth_start_uses_server_store_not_client_input() {
        let users: Arc<dyn UserStore> = Arc::new(MemUserStore::default());
        let sessions: Arc<dyn SessionStore> = Arc::new(MemSessionStore::new());
        let ctx =
            AuthCtx::new(users.clone(), sessions).with_passkeys(test_passkey_manager(users).await);

        let resp = passkey_auth_start(
            State(ctx),
            Json(PasskeyAuthStartBody {
                user_id: "user_with_no_keys".to_string(),
            }),
        )
        .await;
        // No server-side credentials → fail closed, regardless of what a
        // client might have wanted to present.
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// Sign-up: a valid invite redeems once, mints a session for the
    /// new passkey-only user, and a second redemption of the same code
    /// fails without creating another user.
    #[tokio::test]
    async fn signup_start_redeems_invite_once() {
        let users = Arc::new(MemUserStore::default());
        let sessions: Arc<dyn SessionStore> = Arc::new(MemSessionStore::new());
        let ctx = AuthCtx::new(users.clone() as Arc<dyn UserStore>, sessions);
        let code = "test-invite-code-1234";
        users
            .create_signup_invite(&SignupInvite {
                code_hash: invite_code_hash(code),
                created_at: now_secs(),
                expires_at: None,
                used_by_user_id: None,
                used_at: None,
                created_by_tenant: None,
                sent_to_email: None,
                revoked_at: None,
            })
            .await
            .unwrap();

        let body = || {
            Json(SignupStartBody {
                invite_code: code.to_string(),
                display_name: "Deepbrain".to_string(),
                org_name: None,
                email: None,
                password: None,
            })
        };
        let resp = signup_start(State(ctx.clone()), HeaderMap::new(), body()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(users.users.lock().unwrap().len(), 1);

        let resp2 = signup_start(State(ctx), HeaderMap::new(), body()).await;
        assert_eq!(resp2.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(users.users.lock().unwrap().len(), 1);
    }

    async fn seed_signup_invite(users: &MemUserStore, code: &str) {
        users
            .create_signup_invite(&SignupInvite {
                code_hash: invite_code_hash(code),
                created_at: now_secs(),
                expires_at: None,
                used_by_user_id: None,
                used_at: None,
                created_by_tenant: None,
                sent_to_email: None,
                revoked_at: None,
            })
            .await
            .unwrap();
    }

    /// Strangers can push an email past the slowdown ceiling and hold every
    /// pause permit; the owner's correct password must still sign in.
    #[cfg(feature = "auth-password")]
    #[tokio::test]
    async fn a_slowed_email_with_no_pause_permit_still_signs_in() {
        let users = Arc::new(MemUserStore::default());
        let sessions: Arc<dyn SessionStore> = Arc::new(MemSessionStore::new());
        let guard = login_guard::LoginGuard::bounded(
            login_guard::FAILURE_WINDOW,
            client_ip::ClientIpConfig::default(),
            login_guard::MAX_TRACKED_KEYS,
            0,
        );
        let ctx =
            AuthCtx::new(users.clone() as Arc<dyn UserStore>, sessions).with_login_guard(guard);
        let code = "pw-invite-code-9998";
        seed_signup_invite(&users, code).await;
        let resp = signup_start(
            State(ctx.clone()),
            HeaderMap::new(),
            Json(SignupStartBody {
                invite_code: code.to_string(),
                display_name: "Owner".to_string(),
                org_name: None,
                email: Some("owner@example.com".to_string()),
                password: Some("correct horse battery".to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let keys = login_guard::LoginKeys::new("owner@example.com", None);
        for _ in 0..login_guard::EMAIL_FAILURE_CEILING {
            ctx.login_guard.record_failure(&keys);
        }

        let login = login_post(
            State(ctx),
            client_ip::PeerIp(None),
            HeaderMap::new(),
            Json(LoginBody {
                email: "owner@example.com".to_string(),
                password: "correct horse battery".to_string(),
            }),
        )
        .await;
        assert_eq!(login.status(), StatusCode::OK);
    }

    #[cfg(feature = "auth-password")]
    #[tokio::test]
    async fn signup_with_password_allows_password_login() {
        let users = Arc::new(MemUserStore::default());
        let sessions: Arc<dyn SessionStore> = Arc::new(MemSessionStore::new());
        let ctx = AuthCtx::new(users.clone() as Arc<dyn UserStore>, sessions);
        let code = "pw-invite-code-9999";
        seed_signup_invite(&users, code).await;

        let resp = signup_start(
            State(ctx.clone()),
            HeaderMap::new(),
            Json(SignupStartBody {
                invite_code: code.to_string(),
                display_name: "Owner".to_string(),
                org_name: None,
                email: Some("owner@example.com".to_string()),
                password: Some("correct horse battery".to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(users.users.lock().unwrap().len(), 1);

        let login = login_post(
            State(ctx.clone()),
            client_ip::PeerIp(None),
            HeaderMap::new(),
            Json(LoginBody {
                email: "owner@example.com".to_string(),
                password: "correct horse battery".to_string(),
            }),
        )
        .await;
        assert_eq!(login.status(), StatusCode::OK);

        let bad = login_post(
            State(ctx),
            client_ip::PeerIp(None),
            HeaderMap::new(),
            Json(LoginBody {
                email: "owner@example.com".to_string(),
                password: "wrong password wrong".to_string(),
            }),
        )
        .await;
        assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
    }

    #[cfg(feature = "auth-password")]
    #[tokio::test]
    async fn signup_password_requires_email_and_length_without_burning_invite() {
        let users = Arc::new(MemUserStore::default());
        let sessions: Arc<dyn SessionStore> = Arc::new(MemSessionStore::new());
        let ctx = AuthCtx::new(users.clone() as Arc<dyn UserStore>, sessions);
        let code = "pw-invite-code-8888";
        seed_signup_invite(&users, code).await;

        let no_email = signup_start(
            State(ctx.clone()),
            HeaderMap::new(),
            Json(SignupStartBody {
                invite_code: code.to_string(),
                display_name: "Owner".to_string(),
                org_name: None,
                email: None,
                password: Some("correct horse battery".to_string()),
            }),
        )
        .await;
        assert_eq!(no_email.status(), StatusCode::BAD_REQUEST);
        assert_eq!(users.users.lock().unwrap().len(), 0);

        let short = signup_start(
            State(ctx.clone()),
            HeaderMap::new(),
            Json(SignupStartBody {
                invite_code: code.to_string(),
                display_name: "Owner".to_string(),
                org_name: None,
                email: Some("owner@example.com".to_string()),
                password: Some("short".to_string()),
            }),
        )
        .await;
        assert_eq!(short.status(), StatusCode::BAD_REQUEST);
        assert_eq!(users.users.lock().unwrap().len(), 0);

        let valid = signup_start(
            State(ctx),
            HeaderMap::new(),
            Json(SignupStartBody {
                invite_code: code.to_string(),
                display_name: "Owner".to_string(),
                org_name: None,
                email: Some("owner@example.com".to_string()),
                password: Some("correct horse battery".to_string()),
            }),
        )
        .await;
        assert_eq!(valid.status(), StatusCode::OK);
        assert_eq!(users.users.lock().unwrap().len(), 1);
    }

    /// Defect (b): the sign counter round-trips through the store. The
    /// stored `PasskeyCred` carries both the persisted `sign_count` and
    /// the serialised `Passkey` blob; `update_passkey_counter` bumps both
    /// and a re-read observes the new value. This is the persistence half
    /// of clone detection — without it the library could never compare
    /// against a moving counter.
    #[tokio::test]
    async fn sign_counter_persists_through_store_round_trip() {
        let users: Arc<dyn UserStore> = Arc::new(MemUserStore::default());
        let cred_id = vec![1u8, 2, 3, 4];
        let cred = PasskeyCred {
            credential_id: cred_id.clone(),
            public_key: vec![9, 9, 9],
            sign_count: 5,
            transports: vec![],
            created_at: now_secs(),
            passkey_json: Some("{\"blob\":\"v5\"}".to_string()),
        };
        users.add_passkey("user_a", &cred).await.unwrap();

        // Owner + blob resolve from the credential id alone (no client
        // identity trusted).
        let (owner, fetched) = users.get_passkey(&cred_id).await.unwrap().unwrap();
        assert_eq!(owner, "user_a");
        assert_eq!(fetched.sign_count, 5);
        assert!(fetched.passkey_json.is_some());

        // Persist a counter bump (what the finish handler does on a
        // legitimate, advancing authentication).
        let updated = users
            .update_passkey_counter(&cred_id, 6, "{\"blob\":\"v6\"}")
            .await
            .unwrap();
        assert!(updated);
        let (_, after) = users.get_passkey(&cred_id).await.unwrap().unwrap();
        assert_eq!(after.sign_count, 6);
        assert_eq!(after.passkey_json.as_deref(), Some("{\"blob\":\"v6\"}"));
    }

    /// Defect (b), library policy: a stored credential whose blob is
    /// missing (legacy row) fails closed on reconstruction rather than
    /// silently authenticating with a zero counter.
    #[test]
    fn legacy_credential_without_blob_fails_closed() {
        let legacy = PasskeyCred {
            credential_id: vec![7, 7],
            public_key: vec![1],
            sign_count: 0,
            transports: vec![],
            created_at: now_secs(),
            passkey_json: None,
        };
        let err = crate::passkey::cred_to_passkey(&legacy);
        assert!(err.is_err(), "legacy row must not yield a usable Passkey");
    }

    /// Defect (c): a successful authentication mints a REAL session —
    /// same store, same cookie pair, same attributes as the password
    /// path. We drive the shared minting helper the passkey finish
    /// handler uses and assert the session is resolvable and the cookies
    /// are set.
    #[tokio::test]
    async fn successful_auth_mints_a_real_resolvable_session() {
        let users: Arc<dyn UserStore> = Arc::new(MemUserStore::default());
        let store = Arc::new(MemSessionStore::new());
        let sessions: Arc<dyn SessionStore> = store.clone();
        users
            .create_user(&User {
                id: "user_real".to_string(),
                email: Some("real@example.com".to_string()),
                email_verified: true,
                display_name: None,
                created_at: now_secs(),
                did_slug: None,
            })
            .await
            .unwrap();
        let ctx = AuthCtx::new(users, sessions.clone());

        let resp = mint_session_response(
            &ctx,
            "user_real",
            Some("real@example.com".to_string()),
            None,
            ("password", &HeaderMap::new()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Both cookies (session + CSRF) must be set.
        let cookies = set_cookie_values(&resp);
        assert!(
            cookies.iter().any(|c| c.starts_with(SESSION_COOKIE)),
            "session cookie missing: {cookies:?}"
        );
        assert!(
            cookies.iter().any(|c| c.starts_with(CSRF_COOKIE)),
            "csrf cookie missing: {cookies:?}"
        );

        // The session is actually persisted + resolvable for the user.
        let body = body_json(resp).await;
        assert_eq!(body["user_id"], "user_real");
        let listed = sessions.list_for_user("user_real").await.unwrap();
        assert_eq!(listed.len(), 1, "exactly one session minted");
        let mgr = SessionManager::with_default_duration(sessions);
        assert!(
            mgr.resolve(&listed[0].id).await.unwrap().is_some(),
            "minted session resolves"
        );
    }

    // ---- Passkey registration is bound to the session's user ----------

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    /// Users `user_a` and `user_b`, a live session for `user_a`, and a
    /// passkey-enabled ctx. Returns the concrete store so tests can see
    /// what was persisted.
    async fn registration_fixture() -> (Arc<MemUserStore>, AuthCtx, String) {
        let users = Arc::new(MemUserStore::default());
        for (id, email) in [("user_a", "a@example.com"), ("user_b", "b@example.com")] {
            users
                .create_user(&User {
                    id: id.to_string(),
                    email: Some(email.to_string()),
                    email_verified: true,
                    display_name: None,
                    created_at: now_secs(),
                    did_slug: None,
                })
                .await
                .unwrap();
        }
        let dyn_users: Arc<dyn UserStore> = users.clone();
        let sessions: Arc<dyn SessionStore> = Arc::new(MemSessionStore::new());
        let session = SessionManager::with_default_duration(sessions.clone())
            .create("user_a")
            .await
            .unwrap();
        let ctx = AuthCtx::new(dyn_users.clone(), sessions)
            .with_passkeys(test_passkey_manager(dyn_users).await);
        (users, ctx, session.id)
    }

    async fn post_json(
        ctx: AuthCtx,
        path: &str,
        session_id: Option<&str>,
        body: serde_json::Value,
    ) -> Response {
        let mut req = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        if let Some(sid) = session_id {
            req = req.header(header::COOKIE, format!("{SESSION_COOKIE}={sid}"));
        }
        router::<AuthCtx>()
            .with_state(ctx)
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    fn stored_passkey_count(users: &MemUserStore) -> usize {
        users.passkeys.lock().unwrap().values().map(Vec::len).sum()
    }

    async fn call(
        ctx: AuthCtx,
        method: &str,
        path: &str,
        session_id: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(sid) = session_id {
            req = req.header(header::COOKIE, format!("{SESSION_COOKIE}={sid}"));
        }
        let body = body.map(|b| Body::from(b.to_string())).unwrap_or_default();
        let resp = router::<AuthCtx>()
            .with_state(ctx)
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn password_set_first_time_needs_no_current() {
        let (_, ctx, sid) = registration_fixture().await;
        let (status, body) = call(
            ctx.clone(),
            "PUT",
            "/password",
            Some(&sid),
            Some(json!({"password": "correct horse battery"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["has_password"], json!(true));

        // Second set now requires the current password.
        let (status, _) = call(
            ctx.clone(),
            "PUT",
            "/password",
            Some(&sid),
            Some(json!({"password": "another long password"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = call(
            ctx.clone(),
            "PUT",
            "/password",
            Some(&sid),
            Some(json!({"password": "another long password", "current_password": "wrong password here"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _) = call(
            ctx.clone(),
            "PUT",
            "/password",
            Some(&sid),
            Some(json!({"password": "another long password", "current_password": "correct horse battery"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Short passwords are rejected before any current-password check.
        let (status, _) = call(
            ctx,
            "PUT",
            "/password",
            Some(&sid),
            Some(json!({"password": "short", "current_password": "another long password"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn whoami_includes_did_tenant_and_auth_methods() {
        let (_, ctx, sid) = registration_fixture().await;
        let (status, body) = call(ctx, "GET", "/whoami", Some(&sid), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["user_id"], json!("user_a"));
        assert_eq!(body["org_id"], json!("user_a"));
        assert_eq!(body["did"], json!("did:web:identity.example.test:user_a:a"));
        assert_eq!(body["has_password"], json!(false));
        assert_eq!(body["passkey_count"], json!(0));
    }

    #[tokio::test]
    async fn profile_update_changes_name_keeps_did() {
        let (users, ctx, sid) = registration_fixture().await;
        let (status, body) = call(
            ctx.clone(),
            "PUT",
            "/profile",
            Some(&sid),
            Some(json!({"display_name": "Alice A"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["display_name"], json!("Alice A"));
        assert_eq!(body["did"], json!("did:web:identity.example.test:user_a:a"));
        let stored = users.get_user_by_id("user_a").await.unwrap().unwrap();
        assert_eq!(stored.display_name.as_deref(), Some("Alice A"));

        let (status, _) = call(
            ctx.clone(),
            "PUT",
            "/profile",
            Some(&sid),
            Some(json!({"display_name": "  "})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = call(
            ctx,
            "PUT",
            "/profile",
            None,
            Some(json!({"display_name": "Nope"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn human_did_resolves_only_for_matching_slug() {
        let (users, _, _) = registration_fixture().await;
        let doc = crate::agent_identity::resolve_human_did_document(users.as_ref(), "user_a", "a")
            .await
            .expect("human DID resolves");
        assert_eq!(doc["id"], json!("did:web:identity.example.test:user_a:a"));
        assert!(
            crate::agent_identity::resolve_human_did_document(users.as_ref(), "user_a", "alice",)
                .await
                .is_none()
        );
        assert!(
            crate::agent_identity::resolve_human_did_document(users.as_ref(), "user_missing", "a",)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn register_start_without_a_session_is_unauthorized() {
        let (_, ctx, _) = registration_fixture().await;
        let body = json!({"user_id": "user_b", "user_name": "b", "display_name": "b"});

        let resp = post_json(ctx.clone(), "/passkey/register/start", None, body.clone()).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = post_json(ctx, "/passkey/register/start", Some("not-a-session"), body).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn register_finish_without_a_session_is_unauthorized_and_stores_nothing() {
        let (users, ctx, _) = registration_fixture().await;
        let body = json!({"user_id": "user_b", "nonce": "pkc_x", "response": {}});

        let resp = post_json(ctx.clone(), "/passkey/register/finish", None, body.clone()).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = post_json(ctx, "/passkey/register/finish", Some("not-a-session"), body).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(stored_passkey_count(&users), 0);
    }

    #[tokio::test]
    async fn register_start_for_another_user_is_forbidden() {
        let (_, ctx, sid) = registration_fixture().await;
        let body = json!({"user_id": "user_b", "user_name": "b", "display_name": "b"});

        let resp = post_json(ctx, "/passkey/register/start", Some(&sid), body).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn register_finish_for_another_user_is_forbidden_and_stores_nothing() {
        let (users, ctx, sid) = registration_fixture().await;
        let body = json!({"user_id": "user_b", "nonce": "pkc_x", "response": {}});

        let resp = post_json(ctx, "/passkey/register/finish", Some(&sid), body).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(stored_passkey_count(&users), 0);
    }

    /// The ceremony is always for the session's user: the WebAuthn user
    /// handle is derived from the session user id, and the names default
    /// from the user record when the body omits them.
    #[tokio::test]
    async fn register_start_with_a_session_registers_the_session_user() {
        let (_, ctx, sid) = registration_fixture().await;
        let expected_handle = data_encoding::BASE64URL_NOPAD
            .encode(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b"user_a").as_bytes());

        for body in [json!({}), json!({"user_id": "user_a"})] {
            let resp = post_json(ctx.clone(), "/passkey/register/start", Some(&sid), body).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let body = body_json(resp).await;
            let user = &body["challenge"]["publicKey"]["user"];
            assert_eq!(user["id"], expected_handle.as_str(), "{body}");
            assert_eq!(user["name"], "a@example.com", "{body}");
            assert!(body["nonce"].as_str().is_some_and(|s| !s.is_empty()));
        }
    }

    // ---- Passkey ceremony state is held server-side --------------------

    use crate::passkey::ceremony::{CEREMONY_TTL, CeremonyLimits};
    use sha2::Digest;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Moves the ceremony probe and reads the ceremony table.
    struct Probe {
        secs: Arc<AtomicU64>,
        pool: sqlx::SqlitePool,
    }

    impl Probe {
        fn advance(&self, secs: u64) {
            self.secs.fetch_add(secs, Ordering::SeqCst);
        }

        async fn pending(&self) -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM auth.passkey_ceremonies")
                .fetch_one(&self.pool)
                .await
                .unwrap()
        }
    }

    const INVALID_CEREMONY: &str = "invalid or expired passkey ceremony";

    /// A stored credential `auth/start` can rebuild into a `Passkey`.
    const TEST_PASSKEY_JSON: &str = r#"{"cred":{"cred_id":"uZcVDBVS68E_MtAgeQpElJxldF_6cY9sSvbWqx_qRh8wiu42lyRBRmh5yFeD_r9k130dMbFHBHI9RTFgdJQIzQ","cred":{"type_":"ES256","key":{"EC_EC2":{"curve":"SECP256R1","x":[194,126,127,109,252,23,131,21,252,6,223,99,44,254,140,27,230,17,94,5,133,28,104,41,144,69,171,149,161,26,200,243],"y":[143,123,183,156,24,178,21,248,117,159,162,69,171,52,188,252,26,59,6,47,103,92,19,58,117,103,249,0,219,8,95,196]}}},"counter":0,"user_verified":false,"backup_eligible":false,"backup_state":false,"registration_policy":"preferred","extensions":{"cred_protect":"NotRequested","hmac_create_secret":"NotRequested"},"attestation":{"data":"None","metadata":"None"},"attestation_format":"none"}}"#;

    /// `registration_fixture` plus a passkey stored for `user_a`, and a
    /// ceremony store whose probe the test advances by hand.
    async fn ceremony_fixture(
        total: i64,
        per_user: i64,
    ) -> (Arc<MemUserStore>, AuthCtx, String, Probe) {
        let (users, ctx, sid) = registration_fixture().await;
        users
            .add_passkey(
                "user_a",
                &PasskeyCred {
                    credential_id: vec![1, 2, 3],
                    public_key: vec![],
                    sign_count: 0,
                    transports: vec![],
                    created_at: now_secs(),
                    passkey_json: Some(TEST_PASSKEY_JSON.to_string()),
                },
            )
            .await
            .unwrap();
        let secs = Arc::new(AtomicU64::new(0));
        let tick = secs.clone();
        let pool = crate::passkey::ceremony::migrated_sqlite_pool().await;
        let dyn_users: Arc<dyn UserStore> = users.clone();
        let mgr = test_passkey_manager_on(dyn_users, pool.clone()).with_ceremony_clock(
            CeremonyLimits { total, per_user },
            Arc::new(move || 1_000_000.0 + tick.load(Ordering::SeqCst) as f64),
        );
        let mut ctx = ctx;
        ctx.passkeys = Some(mgr);
        (users, ctx, sid, Probe { secs, pool })
    }

    fn start_body(path: &str) -> serde_json::Value {
        if path == AUTH_START {
            json!({"user_id": "user_a"})
        } else {
            json!({})
        }
    }

    async fn start(ctx: &AuthCtx, path: &str, sid: Option<&str>) -> (StatusCode, String) {
        let resp = post_json(ctx.clone(), path, sid, start_body(path)).await;
        let status = resp.status();
        let nonce = body_json(resp).await["nonce"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        (status, nonce)
    }

    /// Posts a finish with a well-formed nonce and a response the library
    /// cannot decode; returns the status and the error text.
    async fn finish(
        ctx: &AuthCtx,
        path: &str,
        sid: Option<&str>,
        nonce: &str,
    ) -> (StatusCode, String) {
        let resp = post_json(
            ctx.clone(),
            path,
            sid,
            json!({"nonce": nonce, "response": {}}),
        )
        .await;
        let status = resp.status();
        let error = body_json(resp).await["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        (status, error)
    }

    const REG_START: &str = "/passkey/register/start";
    const REG_FINISH: &str = "/passkey/register/finish";
    const AUTH_START: &str = "/passkey/auth/start";
    const AUTH_FINISH: &str = "/passkey/auth/finish";

    #[tokio::test]
    async fn start_returns_a_nonce_and_never_the_ceremony_state() {
        let (_, ctx, sid, probe) = ceremony_fixture(10, 10).await;
        for path in [REG_START, AUTH_START] {
            let resp = post_json(ctx.clone(), path, Some(&sid), start_body(path)).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            let body = body_json(resp).await;
            let nonce = body["nonce"].as_str().unwrap();
            assert!(nonce.len() >= 4 + 22, "nonce carries >= 128 bits: {nonce}");
            assert!(body.get("state").is_none(), "{body}");
            let hash = data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(nonce.as_bytes()));
            let stored: Vec<String> =
                sqlx::query_scalar("SELECT nonce_hash FROM auth.passkey_ceremonies")
                    .fetch_all(&probe.pool)
                    .await
                    .unwrap();
            assert!(stored.contains(&hash), "stored under the nonce's hash");
            assert!(!stored.iter().any(|h| h == nonce), "raw nonce never stored");
            assert!(
                body["challenge"]["publicKey"]["challenge"].is_string(),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn finish_with_an_unknown_nonce_is_refused() {
        let (_, ctx, sid, _) = ceremony_fixture(10, 10).await;
        let (status, error) = finish(&ctx, REG_FINISH, Some(&sid), "pkc_unknown").await;
        assert_eq!(
            (status, error.as_str()),
            (StatusCode::BAD_REQUEST, INVALID_CEREMONY)
        );
        let (status, error) = finish(&ctx, AUTH_FINISH, None, "pkc_unknown").await;
        assert_eq!(
            (status, error.as_str()),
            (StatusCode::BAD_REQUEST, INVALID_CEREMONY)
        );
    }

    /// The first finish gets past the nonce (and fails on the response);
    /// the second finds the nonce already spent.
    #[tokio::test]
    async fn a_nonce_cannot_be_used_twice() {
        let (_, ctx, sid, _) = ceremony_fixture(10, 10).await;
        for (start_path, finish_path) in [(REG_START, REG_FINISH), (AUTH_START, AUTH_FINISH)] {
            let (_, nonce) = start(&ctx, start_path, Some(&sid)).await;
            let (_, first) = finish(&ctx, finish_path, Some(&sid), &nonce).await;
            assert!(
                first.starts_with("decode response"),
                "{finish_path}: {first}"
            );
            let (status, second) = finish(&ctx, finish_path, Some(&sid), &nonce).await;
            assert_eq!(
                (status, second.as_str()),
                (StatusCode::BAD_REQUEST, INVALID_CEREMONY)
            );
        }
    }

    #[tokio::test]
    async fn an_expired_nonce_is_refused() {
        let (_, ctx, sid, probe) = ceremony_fixture(10, 10).await;
        for (start_path, finish_path) in [(REG_START, REG_FINISH), (AUTH_START, AUTH_FINISH)] {
            let (_, nonce) = start(&ctx, start_path, Some(&sid)).await;
            probe.advance(CEREMONY_TTL.as_secs());
            let (status, error) = finish(&ctx, finish_path, Some(&sid), &nonce).await;
            assert_eq!(
                (status, error.as_str()),
                (StatusCode::BAD_REQUEST, INVALID_CEREMONY)
            );
        }
    }

    #[tokio::test]
    async fn a_nonce_only_finishes_its_own_kind_of_ceremony() {
        let (_, ctx, sid, _) = ceremony_fixture(10, 10).await;
        let (_, reg_nonce) = start(&ctx, REG_START, Some(&sid)).await;
        let (_, error) = finish(&ctx, AUTH_FINISH, Some(&sid), &reg_nonce).await;
        assert_eq!(error, INVALID_CEREMONY);

        let (_, auth_nonce) = start(&ctx, AUTH_START, None).await;
        let (_, error) = finish(&ctx, REG_FINISH, Some(&sid), &auth_nonce).await;
        assert_eq!(error, INVALID_CEREMONY);
    }

    #[tokio::test]
    async fn a_registration_started_by_one_user_cannot_be_finished_by_another() {
        let (_, ctx, sid_a, _) = ceremony_fixture(10, 10).await;
        let sid_b = SessionManager::with_default_duration(ctx.sessions.clone())
            .create("user_b")
            .await
            .unwrap()
            .id;
        let (_, nonce) = start(&ctx, REG_START, Some(&sid_a)).await;
        let (status, error) = finish(&ctx, REG_FINISH, Some(&sid_b), &nonce).await;
        assert_eq!(
            (status, error.as_str()),
            (StatusCode::BAD_REQUEST, INVALID_CEREMONY)
        );
        // The attempt spent the nonce, so user A cannot use it either.
        let (_, error) = finish(&ctx, REG_FINISH, Some(&sid_a), &nonce).await;
        assert_eq!(error, INVALID_CEREMONY);
    }

    #[tokio::test]
    async fn finish_refuses_a_client_supplied_state_field() {
        for raw in [
            json!({"state": "{}", "response": {}}),
            json!({"nonce": "pkc_x", "state": "{}", "response": {}}),
        ] {
            assert!(
                serde_json::from_value::<PasskeyAuthFinishBody>(raw.clone()).is_err(),
                "{raw}"
            );
            assert!(
                serde_json::from_value::<PasskeyRegisterFinishBody>(raw.clone()).is_err(),
                "{raw}"
            );
        }
        let (_, ctx, _, _) = ceremony_fixture(10, 10).await;
        let (_, nonce) = start(&ctx, AUTH_START, None).await;
        let resp = post_json(
            ctx.clone(),
            AUTH_FINISH,
            None,
            json!({"nonce": nonce, "state": "{}", "response": {}}),
        )
        .await;
        assert!(resp.status().is_client_error(), "{}", resp.status());
        assert!(
            !set_cookie_values(&resp)
                .iter()
                .any(|c| c.starts_with(SESSION_COOKIE))
        );
    }

    async fn assert_spent(ctx: &AuthCtx, path: &str, sid: Option<&str>, nonce: &str) {
        let (_, error) = finish(ctx, path, sid, nonce).await;
        assert_eq!(error, INVALID_CEREMONY, "{nonce}");
    }

    async fn assert_live(ctx: &AuthCtx, path: &str, sid: Option<&str>, nonce: &str) {
        let (_, error) = finish(ctx, path, sid, nonce).await;
        assert!(error.starts_with("decode response"), "{nonce}: {error}");
    }

    /// Past the per-user limit a user's oldest ceremony of the same kind is
    /// evicted. Unauthenticated auth starts never evict the user's own
    /// session-bound registration, nor another user's ceremony.
    #[tokio::test]
    async fn pending_ceremonies_per_user_are_bounded() {
        let (_, ctx, sid_a, probe) = ceremony_fixture(10, 2).await;
        let sid_b = SessionManager::with_default_duration(ctx.sessions.clone())
            .create("user_b")
            .await
            .unwrap()
            .id;
        let (_, other) = start(&ctx, REG_START, Some(&sid_b)).await;
        let (_, own_registration) = start(&ctx, REG_START, Some(&sid_a)).await;
        let mut nonces = Vec::new();
        for _ in 0..3 {
            probe.advance(1);
            nonces.push(start(&ctx, AUTH_START, None).await.1);
        }
        assert_eq!(probe.pending().await, 4);
        assert_spent(&ctx, AUTH_FINISH, None, &nonces[0]).await;
        assert_live(&ctx, AUTH_FINISH, None, &nonces[2]).await;
        assert_live(&ctx, REG_FINISH, Some(&sid_b), &other).await;
        assert_live(&ctx, REG_FINISH, Some(&sid_a), &own_registration).await;
    }

    /// At the global limit the oldest ceremony is evicted instead of the
    /// new one being refused, so a full map never locks everyone out.
    #[tokio::test]
    async fn pending_ceremonies_are_bounded_by_evicting_the_oldest() {
        let (_, ctx, _, probe) = ceremony_fixture(2, 10).await;
        let mut nonces = Vec::new();
        for _ in 0..3 {
            probe.advance(1);
            let (status, nonce) = start(&ctx, AUTH_START, None).await;
            assert_eq!(status, StatusCode::OK);
            nonces.push(nonce);
        }
        assert_eq!(probe.pending().await, 2);
        assert_spent(&ctx, AUTH_FINISH, None, &nonces[0]).await;
        assert_live(&ctx, AUTH_FINISH, None, &nonces[2]).await;
    }

    #[tokio::test]
    async fn expired_ceremonies_are_purged_when_another_starts() {
        let (_, ctx, sid, probe) = ceremony_fixture(10, 10).await;
        start(&ctx, AUTH_START, None).await;
        start(&ctx, REG_START, Some(&sid)).await;
        assert_eq!(probe.pending().await, 2);
        probe.advance(CEREMONY_TTL.as_secs());
        start(&ctx, AUTH_START, None).await;
        assert_eq!(probe.pending().await, 1);
    }

    const LOGIN_START: &str = "/passkey/login/start";
    const LOGIN_FINISH: &str = "/passkey/login/finish";

    #[tokio::test]
    async fn discoverable_login_names_no_account_and_its_nonce_is_single_use() {
        let (_, ctx, _) = registration_fixture().await;
        let resp = post_json(ctx.clone(), LOGIN_START, None, json!({})).await;
        let status = resp.status();
        let start = body_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{start}");
        let pk = &start["challenge"]["publicKey"];
        assert!(
            pk["allowCredentials"].as_array().is_none_or(Vec::is_empty),
            "the authenticator picks the account: {pk}"
        );
        assert!(
            start["challenge"]
                .get("mediation")
                .is_none_or(|m| m.is_null())
        );

        let junk = json!({"nonce": start["nonce"], "response": {"id": "x"}});
        let first = post_json(ctx.clone(), LOGIN_FINISH, None, junk.clone()).await;
        assert_eq!(
            first.status(),
            StatusCode::BAD_REQUEST,
            "undecodable response"
        );
        let again = post_json(ctx, LOGIN_FINISH, None, junk).await;
        assert_eq!(
            again.status(),
            StatusCode::BAD_REQUEST,
            "nonce already spent"
        );
    }

    #[tokio::test]
    async fn an_account_bound_ceremony_cannot_finish_a_discoverable_login() {
        let (_, ctx, _) = registration_fixture().await;
        let (_, nonce) = start(&ctx, AUTH_START, None).await;
        let resp = post_json(
            ctx,
            LOGIN_FINISH,
            None,
            json!({"nonce": nonce, "response": {"id": "x"}}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    // ---- Full ceremonies against a software authenticator --------------

    use webauthn_authenticator_rs::WebauthnAuthenticator;
    use webauthn_authenticator_rs::softpasskey::SoftPasskey;
    use webauthn_rs::prelude::{CreationChallengeResponse, RequestChallengeResponse};

    type SoftAuthenticator = WebauthnAuthenticator<SoftPasskey>;

    fn soft_authenticator() -> SoftAuthenticator {
        WebauthnAuthenticator::new(SoftPasskey::new(true))
    }

    /// Registers a soft passkey for the session's user through the HTTP API.
    async fn soft_register(ctx: &AuthCtx, sid: &str, authenticator: &mut SoftAuthenticator) {
        let start = body_json(post_json(ctx.clone(), REG_START, Some(sid), json!({})).await).await;
        // The software authenticator cannot store resident keys: registering
        // with it proves a non-discoverable passkey still works.
        let challenge = start["challenge"].clone();
        let options: CreationChallengeResponse = serde_json::from_value(challenge).unwrap();
        let credential = authenticator
            .do_registration(Url::parse(TEST_ORIGIN).unwrap(), options)
            .unwrap();
        let resp = post_json(
            ctx.clone(),
            REG_FINISH,
            Some(sid),
            json!({"nonce": start["nonce"], "response": credential}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Starts authentication for `user_a` and has the soft passkey answer.
    async fn soft_assert(
        ctx: &AuthCtx,
        authenticator: &mut SoftAuthenticator,
    ) -> (serde_json::Value, serde_json::Value) {
        let start =
            body_json(post_json(ctx.clone(), AUTH_START, None, start_body(AUTH_START)).await).await;
        let options: RequestChallengeResponse =
            serde_json::from_value(start["challenge"].clone()).unwrap();
        let assertion = authenticator
            .do_authentication(Url::parse(TEST_ORIGIN).unwrap(), options)
            .unwrap();
        (
            start["nonce"].clone(),
            serde_json::to_value(assertion).unwrap(),
        )
    }

    #[tokio::test]
    async fn a_soft_passkey_registers_and_then_logs_in() {
        let (users, ctx, sid) = registration_fixture().await;
        let mut authenticator = soft_authenticator();
        soft_register(&ctx, &sid, &mut authenticator).await;
        assert_eq!(users.list_passkeys("user_a").await.unwrap().len(), 1);

        let (nonce, assertion) = soft_assert(&ctx, &mut authenticator).await;
        let resp = post_json(
            ctx.clone(),
            AUTH_FINISH,
            None,
            json!({"nonce": nonce, "response": assertion}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            set_cookie_values(&resp)
                .iter()
                .any(|c| c.starts_with(SESSION_COOKIE))
        );
        assert_eq!(body_json(resp).await["user_id"], "user_a");

        // The same assertion cannot be replayed under its spent nonce.
        let resp = post_json(
            ctx,
            AUTH_FINISH,
            None,
            json!({"nonce": nonce, "response": assertion}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// A credential that changed owner between start and finish does not
    /// log anyone in: the session goes only to the user bound at start.
    #[tokio::test]
    async fn auth_finish_refuses_a_credential_no_longer_owned_by_the_bound_user() {
        let (users, ctx, sid) = registration_fixture().await;
        let mut authenticator = soft_authenticator();
        soft_register(&ctx, &sid, &mut authenticator).await;
        let (nonce, assertion) = soft_assert(&ctx, &mut authenticator).await;

        let moved = users.passkeys.lock().unwrap().remove("user_a").unwrap();
        users
            .passkeys
            .lock()
            .unwrap()
            .insert("user_b".to_string(), moved);

        let resp = post_json(
            ctx.clone(),
            AUTH_FINISH,
            None,
            json!({"nonce": nonce, "response": assertion}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(
            !set_cookie_values(&resp)
                .iter()
                .any(|c| c.starts_with(SESSION_COOKIE))
        );
        assert!(
            ctx.sessions
                .list_for_user("user_b")
                .await
                .unwrap()
                .is_empty()
        );
    }
}
