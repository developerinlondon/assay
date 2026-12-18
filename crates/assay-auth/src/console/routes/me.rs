//! Self-service sessions and passkeys for the signed-in owner. A session is
//! named by a hash of its id, never the id: the id is the cookie secret.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use super::audit::{Event, record};
use super::{Access, Caller, Reply, caller, console_store, fail, flatten, internal, now_secs};
use crate::agent_lifecycle::proof::sha256_hex;
use crate::console::signin::routes::{last_method, recent};
use crate::console::signin::{leaves_a_way_in, method_count};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;
use crate::store::Session;

const MAX_PASSKEY_NAME_CHARS: usize = 64;

fn handle(session_id: &str) -> String {
    sha256_hex(session_id)[..24].to_string()
}

async fn live_sessions(ctx: &AuthCtx, user_id: &str) -> Result<Vec<Session>, Box<Response>> {
    let now = now_secs();
    Ok(ctx
        .sessions
        .list_for_user(user_id)
        .await
        .map_err(|e| internal("list sessions", e))?
        .into_iter()
        .filter(|s| s.expires_at > now)
        .collect())
}

async fn me(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
) -> Result<Caller, Box<Response>> {
    caller(headers, ctx, keys, Access::Account).await
}

pub async fn sessions(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = me(&ctx, &keys, &headers).await?;
            let current = owner.session_id().map(handle);
            let metas = console_store(&ctx)?
                .session_meta(&owner.tenant_id)
                .await
                .map_err(|e| internal("session meta", e))?;
            let rows: Vec<_> = live_sessions(&ctx, &owner.tenant_id)
                .await?
                .iter()
                .map(|s| {
                    let id = handle(&s.id);
                    let meta = metas.iter().find(|m| m.session_id == s.id);
                    json!({
                        "id": id,
                        "created_at": s.created_at,
                        "expires_at": s.expires_at,
                        "current": current.as_deref() == Some(id.as_str()),
                        "method": meta.map(|m| m.method.clone()),
                        "device": meta.and_then(|m| m.device.clone()),
                        "browser": meta.and_then(|m| m.browser.clone()),
                    })
                })
                .collect();
            Ok(Json(json!({ "sessions": rows })).into_response())
        }
        .await,
    )
}

async fn session_event(ctx: &AuthCtx, owner: &Caller, action: &str, count: usize) {
    record(
        ctx,
        Event::new(&owner.tenant_id, "account", action, &owner.actor())
            .detail(json!({ "revoked": count })),
    )
    .await;
}

pub async fn revoke_session(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(
        async {
            let owner = me(&ctx, &keys, &headers).await?;
            let target = live_sessions(&ctx, &owner.tenant_id)
                .await?
                .into_iter()
                .find(|s| handle(&s.id) == id)
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "session not found"))?;
            ctx.sessions
                .delete(&target.id)
                .await
                .map_err(|e| internal("delete session", e))?;
            session_event(&ctx, &owner, "session.revoke", 1).await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

/// Sign out everywhere else: every session but the one making the call.
pub async fn revoke_others(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = me(&ctx, &keys, &headers).await?;
            let mut revoked = 0;
            for s in live_sessions(&ctx, &owner.tenant_id).await? {
                if Some(s.id.as_str()) == owner.session_id() {
                    continue;
                }
                if ctx
                    .sessions
                    .delete(&s.id)
                    .await
                    .map_err(|e| internal("delete session", e))?
                {
                    revoked += 1;
                }
            }
            session_event(&ctx, &owner, "session.revoke_others", revoked).await;
            Ok(Json(json!({ "revoked": revoked })).into_response())
        }
        .await,
    )
}

fn passkey_id(credential_id: &[u8]) -> String {
    data_encoding::BASE64URL_NOPAD.encode(credential_id)
}

fn decode_passkey_id(raw: &str) -> Result<Vec<u8>, Box<Response>> {
    data_encoding::BASE64URL_NOPAD
        .decode(raw.as_bytes())
        .map_err(|_| fail(StatusCode::NOT_FOUND, "passkey not found"))
}

pub async fn passkeys(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = me(&ctx, &keys, &headers).await?;
            let rows = passkey_rows(&ctx, &owner.tenant_id).await?;
            Ok(Json(json!({ "passkeys": rows })).into_response())
        }
        .await,
    )
}

