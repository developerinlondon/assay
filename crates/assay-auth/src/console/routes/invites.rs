//! Sign-up invite codes an account mints so someone can create a new account and Org.
//! The code is shown once, when minted; the store keeps only its hash.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::audit::{Event, record};
use super::{Access, Caller, Reply, caller, fail, flatten, internal, now_secs};
use crate::ctx::AuthCtx;
use crate::session::invite_code_hash;
use crate::signup::{InviteMail, InviteStatus, ORG_INVITE_QUOTA, new_invite_code};
use crate::state::AdminApiKeys;
use crate::store::SignupInvite;

const DEFAULT_EXPIRY_HOURS: u32 = 336;
const MAX_NOTE_CHARS: usize = 500;
/// Codes one Org may create in a day, revoked ones included, so mint, mail,
/// revoke cannot be looped into a mail cannon.
const DAILY_MINT_CAP: usize = 10;
const MAX_EXPIRY_HOURS: u32 = 720;

/// Display name of a person, falling back to their email, then their id.
async fn person_name(ctx: &AuthCtx, user: &str) -> String {
    match ctx.users.get_user_by_id(user).await {
        Ok(Some(u)) => u
            .display_name
            .or(u.email)
            .unwrap_or_else(|| user.to_string()),
        _ => user.to_string(),
    }
}

/// Name of the Org a user founded, if they have named it.
async fn org_name(ctx: &AuthCtx, user: &str) -> Option<String> {
    ctx.users.get_tenant_name(user).await.ok().flatten()
}

async fn event(ctx: &AuthCtx, owner: &Caller, action: &str, id: &str, detail: Value) {
    record(
        ctx,
        Event::new(&owner.user_id, "signup_invite", action, &owner.actor())
            .subject(id)
            .detail(detail),
    )
    .await;
}

fn valid_email(email: &str) -> bool {
    let mut parts = email.splitn(2, '@');
    let (local, domain) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    !local.is_empty()
        && domain.contains('.')
        && !email.contains(char::is_whitespace)
        && email.len() <= 254
}

async fn invite_json(ctx: &AuthCtx, i: &SignupInvite, now: f64) -> Value {
    let used_by_org = match &i.used_by_user_id {
        Some(user) => org_name(ctx, user).await,
        None => None,
    };
    json!({
        "id": i.code_hash,
        "reference": format!("inv_{}", &i.code_hash[..4]),
        "status": InviteStatus::of(i, now),
        "created_at": i.created_at,
        "expires_at": i.expires_at,
        "sent_to_email": i.sent_to_email,
        "used_at": i.used_at,
        "used_by_org": used_by_org,
        "revoked_at": i.revoked_at,
    })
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
    let rows = ctx
        .users
        .list_signup_invites_for_tenant(&owner.user_id)
        .await
        .map_err(|e| internal("list signup invites", e))?;
    let now = now_secs();
    let live = rows
        .iter()
        .filter(|i| {
            !matches!(
                InviteStatus::of(i, now),
                InviteStatus::Revoked | InviteStatus::Expired
            )
        })
        .count();
    let mut invites = Vec::with_capacity(rows.len());
    for i in &rows {
        invites.push(invite_json(ctx, i, now).await);
    }
    Ok(Json(json!({
        "quota": { "limit": ORG_INVITE_QUOTA, "used": live },
        "can_send": ctx.invite_mailer.is_some(),
        "invites": invites,
    }))
    .into_response())
}

#[derive(Debug, Default, Deserialize)]
pub struct MintBody {
    pub expires_in_hours: Option<u32>,
    pub email: Option<String>,
    /// Shown in the email, above the code.
    pub note: Option<String>,
}

pub async fn mint(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    body: Option<Json<MintBody>>,
) -> Response {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    flatten(mint_inner(&ctx, &keys, &headers, body).await)
}

