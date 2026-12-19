//! `POST /me/export`: everything kept about the caller's own account as one
//! JSON attachment. Session only, after a fresh sign-in, once an hour. It
//! never carries session ids, token hashes, confirm tokens or key material.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::{Value, json};

use super::super::audit::{Event, record};
use super::super::{Access, Caller, caller, console_store, fail, flatten, internal, now_secs};
use super::account::{attachment, require_step_up};
use crate::console::AuditQuery;
use crate::console::chain::Erasure;
use crate::console::tenancy::Role;
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

const AUDIT_ROWS_PER_TENANT: i64 = 1000;

type Built = Result<Value, Box<Response>>;

pub async fn export(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Account).await?;
            require_step_up(&ctx, &owner).await?;
            let claimed = console_store(&ctx)?
                .claim_export(&owner.user_id, now_secs())
                .await
                .map_err(|e| internal("export slot", e))?;
            if !claimed {
                return Err(fail(StatusCode::TOO_MANY_REQUESTS, "one export an hour"));
            }
            let body = build(&ctx, &owner).await?;
            record(
                &ctx,
                Event::new(&owner.user_id, "account", "account.export", &owner.actor()),
            )
            .await;
            Ok(attachment(&body, &owner.user_id))
        }
        .await,
    )
}

async fn build(ctx: &AuthCtx, owner: &Caller) -> Built {
    let user_id = owner.user_id.as_str();
    let user = ctx
        .users
        .get_user_by_id(user_id)
        .await
        .map_err(|e| internal("user", e))?
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "account not found"))?;
    let store = console_store(ctx)?;
    let memberships = store
        .memberships(user_id)
        .await
        .map_err(|e| internal("memberships", e))?;
    let metas = store
        .session_meta(user_id)
        .await
        .map_err(|e| internal("session meta", e))?;
    let sessions: Vec<Value> = ctx
        .sessions
        .list_for_user(user_id)
        .await
        .map_err(|e| internal("sessions", e))?
        .iter()
        .map(|s| {
            let meta = metas.iter().find(|m| m.session_id == s.id);
            json!({
                "created_at": s.created_at, "expires_at": s.expires_at,
                "method": meta.map(|m| &m.method), "device": meta.and_then(|m| m.device.as_ref()),
                "browser": meta.and_then(|m| m.browser.as_ref()),
            })
        })
        .collect();
    let passkeys: Vec<Value> = ctx
        .users
        .list_passkeys(user_id)
        .await
        .map_err(|e| internal("passkeys", e))?
        .iter()
        .map(|p| json!({ "created_at": p.created_at, "transports": p.transports, "kind": super::super::me::passkey_kind(p) }))
        .collect();
    let tokens = store
        .list_tokens(user_id)
        .await
        .map_err(|e| internal("tokens", e))?;
    let prefs = store
        .notification_prefs(user_id)
        .await
        .map_err(|e| internal("preferences", e))?;
    let member_of: Vec<String> = memberships
        .iter()
        .filter(|m| Role::parse(&m.role).is_some())
        .map(|m| m.tenant_id.clone())
        .chain(std::iter::once(user_id.to_string()))
        .collect();
    Ok(json!({
        "exported_at": now_secs(),
        "profile": {
            "id": user.id, "did": user.did(), "email": user.email,
            "email_verified": user.email_verified, "display_name": user.display_name,
            "created_at": user.created_at,
            "photo": super::super::profile::photo_url(ctx, user_id).await,
        },
        "memberships": memberships.iter().map(|m| json!({
            "tenant_id": m.tenant_id, "role": m.role, "created_at": m.created_at,
        })).collect::<Vec<_>>(),
        "sessions": sessions,
        "passkeys": passkeys,
        "tokens": tokens,
        "notification_preferences": prefs,
        "audit": audit(ctx, &user.did(), user_id, &member_of).await?,
        "agents": agents(ctx, user_id).await?,
    }))
}

/// Rows the user acted in, per tenant. In a tenant they no longer belong
/// to, only when and what.
async fn audit(ctx: &AuthCtx, did: &str, user_id: &str, member_of: &[String]) -> Built {
    let store = console_store(ctx)?;
    let me = Erasure {
        user_id: user_id.to_string(),
        did: did.to_string(),
        pseudonym: String::new(),
    };
    let mut out = serde_json::Map::new();
    for tenant in store
        .tenants_mentioning(user_id)
        .await
        .map_err(|e| internal("audit tenants", e))?
    {
        let query = AuditQuery {
            search: Some(user_id.to_string()),
            viewer: Some(user_id.to_string()),
            limit: AUDIT_ROWS_PER_TENANT,
            ..Default::default()
        };
        let rows = store
            .list_audit(&tenant, &query)
            .await
            .map_err(|e| internal("audit", e))?;
        let full = member_of.contains(&tenant);
        let mine: Vec<Value> = rows
            .iter()
            .filter(|r| me.names_actor(r))
            .map(|r| {
                if full {
                    json!(r)
                } else {
                    json!({ "created_at": r.created_at, "action": r.action })
                }
            })
            .collect();
        if !mine.is_empty() {
            out.insert(tenant, Value::Array(mine));
        }
    }
    Ok(Value::Object(out))
}

/// Agents of the user's own tenant with their public profile; no keys.
async fn agents(ctx: &AuthCtx, user_id: &str) -> Built {
    let identity = crate::agent_identity::identity_store(ctx)?;
    let mut out = Vec::new();
    for i in identity
        .list_instances(user_id, None)
        .await
        .map_err(|e| internal("agents", e))?
    {
        let profile = identity
            .get_profile(&i.id)
            .await
            .map_err(|e| internal("profile", e))?;
        out.push(json!({
            "did": i.did, "slug": i.slug, "display_name": i.display_name, "status": i.status,
            "custody": i.custody, "created_at": i.created_at,
            "profile": profile.map(|p| json!({
                "runtime": p.runtime, "transport": p.transport, "description": p.description,
                "kind": p.kind, "model_backends": p.model_backends, "persona": p.persona_public,
            })),
        }));
    }
    Ok(Value::Array(out))
}
