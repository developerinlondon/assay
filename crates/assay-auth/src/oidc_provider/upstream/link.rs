//! Linking an upstream identity to the signed-in account. It is the sign-in
//! flow plus one cookie naming the flow's state and the session that began
//! it; the callback then binds the identity to that session's user and signs
//! nobody in.

use crate::console::signin::SignInStore;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use subtle::ConstantTimeEq;

use super::super::federation::{CompletedUpstreamLogin, start_upstream_login};
use super::super::handlers::{
    append_clear_binding_cookie, build_binding_cookie, error_html, now_secs, parse_cookie,
    server_error_html, validate_return_to,
};
use crate::agent_lifecycle::proof::sha256_hex;
use crate::console::signin::UpstreamLink;
use crate::ctx::AuthCtx;
use crate::session::SESSION_COOKIE;

const LINK_COOKIE: &str = "assay_upstream_link";
const TAKEN: &str =
    "That account already signs in to a different account here. Nothing was linked.";

pub(crate) struct Started {
    pub redirect_url: String,
    pub cookies: Vec<String>,
}

/// Begin linking `slug` to the user of `session_id`. `Err` is a message for
/// the caller: the provider is unknown or the flow could not start.
pub(crate) async fn start(
    ctx: &AuthCtx,
    session_id: &str,
    slug: &str,
    return_to: Option<String>,
) -> Result<Started, String> {
    let (Some(provider), Some(registry)) = (ctx.oidc_provider.as_ref(), ctx.oidc.as_ref()) else {
        return Err("upstream sign-in is not enabled".into());
    };
    let return_to = validate_return_to(
        return_to,
        &provider.public_url,
        &provider.allowed_return_origins,
    );
    let started = start_upstream_login(registry, &provider.upstream_states, slug, return_to)
        .await
        .map_err(|e| format!("{e}"))?;
    let secure = if provider.public_url.scheme() == "https" {
        "; Secure"
    } else {
        ""
    };
    let link = format!(
        "{LINK_COOKIE}={}~{}; Path=/; Max-Age=300; HttpOnly; SameSite=Lax{secure}",
        started.state,
        sha256_hex(session_id)
    );
    Ok(Started {
        redirect_url: started.redirect_url,
        cookies: vec![
            build_binding_cookie(&started.binding_token, &provider.public_url),
            link,
        ],
    })
}

/// The callback's answer when this flow is a link, else `None` and the
/// sign-in carries on. A sign-in through an identity that is already linked
/// refreshes the email shown for it.
pub(crate) async fn intercept(
    ctx: &AuthCtx,
    headers: &HeaderMap,
    state: &str,
    info: &CompletedUpstreamLogin,
) -> Option<Response> {
    let now = now_secs();
    let link = UpstreamLink {
        provider: info.provider_slug.clone(),
        subject: info.subject.clone(),
        email: info.email.clone(),
        linked_at: Some(now),
    };
    let cookie = parse_cookie(headers, LINK_COOKIE);
    let handle = cookie
        .as_deref()
        .and_then(|v| v.split_once('~'))
        .filter(|(s, _)| bool::from(s.as_bytes().ct_eq(state.as_bytes())))
        .map(|(_, h)| h.to_string());
    let Some(handle) = handle else {
        if let Some(store) = ctx.console.as_ref()
            && let Err(e) = store.note_upstream(&link).await
        {
            tracing::warn!(error = %format!("{e:#}"), "upstream email not recorded");
        }
        return None;
    };
    let mut response = finish(ctx, headers, &handle, &link, info.return_to.as_deref()).await;
    if let Some(provider) = ctx.oidc_provider.as_ref() {
        append_clear_binding_cookie(&mut response, &provider.public_url);
    }
    if let Ok(v) = format!("{LINK_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax").parse() {
        response.headers_mut().append(header::SET_COOKIE, v);
    }
    Some(response)
}

async fn finish(
    ctx: &AuthCtx,
    headers: &HeaderMap,
    handle: &str,
    link: &UpstreamLink,
    return_to: Option<&str>,
) -> Response {
    let Some(store) = ctx.console.as_ref() else {
        return error_html(StatusCode::SERVICE_UNAVAILABLE, "Linking is not enabled.");
    };
    let session = match parse_cookie(headers, SESSION_COOKIE) {
        Some(id) => ctx.sessions.get(&id).await.ok().flatten(),
        None => None,
    };
    let Some(session) = session.filter(|s| {
        s.expires_at > link.linked_at.unwrap_or_default()
            && bool::from(sha256_hex(&s.id).as_bytes().ct_eq(handle.as_bytes()))
    }) else {
        return error_html(
            StatusCode::FORBIDDEN,
            "Sign in again, then link the account from your sign-in methods.",
        );
    };
    let user = session.user_id;
    match store.link_upstream_once(&user, link).await {
        Ok(true) => {}
        Ok(false) => match ctx
            .users
            .get_user_by_upstream(&link.provider, &link.subject)
            .await
        {
            Ok(Some(owner)) if owner.id == user => {
                if let Err(e) = store.note_upstream(link).await {
                    return server_error_html(&format!("{e:#}"));
                }
            }
            Ok(_) => return error_html(StatusCode::CONFLICT, TAKEN),
            Err(e) => return server_error_html(&format!("{e:#}")),
        },
        Err(e) => return server_error_html(&format!("{e:#}")),
    }
    #[cfg(feature = "auth-zanzibar")]
    crate::console::routes::audit::record(
        ctx,
        crate::console::routes::audit::Event::new(
            &user,
            "account",
            "sign_in_method.link",
            &format!("user:{user}"),
        )
        .subject(&link.provider),
    )
    .await;
    Redirect::to(return_to.unwrap_or("/")).into_response()
}
