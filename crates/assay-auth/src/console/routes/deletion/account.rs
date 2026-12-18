//! Delete my account: `POST /me/delete` returns a confirm token,
//! `/me/delete/confirm` (after a fresh sign-in) marks the account pending
//! and revokes every way in, `/me/delete/cancel` restores it within the
//! window, and the purge afterwards removes what the account holds. With
//! `erase`, the purge also redacts the user from tenant audit.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::super::audit::{Event, record};
use super::super::tenant::danger::{CONFIRM_PREFIX, CONFIRM_TTL_SECS, ConfirmBody};
use super::super::{Access, Owner, Reply, console_store, fail, flatten, internal, now_secs, owner};
use crate::agent_lifecycle::proof::sha256_hex;
use crate::console::account::{ACCOUNT_PENDING, AccountState};
use crate::console::chain::{ACCOUNT_ERASED, Erasure};
use crate::console::notify;
use crate::console::tenancy_store::{Confirmation, TENANT_DELETED, TenantState};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

pub const DELETE_ACCOUNT: &str = "delete-account";
pub const RESTORE_WINDOW_SECS: f64 = 7.0 * 86_400.0;
/// How recent a password, passkey or upstream sign-in must be for confirm
/// and export.
pub const STEP_UP_SECS: f64 = 300.0;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteBody {
    #[serde(default)]
    pub erase: bool,
}

fn no_store(mut r: Response) -> Response {
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// The session making the call signed in with a password, a passkey or an
/// upstream provider within [`STEP_UP_SECS`]. An invite sign-up checked no
/// credential, so it never counts.
pub(super) async fn require_step_up(ctx: &AuthCtx, owner: &Owner) -> Result<(), Box<Response>> {
    let refused = || {
        fail(
            StatusCode::FORBIDDEN,
            "sign in again, then retry within 5 minutes",
        )
    };
    let sid = owner.session_id().ok_or_else(refused)?;
    let session = ctx
        .sessions
        .get(sid)
        .await
        .map_err(|e| internal("session", e))?
        .ok_or_else(refused)?;
    let method = console_store(ctx)?
        .session_meta(&owner.user_id)
        .await
        .map_err(|e| internal("session meta", e))?
        .into_iter()
        .find(|m| m.session_id == sid)
        .map(|m| m.method);
    let fresh = now_secs() - session.created_at <= STEP_UP_SECS;
    if fresh && matches!(method.as_deref(), Some("password" | "passkey" | "oidc")) {
        Ok(())
    } else {
        Err(refused())
    }
}

pub async fn request(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    body: Option<Json<DeleteBody>>,
) -> Response {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Account).await?;
            let token = format!(
                "{CONFIRM_PREFIX}{}",
                data_encoding::BASE64URL_NOPAD.encode(&crate::agent_identity::random_bytes::<24>())
            );
            let now = now_secs();
            console_store(&ctx)?
                .create_confirmation(&Confirmation {
                    token_hash: sha256_hex(&token),
                    tenant_id: owner.user_id.clone(),
                    user_id: owner.user_id.clone(),
                    action: DELETE_ACCOUNT.to_string(),
                    params: json!({ "erase": body.erase }),
                    created_at: now,
                    expires_at: now + CONFIRM_TTL_SECS,
                })
                .await
                .map_err(|e| internal("store confirmation", e))?;
            Ok(no_store(
                Json(json!({
                    "action": DELETE_ACCOUNT,
                    "erase": body.erase,
                    "confirm_token": token,
                    "expires_at": now + CONFIRM_TTL_SECS,
                }))
                .into_response(),
            ))
        }
        .await,
    )
}

pub async fn confirm(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<ConfirmBody>,
) -> Response {
    flatten(confirm_inner(&ctx, &keys, &headers, body).await)
}

