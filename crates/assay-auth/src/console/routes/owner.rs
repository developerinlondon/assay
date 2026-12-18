//! Who may call a console route: a signed-in user with the route's role in
//! the selected tenant, that user's personal access token carrying the
//! route's scope, or an agent's own engine token when the agent holds the
//! role in its own tenant. An agent never passes the owner-only, account or
//! member-session routes. User JWTs and the admin api-key are refused.

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

use super::{console_store, fail, internal, now_secs};
use crate::agent_lifecycle::proof::{AgentTokenClaims, agent_caller, is_agent_did, sha256_hex};
use crate::console::tenancy::{Role, effective_role, lifecycle_block, selected_tenant};
use crate::console::tenancy_store::TENANT_DELETED;
use crate::ctx::AuthCtx;
use crate::gate::bearer_token;
use crate::session::{SESSION_COOKIE, SessionManager};
use crate::state::AdminApiKeys;
use crate::store::AgentInstance;

pub const PAT_PREFIX: &str = "aid_pat_";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    AuditRead,
    GrantsRead,
    GrantsWrite,
    MailRead,
    StorageRead,
    StorageWrite,
}

impl Scope {
    pub const ALL: [Scope; 6] = [
        Scope::AuditRead,
        Scope::GrantsRead,
        Scope::GrantsWrite,
        Scope::MailRead,
        Scope::StorageRead,
        Scope::StorageWrite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Scope::AuditRead => "audit:read",
            Scope::GrantsRead => "grants:read",
            Scope::GrantsWrite => "grants:write",
            Scope::MailRead => "mail:read",
            Scope::StorageRead => "storage:read",
            Scope::StorageWrite => "storage:write",
        }
    }

    pub fn parse(raw: &str) -> Option<Scope> {
        Scope::ALL.into_iter().find(|s| s.as_str() == raw)
    }
}

/// What a route needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Any member; a token with the scope may call it.
    Read(Scope),
    /// Admin or owner; a token with the scope may call it.
    Manage(Scope),
    /// Any member, session only.
    Member,
    /// Admin or owner, session only.
    Admin,
    /// Owner, session only. Still allowed while the tenant is scheduled for
    /// deletion, so the owner can cancel.
    Owner,
    /// The caller's own account (sessions, passkeys, tokens, preferences),
    /// session only. The selected tenant is ignored.
    Account,
    /// Cancelling the caller's own pending account deletion, session only:
    /// the one route a pending account may still call.
    Restore,
}

impl Access {
    fn scope(self) -> Option<Scope> {
        match self {
            Access::Read(s) | Access::Manage(s) => Some(s),
            _ => None,
        }
    }

    fn role(self) -> Option<Role> {
        match self {
            Access::Read(_) => Some(Role::Viewer),
            Access::Member => Some(Role::Member),
            Access::Manage(_) | Access::Admin => Some(Role::Admin),
            Access::Owner => Some(Role::Owner),
            Access::Account | Access::Restore => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerVia {
    Session {
        session_id: String,
    },
    Token {
        token_id: String,
        tenant_id: String,
    },
    /// An agent acting in its own tenant; `user_id` is its DID.
    Agent {
        did: String,
    },
}

#[derive(Clone, Debug)]
pub struct Owner {
    /// The tenant the call acts in.
    pub tenant_id: String,
    /// The signed-in user.
    pub user_id: String,
    /// `None` for [`Access::Account`] routes.
    pub role: Option<Role>,
    pub via: OwnerVia,
}

impl Owner {
    /// The actor recorded in the tenant audit feed.
    pub fn actor(&self) -> String {
        match &self.via {
            OwnerVia::Session { .. } => format!("user:{}", self.user_id),
            OwnerVia::Token { token_id, .. } => format!("user:{}/token:{token_id}", self.user_id),
            OwnerVia::Agent { did } => did.clone(),
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        match &self.via {
            OwnerVia::Session { session_id } => Some(session_id),
            OwnerVia::Token { .. } | OwnerVia::Agent { .. } => None,
        }
    }
}

fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(axum::http::header::COOKIE)?.to_str().ok()?;
    raw.split(';').find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == SESSION_COOKIE).then(|| v.to_string())
    })
}

