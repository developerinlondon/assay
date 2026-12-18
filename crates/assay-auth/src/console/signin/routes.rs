//! `/me/sign-in-methods` and `/me/reauth`: list the account's ways in, link
//! and unlink an upstream identity, and sign in again to make the session
//! recent enough to change them.

use crate::console::signin::SignInStore;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use super::{leaves_a_way_in, method_count};
use crate::console::routes::audit::{Event, record};
use crate::console::routes::me::passkey_rows;
use crate::console::routes::{
    Access, Caller, Reply, caller, console_store, fail, flatten, internal,
};
use crate::ctx::AuthCtx;
use crate::session::client_ip::PeerIp;
use crate::session::recent::RECENT_SIGN_IN_SECS;
use crate::state::AdminApiKeys;

/// `Err` 403 `recent_login_required` unless the owner's session is recent.
pub(crate) async fn recent(ctx: &AuthCtx, owner: &Caller) -> Result<(), Box<Response>> {
    crate::session::recent::require(ctx, owner.session_id())
        .await
        .map_err(Box::new)
}

/// The 409 for a change that would leave the account no way to sign in.
pub(crate) fn last_method() -> Box<Response> {
    Box::new(
        (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "this is your only way to sign in; add another before removing it",
                "code": "last_sign_in_method",
            })),
        )
            .into_response(),
    )
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(list_inner(&ctx, &keys, &headers).await)
}

async fn list_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Account).await?;
    let user = &owner.user_id;
    let password = ctx
        .users
        .get_password_hash(user)
        .await
        .map_err(|e| internal("load password", e))?
        .is_some();
    let linked: Vec<_> = console_store(ctx)?
        .upstream_links(user)
        .await
        .map_err(|e| internal("upstream links", e))?
        .into_iter()
        .map(|l| json!({ "provider": l.provider, "email": l.email, "linked_at": l.linked_at }))
        .collect();
    let session = match owner.session_id() {
        Some(id) => ctx
            .sessions
            .get(id)
            .await
            .map_err(|e| internal("load session", e))?,
        None => None,
    };
    let providers = ctx.oidc.as_ref().map(|r| r.slugs()).unwrap_or_default();
    Ok(Json(json!({
        "password": { "set": password },
        "passkeys": passkey_rows(ctx, user).await?,
        "linked": linked,
        "providers": providers,
        "recent_until": session.map(|s| s.created_at + RECENT_SIGN_IN_SECS),
    }))
    .into_response())
}

#[derive(Debug, Default, Deserialize)]
struct LinkBody {
    return_to: Option<String>,
}

/// Start linking the upstream `provider`; answers the URL to send the
/// browser to and sets the cookies the callback checks.
pub async fn link(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(provider): Path<String>,
    body: Bytes,
) -> Response {
    flatten(link_inner(&ctx, &keys, &headers, &provider, &body).await)
}

async fn link_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    provider: &str,
    body: &[u8],
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Account).await?;
    recent(ctx, &owner).await?;
    let body: LinkBody = if body.is_empty() {
        LinkBody::default()
    } else {
        serde_json::from_slice(body).map_err(|e| fail(StatusCode::BAD_REQUEST, &e.to_string()))?
    };
    if ctx.oidc.as_ref().and_then(|r| r.client(provider)).is_none() {
        return Err(fail(StatusCode::NOT_FOUND, "no such sign-in provider"));
    }
    let linked = console_store(ctx)?
        .upstream_links(&owner.user_id)
        .await
        .map_err(|e| internal("upstream links", e))?;
    if linked.iter().any(|l| l.provider == provider) {
        return Err(fail(StatusCode::CONFLICT, "already linked"));
    }
    let session = owner.session_id().unwrap_or_default();
    let started =
        crate::oidc_provider::upstream::link::start(ctx, session, provider, body.return_to)
            .await
            .map_err(|e| fail(StatusCode::BAD_REQUEST, &e))?;
    let mut response = Json(json!({ "redirect_url": started.redirect_url })).into_response();
    for cookie in started.cookies {
        if let Ok(v) = cookie.parse() {
            response.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    Ok(response)
}

pub async fn unlink(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(provider): Path<String>,
) -> Response {
    flatten(unlink_inner(&ctx, &keys, &headers, &provider).await)
}

async fn unlink_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    provider: &str,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Account).await?;
    recent(ctx, &owner).await?;
    let store = console_store(ctx)?;
    let user = &owner.user_id;
    let links = store
        .upstream_links(user)
        .await
        .map_err(|e| internal("upstream links", e))?;
    let removing = links.iter().filter(|l| l.provider == provider).count();
    if removing == 0 {
        return Err(fail(StatusCode::NOT_FOUND, "not linked"));
    }
    let total = method_count(ctx, store.as_ref(), user)
        .await
        .map_err(|e| internal("count sign-in methods", e))?;
    if !leaves_a_way_in(total, removing) {
        return Err(last_method());
    }
    store
        .unlink_upstream(user, provider)
        .await
        .map_err(|e| internal("unlink", e))?;
    record(
        ctx,
        Event::new(user, "account", "sign_in_method.unlink", &owner.actor()).subject(provider),
    )
    .await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Debug, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum ReauthBody {
    Password {
        password: String,
    },
    Passkey {
        nonce: String,
        response: serde_json::Value,
    },
    /// Answers where to send the browser: that sign-in mints a fresh session.
    Upstream {
        provider: String,
        return_to: Option<String>,
    },
}

pub async fn reauth(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    peer: PeerIp,
    headers: HeaderMap,
    Json(body): Json<ReauthBody>,
) -> Response {
    let owner = match caller(&headers, &ctx, &keys, Access::Account).await {
        Ok(o) => o,
        Err(resp) => return *resp,
    };
    let Some(session) = owner.session_id() else {
        return *fail(
            StatusCode::FORBIDDEN,
            "sign in again from a browser session",
        );
    };
    let who = (owner.user_id.as_str(), session);
    use crate::session::reauth::{with_passkey, with_password};
    match body {
        ReauthBody::Password { password } => {
            let address = ctx.login_guard.client_ip().resolve(&headers, &peer);
            with_password(&ctx, who, &password, (address, &headers)).await
        }
        ReauthBody::Passkey { nonce, response } => {
            with_passkey(&ctx, who, (&nonce, response), &headers).await
        }
        ReauthBody::Upstream {
            provider,
            return_to,
        } => flatten(upstream(&ctx, &owner, &provider, return_to).await),
    }
}

async fn upstream(
    ctx: &AuthCtx,
    owner: &Caller,
    provider: &str,
    return_to: Option<String>,
) -> Reply {
    let linked = console_store(ctx)?
        .upstream_links(&owner.user_id)
        .await
        .map_err(|e| internal("upstream links", e))?;
    if !linked.iter().any(|l| l.provider == provider) {
        return Err(fail(StatusCode::BAD_REQUEST, "that provider is not linked"));
    }
    let Some(issuer) = ctx.oidc_provider.as_ref().map(|p| p.public_url.clone()) else {
        return Err(fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "upstream sign-in is not enabled",
        ));
    };
    let mut url = issuer
        .join(&format!(
            "{}/oidc/upstream/{provider}/start",
            issuer.path().trim_end_matches('/')
        ))
        .map_err(|e| internal("upstream url", e))?;
    if let Some(r) = return_to {
        url.query_pairs_mut().append_pair("return_to", &r);
    }
    Ok(Json(json!({ "redirect_url": url.as_str() })).into_response())
}