async fn confirm_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: ConfirmBody,
) -> Reply {
    let owner = owner(headers, ctx, keys, Access::Account).await?;
    require_step_up(ctx, &owner).await?;
    let store = console_store(ctx)?;
    let now = now_secs();
    let spent = store
        .consume_confirmation(
            &sha256_hex(body.confirm_token.trim()),
            &owner.user_id,
            &owner.user_id,
            DELETE_ACCOUNT,
            now,
        )
        .await
        .map_err(|e| internal("consume confirmation", e))?
        .ok_or_else(|| {
            fail(
                StatusCode::FORBIDDEN,
                "confirm token invalid, expired or used",
            )
        })?;
    let erase = spent.params["erase"].as_bool().unwrap_or(false);
    let user = ctx
        .users
        .get_user_by_id(&owner.user_id)
        .await
        .map_err(|e| internal("user", e))?
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "account not found"))?;
    let state = AccountState {
        user_id: owner.user_id.clone(),
        status: ACCOUNT_PENDING.to_string(),
        delete_after: Some(now + RESTORE_WINDOW_SECS),
        erase,
        requested_at: now,
        updated_at: now,
    };
    let blockers = store
        .begin_account_deletion(&state)
        .await
        .map_err(|e| internal("begin account deletion", e))?;
    if !blockers.is_empty() {
        return Err(Box::new(
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "you are the last owner of a tenant that is not empty; transfer ownership or delete it first",
                    "blockers": blockers,
                })),
            )
                .into_response(),
        ));
    }
    if let Some(p) = ctx.oidc_provider.as_ref()
        && let Err(e) = p.refresh.revoke_for_user(&owner.user_id).await
    {
        tracing::error!(error = %e, "account deletion: refresh tokens");
    }
    record(
        ctx,
        Event::new(&owner.user_id, "account", "account.delete", &owner.actor())
            .detail(json!({ "erase": erase, "delete_after": state.delete_after })),
    )
    .await;
    if erase {
        announce_erasure(ctx, &owner.user_id, &user.did()).await;
    }
    notify::account_event(
        ctx,
        &user,
        "Your AgentID account will be deleted",
        "Your account is scheduled for deletion in 7 days. Every session and token was revoked. Sign in and cancel the deletion before then to keep it.",
    )
    .await;
    Ok(
        Json(json!({ "status": state.status, "delete_after": state.delete_after, "erase": erase }))
            .into_response(),
    )
}

/// Tell each other tenant that names the user that its audit rows about
/// them will be redacted at the purge, so its owners can place a hold.
async fn announce_erasure(ctx: &AuthCtx, user_id: &str, did: &str) {
    let Some(store) = ctx.console.clone() else {
        return;
    };
    let tenants = store.tenants_mentioning(user_id).await.unwrap_or_default();
    for tenant in tenants.iter().filter(|t| *t != user_id) {
        record(
            ctx,
            Event::new(tenant, "audit", "account.erasure_pending", "system")
                .subject(&format!("user:{user_id}")),
        )
        .await;
        notify::owners_event(
            ctx,
            tenant,
            "A member's audit records will be erased",
            &format!(
                "A user ({did}) asked for their account to be erased. In 7 days their name is replaced by a pseudonym in your tenant audit. An owner can place a hold from the audit settings to keep it."
            ),
        )
        .await;
    }
}

pub async fn cancel(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Restore).await?;
            let cancelled = console_store(&ctx)?
                .cancel_account_deletion(&owner.user_id)
                .await
                .map_err(|e| internal("cancel account deletion", e))?;
            if !cancelled {
                return Err(fail(
                    StatusCode::CONFLICT,
                    "the deletion can no longer be cancelled",
                ));
            }
            record(
                &ctx,
                Event::new(
                    &owner.user_id,
                    "account",
                    "account.delete_cancel",
                    &owner.actor(),
                ),
            )
            .await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

/// `PUT` places, `DELETE` lifts, an owner's hold on erasing `user_id`'s
/// rows from this tenant's audit.
pub async fn hold(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    method: axum::http::Method,
    Path(user_id): Path<String>,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Owner).await?;
            let place = method == axum::http::Method::PUT;
            let by = owner.actor();
            let changed = console_store(&ctx)?
                .set_erasure_hold(
                    &owner.tenant_id,
                    &user_id,
                    place.then_some(by.as_str()),
                    now_secs(),
                )
                .await
                .map_err(|e| internal("erasure hold", e))?;
            if changed {
                let action = if place {
                    "audit.erasure_hold"
                } else {
                    "audit.erasure_release"
                };
                record(
                    &ctx,
                    Event::new(&owner.tenant_id, "audit", action, &by)
                        .subject(&format!("user:{user_id}")),
                )
                .await;
            }
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

