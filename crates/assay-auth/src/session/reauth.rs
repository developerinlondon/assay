//! Signing in again inside a live session, to make it recent. A proof that
//! passes replaces the session with a fresh one for the same user.

use std::net::IpAddr;

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

use super::login_guard::LoginKeys;
use super::{
    admit, bad_request, mint_session_response, server_error, unauthorized, verify_assertion,
};
use crate::console::devices::{METHOD_PASSKEY, METHOD_PASSWORD};
use crate::ctx::AuthCtx;

pub(crate) async fn with_password(
    ctx: &AuthCtx,
    (user_id, old_session): (&str, &str),
    password: &str,
    (address, headers): (Option<IpAddr>, &HeaderMap),
) -> Response {
    let user = match ctx.users.get_user_by_id(user_id).await {
        Ok(Some(u)) => u,
        Ok(None) => return unauthorized("user unknown"),
        Err(e) => return server_error(&format!("load user: {e}")),
    };
    let keys = LoginKeys::new(user.email.as_deref().unwrap_or(user_id), address);
    if let Some(refused) = admit(ctx, &keys).await {
        return refused;
    }
    let epoch = match ctx.users.auth_epoch(user_id).await {
        Ok(Some(epoch)) => epoch,
        Ok(None) => return unauthorized("user unknown"),
        Err(e) => return server_error(&format!("read auth epoch: {e}")),
    };
    let stored = match ctx.users.get_password_hash(user_id).await {
        Ok(Some(hash)) => hash,
        Ok(None) => return bad_request("this account has no password"),
        Err(e) => return server_error(&format!("load password hash: {e}")),
    };
    match crate::password::PasswordHasher::default().verify(password, &stored) {
        Ok(true) => ctx.login_guard.record_success(&keys),
        Ok(false) => {
            ctx.login_guard.record_failure(&keys);
            return unauthorized("invalid credentials");
        }
        Err(e) => return server_error(&format!("verify password: {e}")),
    }
    replace(ctx, old_session, user, epoch, (METHOD_PASSWORD, headers)).await
}

pub(crate) async fn with_passkey(
    ctx: &AuthCtx,
    (user_id, old_session): (&str, &str),
    (nonce, response): (&str, serde_json::Value),
    headers: &HeaderMap,
) -> Response {
    let (proven, epoch) = match verify_assertion(ctx, nonce, response).await {
        Ok(verified) => verified,
        Err(resp) => return resp,
    };
    if proven != user_id {
        return unauthorized("that passkey belongs to another account");
    }
    let user = match ctx.users.get_user_by_id(user_id).await {
        Ok(Some(u)) => u,
        Ok(None) => return unauthorized("user unknown"),
        Err(e) => return server_error(&format!("load user: {e}")),
    };
    replace(ctx, old_session, user, epoch, (METHOD_PASSKEY, headers)).await
}

async fn replace(
    ctx: &AuthCtx,
    old_session: &str,
    user: crate::store::User,
    epoch: i64,
    method: (&str, &HeaderMap),
) -> Response {
    let response = mint_session_response(ctx, &user.id, user.email, Some(epoch), method).await;
    if response.status() == StatusCode::OK
        && let Err(e) = ctx.sessions.delete(old_session).await
    {
        tracing::warn!(error = %e, "replaced session not removed");
    }
    response
}