async fn mint_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: MintBody,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Account).await?;
    let hours = body.expires_in_hours.unwrap_or(DEFAULT_EXPIRY_HOURS);
    if !(1..=MAX_EXPIRY_HOURS).contains(&hours) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "expires_in_hours must be 1 to 720",
        ));
    }
    let email = body
        .email
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty());
    if email.is_some_and(|e| !valid_email(e)) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "that email address is not valid",
        ));
    }
    let note = body
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    if note.is_some_and(|n| n.chars().count() > MAX_NOTE_CHARS) {
        return Err(fail(StatusCode::BAD_REQUEST, "the note is too long"));
    }
    let now = now_secs();
    let recent = ctx
        .users
        .list_signup_invites_for_tenant(&owner.user_id)
        .await
        .map_err(|e| internal("list signup invites", e))?
        .iter()
        .filter(|i| i.created_at > now - 86_400.0)
        .count();
    if recent >= DAILY_MINT_CAP {
        return Err(fail(
            StatusCode::TOO_MANY_REQUESTS,
            "too many codes created today; try again tomorrow",
        ));
    }
    let code = new_invite_code();
    let invite = SignupInvite {
        code_hash: invite_code_hash(&code),
        created_at: now,
        expires_at: Some(now + f64::from(hours) * 3600.0),
        used_by_user_id: None,
        used_at: None,
        created_by_tenant: Some(owner.user_id.clone()),
        sent_to_email: None,
        revoked_at: None,
    };
    let stored = ctx
        .users
        .create_signup_invite_within_quota(&invite, ORG_INVITE_QUOTA)
        .await
        .map_err(|e| internal("create signup invite", e))?;
    if !stored {
        return Err(fail(
            StatusCode::CONFLICT,
            "this Org already holds 3 invite codes; revoke an unused one first",
        ));
    }
    event(ctx, &owner, "mint", &invite.code_hash, json!({})).await;
    let mut email_error = None;
    let mut invite = invite;
    if let Some(email) = email {
        match deliver(ctx, &owner, &invite, &code, email, note).await {
            Ok(()) => invite.sent_to_email = Some(email.to_string()),
            Err(r) => email_error = Some(error_text(&r)),
        }
    }
    let mut out = invite_json(ctx, &invite, now).await;
    out["code"] = json!(code);
    out["signup_url"] = json!(signup_link(ctx, &code));
    if let Some(e) = email_error {
        out["email_error"] = json!(e);
    }
    let mut r = (StatusCode::CREATED, Json(out)).into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(r)
}

fn error_text(r: &Response) -> &'static str {
    match r.status() {
        StatusCode::SERVICE_UNAVAILABLE => "email sending is not configured",
        _ => "the email could not be sent",
    }
}

fn signup_link(ctx: &AuthCtx, code: &str) -> String {
    let base = ctx
        .signup_url
        .clone()
        .unwrap_or_else(|| format!("https://{}/signup", crate::store::did_host()));
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{base}{sep}code={code}")
}

async fn deliver(
    ctx: &AuthCtx,
    owner: &Caller,
    invite: &SignupInvite,
    code: &str,
    email: &str,
    note: Option<&str>,
) -> Result<(), Response> {
    let mailer = ctx.invite_mailer.as_ref().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "email sending is not configured",
        )
            .into_response()
    })?;
    let inviter = person_name(ctx, &owner.user_id).await;
    let org = org_name(ctx, &owner.user_id).await.unwrap_or_default();
    let link = signup_link(ctx, code);
    mailer
        .send(&InviteMail {
            recipient: email,
            inviter: &inviter,
            org: &org,
            code,
            signup_url: &link,
            note,
            expires_at: invite.expires_at,
        })
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "console: send signup invite");
            StatusCode::BAD_GATEWAY.into_response()
        })?;
    ctx.users
        .mark_signup_invite_sent(&owner.user_id, &invite.code_hash, email)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "console: record signup invite send");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })?;
    event(
        ctx,
        owner,
        "send",
        &invite.code_hash,
        json!({ "to": email }),
    )
    .await;
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct SendBody {
    pub code: String,
    pub email: String,
    pub note: Option<String>,
}

pub async fn send(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<SendBody>,
) -> Response {
    flatten(send_inner(&ctx, &keys, &headers, body).await)
}

async fn send_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: SendBody,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Account).await?;
    let email = body.email.trim();
    if !valid_email(email) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "that email address is not valid",
        ));
    }
    let code = body.code.trim();
    let hash = invite_code_hash(code);
    let invite = ctx
        .users
        .get_signup_invite(&hash)
        .await
        .map_err(|e| internal("get signup invite", e))?
        .filter(|i| i.created_by_tenant.as_deref() == Some(owner.user_id.as_str()))
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "invite code not found"))?;
    if InviteStatus::of(&invite, now_secs()) != InviteStatus::Unused {
        return Err(fail(
            StatusCode::CONFLICT,
            "that code is already mailed, used, expired or revoked",
        ));
    }
    let note = body
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    deliver(ctx, &owner, &invite, code, email, note)
        .await
        .map_err(|r| fail(r.status(), error_text(&r)))?;
    Ok(Json(json!({ "sent_to_email": email })).into_response())
}

pub async fn revoke(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Account).await?;
            let revoked = ctx
                .users
                .revoke_signup_invite(&owner.user_id, &id, now_secs())
                .await
                .map_err(|e| internal("revoke signup invite", e))?;
            if !revoked {
                return Err(fail(StatusCode::NOT_FOUND, "open invite code not found"));
            }
            event(&ctx, &owner, "revoke", &id, json!({})).await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}
