//! Personal access tokens. The plaintext (`aid_pat_` + 32 random bytes) is
//! returned once at creation; only its SHA-256 is stored. Tokens carry
//! console scopes and an expiry, and are managed only from a session.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use super::audit::{Event, record};
use super::owner::{PAT_PREFIX, account_changed, owner_at_epoch};
use super::{
    Access, Reply, Scope, caller, console_store, fail, flatten, internal, new_id, now_secs,
};
use crate::agent_lifecycle::proof::sha256_hex;
use crate::console::store::PersonalToken;
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

const MAX_LIVE_TOKENS: usize = 50;
const DEFAULT_DAYS: u32 = 30;
const MAX_DAYS: u32 = 365;
const DAY_SECS: f64 = 86_400.0;
const SHOWN_PREFIX_CHARS: usize = 12;

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub name: String,
    pub scopes: Vec<String>,
    pub expires_in_days: Option<u32>,
    /// The tenant the token acts in; the caller's own when absent.
    pub tenant_id: Option<String>,
}

fn mint() -> String {
    let bytes = crate::agent_identity::random_bytes::<32>();
    format!(
        "{PAT_PREFIX}{}",
        data_encoding::BASE64URL_NOPAD.encode(&bytes)
    )
}

pub async fn create(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<CreateBody>,
) -> Response {
    flatten(create_inner(&ctx, &keys, &headers, body).await)
}

fn parse_scopes(raw: &[String]) -> Result<Vec<String>, Box<Response>> {
    let mut scopes: Vec<String> = Vec::new();
    for s in raw {
        let scope = Scope::parse(s.trim()).ok_or_else(|| {
            fail(
                StatusCode::BAD_REQUEST,
                "scopes must be audit:read, grants:read, grants:write, mail:read, storage:read or storage:write",
            )
        })?;
        if !scopes.iter().any(|x| x == scope.as_str()) {
            scopes.push(scope.as_str().to_string());
        }
    }
    if scopes.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "name at least one scope"));
    }
    Ok(scopes)
}

async fn create_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: CreateBody,
) -> Reply {
    let (owner, epoch) = owner_at_epoch(headers, ctx, keys, Access::Account).await?;
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "name must be 1 to 80 printable characters",
        ));
    }
    let scopes = parse_scopes(&body.scopes)?;
    let days = body.expires_in_days.unwrap_or(DEFAULT_DAYS);
    if !(1..=MAX_DAYS).contains(&days) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "expires_in_days must be 1 to 365",
        ));
    }
    let store = console_store(ctx)?;
    let tenant = body
        .tenant_id
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(&owner.user_id)
        .to_string();
    let member = crate::console::tenancy::effective_role(store.as_ref(), &tenant, &owner.user_id)
        .await
        .map_err(|e| internal("role", e))?;
    if member.is_none() {
        return Err(fail(StatusCode::FORBIDDEN, "not a member of that tenant"));
    }
    let now = now_secs();
    let live = store
        .list_tokens(&owner.tenant_id)
        .await
        .map_err(|e| internal("list tokens", e))?
        .iter()
        .filter(|t| t.is_live(now))
        .count();
    if live >= MAX_LIVE_TOKENS {
        return Err(fail(
            StatusCode::CONFLICT,
            "token limit reached; revoke one first",
        ));
    }
    let plaintext = mint();
    let token = PersonalToken {
        id: new_id("pat"),
        user_id: owner.user_id.clone(),
        tenant_id: tenant,
        name: name.to_string(),
        token_hash: sha256_hex(&plaintext),
        prefix: plaintext[..SHOWN_PREFIX_CHARS].to_string(),
        scopes,
        created_at: now,
        expires_at: now + f64::from(days) * DAY_SECS,
        last_used_at: None,
        revoked_at: None,
    };
    if !store
        .create_token_at_epoch(&token, epoch)
        .await
        .map_err(|e| internal("create token", e))?
    {
        return Err(account_changed());
    }
    record(
        ctx,
        Event::new(&owner.tenant_id, "account", "token.create", &owner.actor())
            .subject(&token.id)
            .detail(json!({ "scopes": token.scopes, "expires_at": token.expires_at })),
    )
    .await;
    let mut body = serde_json::to_value(&token).map_err(|e| internal("encode token", e))?;
    body["token"] = json!(plaintext);
    let mut r = (StatusCode::CREATED, Json(body)).into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(r)
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Account).await?;
            let rows = console_store(&ctx)?
                .list_tokens(&owner.tenant_id)
                .await
                .map_err(|e| internal("list tokens", e))?;
            Ok(Json(json!({ "tokens": rows })).into_response())
        }
        .await,
    )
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
            let revoked = console_store(&ctx)?
                .revoke_token(&owner.tenant_id, &id, now_secs())
                .await
                .map_err(|e| internal("revoke token", e))?;
            if !revoked {
                return Err(fail(StatusCode::NOT_FOUND, "token not found"));
            }
            record(
                &ctx,
                Event::new(&owner.tenant_id, "account", "token.revoke", &owner.actor())
                    .subject(&id),
            )
            .await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}