/// One row per passkey of `user_id`, as the sign-in screens list them.
pub(crate) async fn passkey_rows(
    ctx: &AuthCtx,
    user_id: &str,
) -> Result<Vec<serde_json::Value>, Box<Response>> {
    let names = console_store(ctx)?
        .passkey_names(user_id)
        .await
        .map_err(|e| internal("passkey names", e))?;
    let used = console_store(ctx)?
        .passkey_last_used(user_id)
        .await
        .map_err(|e| internal("passkey use", e))?;
    let rows = ctx
        .users
        .list_passkeys(user_id)
        .await
        .map_err(|e| internal("list passkeys", e))?
        .iter()
        .map(|p| {
            let name = names
                .iter()
                .find(|(id, _)| id == &p.credential_id)
                .map(|(_, n)| n.clone());
            json!({
                "id": passkey_id(&p.credential_id),
                "name": name,
                "created_at": p.created_at,
                "transports": p.transports,
                "kind": passkey_kind(p),
                "last_used_at": used
                    .iter()
                    .find(|(id, _)| id == &p.credential_id)
                    .map(|(_, at)| *at),
            })
        })
        .collect();
    Ok(rows)
}

/// `synced` when the authenticator marked the credential backup-eligible
/// (a cloud passkey), `device_bound` otherwise, `unknown` for legacy rows.
pub(crate) fn passkey_kind(p: &crate::store::PasskeyCred) -> &'static str {
    let blob: Option<serde_json::Value> = p
        .passkey_json
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok());
    match blob
        .as_ref()
        .and_then(|b| b["cred"]["backup_eligible"].as_bool())
    {
        Some(true) => "synced",
        Some(false) => "device_bound",
        None => "unknown",
    }
}

#[derive(Debug, Deserialize)]
pub struct RenameBody {
    pub name: String,
}

pub async fn rename_passkey(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<RenameBody>,
) -> Response {
    flatten(
        async {
            let owner = me(&ctx, &keys, &headers).await?;
            recent(&ctx, &owner).await?;
            let name = body.name.trim();
            if name.is_empty()
                || name.chars().count() > MAX_PASSKEY_NAME_CHARS
                || name.chars().any(char::is_control)
            {
                return Err(fail(
                    StatusCode::BAD_REQUEST,
                    "name must be 1 to 64 printable characters",
                ));
            }
            let credential = decode_passkey_id(&id)?;
            let renamed = console_store(&ctx)?
                .rename_passkey(&owner.tenant_id, &credential, name)
                .await
                .map_err(|e| internal("rename passkey", e))?;
            if !renamed {
                return Err(fail(StatusCode::NOT_FOUND, "passkey not found"));
            }
            passkey_event(&ctx, &owner, "passkey.rename", &id).await;
            Ok(Json(json!({ "id": id, "name": name })).into_response())
        }
        .await,
    )
}

async fn passkey_event(ctx: &AuthCtx, owner: &Caller, action: &str, id: &str) {
    record(
        ctx,
        Event::new(&owner.tenant_id, "account", action, &owner.actor()).subject(id),
    )
    .await;
}

/// Removing the account's last way to sign in, counted across passkeys, a
/// password and linked identities, would lock the owner out, so it is refused.
pub async fn remove_passkey(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    flatten(remove_passkey_inner(&ctx, &keys, &headers, &id).await)
}

async fn remove_passkey_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    id: &str,
) -> Reply {
    let owner = me(ctx, keys, headers).await?;
    recent(ctx, &owner).await?;
    let credential = decode_passkey_id(id)?;
    let all = ctx
        .users
        .list_passkeys(&owner.tenant_id)
        .await
        .map_err(|e| internal("list passkeys", e))?;
    if !all.iter().any(|p| p.credential_id == credential) {
        return Err(fail(StatusCode::NOT_FOUND, "passkey not found"));
    }
    let store = console_store(ctx)?;
    let total = method_count(ctx, store.as_ref(), &owner.tenant_id)
        .await
        .map_err(|e| internal("count sign-in methods", e))?;
    if !leaves_a_way_in(total, 1) {
        return Err(last_method());
    }
    let removed = store
        .delete_passkey(&owner.tenant_id, &credential)
        .await
        .map_err(|e| internal("delete passkey", e))?;
    if !removed {
        return Err(fail(StatusCode::NOT_FOUND, "passkey not found"));
    }
    passkey_event(ctx, &owner, "passkey.remove", id).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod passkey_kind_tests {
    use super::passkey_kind;
    use crate::store::PasskeyCred;

    fn cred(json: Option<&str>) -> PasskeyCred {
        PasskeyCred {
            credential_id: vec![1],
            public_key: vec![],
            sign_count: 0,
            transports: vec![],
            created_at: 0.0,
            passkey_json: json.map(str::to_string),
        }
    }

    #[test]
    fn backup_eligibility_decides_synced_or_device_bound() {
        let synced = cred(Some(r#"{"cred":{"backup_eligible":true}}"#));
        let bound = cred(Some(r#"{"cred":{"backup_eligible":false}}"#));
        assert_eq!(passkey_kind(&synced), "synced");
        assert_eq!(passkey_kind(&bound), "device_bound");
        assert_eq!(passkey_kind(&cred(None)), "unknown");
    }
}