/// Resolve the caller for a console route needing `access`.
pub async fn owner(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    access: Access,
) -> Result<Owner, Box<Response>> {
    if agent_bearer(headers, ctx) {
        let agent = agent_caller(ctx, headers).await?;
        return agent_owner(ctx, &agent.instance, access).await;
    }
    let (user_id, via) = authenticate(headers, ctx, keys, access).await?;
    let pending = console_store(ctx)?
        .account_state(&user_id)
        .await
        .map_err(|e| internal("account state", e))?
        .is_some();
    if pending != (access == Access::Restore) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            if pending {
                "this account is scheduled for deletion; cancel that to use it again"
            } else {
                "no account deletion is pending"
            },
        ));
    }
    let Some(needed) = access.role() else {
        return Ok(Owner {
            tenant_id: user_id.clone(),
            user_id,
            role: None,
            via,
        });
    };
    let selected = selected_tenant(headers, &user_id);
    let tenant = match &via {
        OwnerVia::Token { tenant_id, .. } => {
            if headers.contains_key(crate::console::tenancy::TENANT_HEADER)
                && selected != *tenant_id
            {
                return Err(fail(
                    StatusCode::FORBIDDEN,
                    "this token is bound to another tenant",
                ));
            }
            tenant_id.clone()
        }
        OwnerVia::Session { .. } | OwnerVia::Agent { .. } => selected,
    };
    let role = role_in(ctx, &tenant, &user_id, needed, access).await?;
    Ok(Owner {
        tenant_id: tenant,
        user_id,
        role: Some(role),
        via,
    })
}

/// A bearer that is an engine-issued token for an agent DID. Such a caller
/// is judged only as that agent, never by a session cookie sent alongside.
fn agent_bearer(headers: &HeaderMap, ctx: &AuthCtx) -> bool {
    let (Some(token), Some(jwt)) = (bearer_token(headers), ctx.jwt.as_ref()) else {
        return false;
    };
    !token.starts_with(PAT_PREFIX)
        && jwt
            .verify::<AgentTokenClaims>(token)
            .is_ok_and(|d| is_agent_did(&d.claims.sub))
}

/// The caller as `agent`, already verified live, for a route needing
/// `access`: always in the agent's own tenant, with the role its membership
/// row there gives it. Agents never pass [`Access::Owner`],
/// [`Access::Account`], [`Access::Restore`] or [`Access::Member`].
pub async fn agent_owner(
    ctx: &AuthCtx,
    agent: &AgentInstance,
    access: Access,
) -> Result<Owner, Box<Response>> {
    let needed = match access {
        Access::Read(_) | Access::Manage(_) | Access::Admin => access.role(),
        _ => None,
    }
    .ok_or_else(|| fail(StatusCode::FORBIDDEN, "an agent cannot use this route"))?;
    if agent.status != "active" {
        return Err(fail(StatusCode::FORBIDDEN, "agent instance is not active"));
    }
    if lifecycle_block(console_store(ctx)?.as_ref(), &agent.tenant_id)
        .await
        .map_err(|e| internal("tenant state", e))?
        .is_some()
    {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "the agent's tenant is suspended",
        ));
    }
    let role = role_in(ctx, &agent.tenant_id, &agent.did, needed, access).await?;
    Ok(Owner {
        tenant_id: agent.tenant_id.clone(),
        user_id: agent.did.clone(),
        role: Some(role.min(Role::Admin)),
        via: OwnerVia::Agent {
            did: agent.did.clone(),
        },
    })
}