/// `erased:` and 16 hex chars, stable for one user within one tenant.
fn pseudonym(key: &[u8; 32], tenant: &str) -> String {
    let mut h = Sha256::new();
    h.update(key);
    h.update(tenant.as_bytes());
    format!(
        "erased:{}",
        &data_encoding::HEXLOWER.encode(&h.finalize())[..16]
    )
}

async fn erase_everywhere(ctx: &AuthCtx, user_id: &str, did: &str) -> anyhow::Result<()> {
    let Some(store) = ctx.console.clone() else {
        return Ok(());
    };
    let key = crate::agent_identity::random_bytes::<32>();
    for tenant in store.tenants_mentioning(user_id).await? {
        let now = now_secs();
        if store.erasure_held(&tenant, user_id).await? {
            record(
                ctx,
                Event::new(&tenant, "audit", "account.erasure_held", "system")
                    .subject(&format!("user:{user_id}")),
            )
            .await;
            continue;
        }
        let erasure = Erasure {
            user_id: user_id.to_string(),
            did: did.to_string(),
            pseudonym: pseudonym(&key, &tenant),
        };
        let marker = super::super::audit::chained_marker(&tenant, "account", ACCOUNT_ERASED, now);
        store.erase_mentions(&erasure, &marker).await?;
    }
    Ok(())
}

/// Purge accounts whose restore window has passed. Each is claimed after
/// its last-owner check runs again; one that now blocks stays pending, and one that fails is
/// retried later without stopping the rest.
pub async fn purge_due(ctx: &AuthCtx) -> anyhow::Result<usize> {
    let Some(store) = ctx.console.clone() else {
        return Ok(0);
    };
    let mut purged = 0;
    for due in store.due_account_deletions(now_secs()).await? {
        match store.claim_account_purge(&due.user_id, now_secs()).await? {
            Ok(()) => {}
            Err(blockers) => {
                if !blockers.is_empty() {
                    tracing::warn!(user = %due.user_id, "account purge blocked: the user owns a tenant that is not empty");
                }
                continue;
            }
        }
        match purge_account(ctx, &due).await {
            Ok(()) => purged += 1,
            Err(e) => {
                tracing::warn!(user = %due.user_id, ?e, "account purge failed; retried later")
            }
        }
    }
    Ok(purged)
}

async fn purge_account(ctx: &AuthCtx, due: &AccountState) -> anyhow::Result<()> {
    let Some(store) = ctx.console.clone() else {
        return Ok(());
    };
    let user = &due.user_id;
    let did = ctx
        .users
        .get_user_by_id(user)
        .await?
        .map(|u| u.did())
        .unwrap_or_default();
    if due.erase {
        erase_everywhere(ctx, user, &did).await?;
    }
    ctx.data_hooks.account_purged(user, &did).await?;
    let now = now_secs();
    store.finish_account_purge(user, now).await?;
    if crate::console::tenancy::owners(store.as_ref(), user)
        .await?
        .is_empty()
    {
        store
            .put_tenant_state(&TenantState {
                tenant_id: user.clone(),
                status: TENANT_DELETED.to_string(),
                delete_after: None,
                requested_by: user.clone(),
                updated_at: now,
            })
            .await?;
    }
    record(ctx, Event::new(user, "account", "account.purged", "system")).await;
    Ok(())
}

pub(super) fn attachment(body: &Value, user_id: &str) -> Response {
    let mut r = no_store(Json(body).into_response());
    if let Ok(v) = HeaderValue::from_str(&format!(
        "attachment; filename=\"agentid-export-{user_id}.json\""
    )) {
        r.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    r
}