/// `user`'s role in `tenant`, refused below `needed` or while the tenant's
/// lifecycle blocks `access`.
async fn role_in(
    ctx: &AuthCtx,
    tenant: &str,
    user_id: &str,
    needed: Role,
    access: Access,
) -> Result<Role, Box<Response>> {
    let store = console_store(ctx)?;
    let role = effective_role(store.as_ref(), tenant, user_id)
        .await
        .map_err(|e| internal("resolve role", e))?
        .ok_or_else(|| fail(StatusCode::FORBIDDEN, "not a member of that tenant"))?;
    if role < needed {
        return Err(fail(
            StatusCode::FORBIDDEN,
            &format!("this needs the {} role", needed.as_str()),
        ));
    }
    let blocked = lifecycle_block(store.as_ref(), tenant)
        .await
        .map_err(|e| internal("tenant state", e))?;
    match blocked.as_deref() {
        Some(TENANT_DELETED) => {
            return Err(fail(StatusCode::FORBIDDEN, "the tenant was deleted"));
        }
        Some(_) if !matches!(access, Access::Owner | Access::Read(_) | Access::Member) => {
            return Err(fail(
                StatusCode::FORBIDDEN,
                "the tenant is scheduled for deletion; its owner can cancel that",
            ));
        }
        _ => {}
    }
    Ok(role)
}

/// [`owner`] plus the user's `auth_epoch`, for a write that grants access
/// to the account. The caller is authenticated again after the read, so a
/// takeover before it revoked the credential and one after moved the epoch.
pub async fn owner_at_epoch(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    access: Access,
) -> Result<(Owner, i64), Box<Response>> {
    let found = owner(headers, ctx, keys, access).await?;
    if matches!(found.via, OwnerVia::Agent { .. }) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "an agent cannot use this route",
        ));
    }
    let epoch = ctx
        .users
        .auth_epoch(&found.user_id)
        .await
        .map_err(|e| internal("read auth epoch", e))?
        .ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "user unknown"))?;
    let (again, _) = authenticate(headers, ctx, keys, access).await?;
    if again != found.user_id {
        return Err(fail(StatusCode::UNAUTHORIZED, "sign in again"));
    }
    Ok((found, epoch))
}

/// The account changed hands between authenticating and writing.
pub fn account_changed() -> Box<Response> {
    fail(
        StatusCode::CONFLICT,
        "the account changed hands; sign in again",
    )
}

async fn authenticate(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    access: Access,
) -> Result<(String, OwnerVia), Box<Response>> {
    if let Some(token) = bearer_token(headers) {
        if token.starts_with(PAT_PREFIX) {
            return token_user(ctx, token, access.scope()).await;
        }
        if keys.enabled() && keys.check(token) {
            return Err(fail(
                StatusCode::FORBIDDEN,
                "the admin key names no tenant; sign in as a tenant member",
            ));
        }
    }
    if let Some(sid) = session_cookie(headers) {
        let mgr = SessionManager::with_default_duration(ctx.sessions.clone());
        if let Ok(Some(session)) = mgr.resolve(&sid).await
            && !session.user_id.starts_with("did:")
        {
            return Ok((session.user_id, OwnerVia::Session { session_id: sid }));
        }
    }
    if bearer_token(headers).is_some() {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "this route needs a signed-in session or a personal access token",
        ));
    }
    Err(fail(StatusCode::UNAUTHORIZED, "sign in required"))
}

async fn token_user(
    ctx: &AuthCtx,
    token: &str,
    scope: Option<Scope>,
) -> Result<(String, OwnerVia), Box<Response>> {
    let store = console_store(ctx)?;
    let now = now_secs();
    let row = store
        .token_by_hash(&sha256_hex(token))
        .await
        .map_err(|e| internal("look up token", e))?
        .filter(|t| t.is_live(now))
        .ok_or_else(|| {
            fail(
                StatusCode::UNAUTHORIZED,
                "token invalid, expired or revoked",
            )
        })?;
    let Some(scope) = scope else {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "personal access tokens cannot use this route",
        ));
    };
    if !row.scopes.iter().any(|s| s == scope.as_str()) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            &format!("token lacks the {} scope", scope.as_str()),
        ));
    }
    let user = ctx
        .users
        .get_user_by_id(&row.user_id)
        .await
        .map_err(|e| internal("look up token owner", e))?;
    if user.is_none() {
        return Err(fail(
            StatusCode::UNAUTHORIZED,
            "token owner no longer exists",
        ));
    }
    if let Err(e) = store.touch_token(&row.id, now).await {
        tracing::warn!(error = %e, "console: could not record token use");
    }
    Ok((
        row.user_id,
        OwnerVia::Token {
            token_id: row.id,
            tenant_id: row.tenant_id,
        },
    ))
}
