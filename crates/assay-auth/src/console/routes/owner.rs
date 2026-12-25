//! Who may call a console route: a signed-in user granted the route's
//! permission in the selected tenant, that user's personal access token carrying the
//! route's scope, or an agent (its engine token or MCP access token) with the
//! route's permission in the Org it names. Access comes from the caller's
//! grants, so an agent passes exactly the routes a person with its grants passes.
//! User JWTs and the admin api-key are refused.

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

use super::{console_store, fail, internal, now_secs};
use crate::agent_lifecycle::proof::{
    AgentTokenClaims, LiveAgent, agent_caller, is_agent_did, live_agent, sha256_hex,
};
use crate::authz::catalogue::{OPEN, SELF};
use crate::authz::gate::{self, Ask};
use crate::authz::need;
use crate::console::tenancy::{
    Role, TENANT_HEADER, effective_role, lifecycle_block, selected_tenant,
};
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
    Session { session_id: String },
    Token { token_id: String, tenant_id: String },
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
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        match &self.via {
            OwnerVia::Session { session_id } => Some(session_id),
            OwnerVia::Token { .. } => None,
        }
    }
}

/// How a [`Caller`] authenticated.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsoleCaller {
    Session {
        session_id: String,
    },
    Token {
        token_id: String,
        tenant_id: String,
    },
    /// An agent in its own tenant; [`Caller::user_id`] is this DID.
    Agent {
        did: String,
    },
}

/// The caller of a console route: a user or an agent, with its role in the
/// tenant the call acts in.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct Caller {
    pub tenant_id: String,
    /// The user id, or the agent's DID.
    pub user_id: String,
    /// `None` for [`Access::Account`] routes.
    pub role: Option<Role>,
    pub by: ConsoleCaller,
}

impl Caller {
    /// The actor recorded in the tenant audit feed.
    pub fn actor(&self) -> String {
        match &self.by {
            ConsoleCaller::Session { .. } => format!("user:{}", self.user_id),
            ConsoleCaller::Token { token_id, .. } => {
                format!("user:{}/token:{token_id}", self.user_id)
            }
            ConsoleCaller::Agent { did } => did.clone(),
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        match &self.by {
            ConsoleCaller::Session { session_id } => Some(session_id),
            _ => None,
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
pub async fn caller(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    access: Access,
) -> Result<Caller, Box<Response>> {
    resolve(headers, ctx, keys, access, None).await
}

/// [`caller`] checking `action` instead of the route's own permission, for
/// a handler that asks about a second permission.
pub async fn caller_as(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    access: Access,
    action: &'static str,
) -> Result<Caller, Box<Response>> {
    resolve(headers, ctx, keys, access, Some(action)).await
}

/// The permission and Org a call is checked against: the route's, else a
/// role-level permission for `access`. `explicit` replaces the action.
fn ask_for(access: Access, explicit: Option<&'static str>) -> (Ask, Option<String>) {
    let need = need::current().filter(|n| n.action != SELF && n.action != OPEN);
    let (mut ask, org) = match need {
        Some(n) => (Ask::from_need(&n), n.org),
        None => (
            Ask {
                action: coarse(access),
                object: None,
            },
            None,
        ),
    };
    if let Some(action) = explicit {
        ask.action = action;
        ask.object = None;
    }
    (ask, org)
}

fn coarse(access: Access) -> &'static str {
    match access.role() {
        Some(Role::Viewer) => "org.read",
        Some(Role::Member) => "org.member",
        Some(Role::Admin) => "org.admin",
        _ => "org.owner",
    }
}

async fn resolve(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    access: Access,
    explicit: Option<&'static str>,
) -> Result<Caller, Box<Response>> {
    if let Some(agent) = agent_of(headers, ctx).await? {
        return as_agent(ctx, headers, agent, access, explicit).await;
    }
    let (user_id, by) = authenticate(headers, ctx, keys, access).await?;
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
    if access.role().is_none() {
        return Ok(Caller {
            tenant_id: user_id.clone(),
            user_id,
            role: None,
            by,
        });
    };
    let (ask, named) = ask_for(access, explicit);
    let named_any = named.is_some() || headers.contains_key(TENANT_HEADER);
    let selected = named.unwrap_or_else(|| selected_tenant(headers, &user_id));
    let tenant = match &by {
        ConsoleCaller::Token { tenant_id, .. } => {
            if named_any && selected != *tenant_id {
                return Err(fail(
                    StatusCode::FORBIDDEN,
                    "this token is bound to another tenant",
                ));
            }
            tenant_id.clone()
        }
        _ => selected,
    };
    let role = role_in(ctx, &tenant, &user_id, &ask, access).await?;
    Ok(Caller {
        tenant_id: tenant,
        user_id,
        role,
        by,
    })
}

/// [`caller`] for a user only: an agent is refused, since an [`Owner`]
/// cannot name one.
pub async fn owner(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    access: Access,
) -> Result<Owner, Box<Response>> {
    user_owner(caller(headers, ctx, keys, access).await?)
}

fn user_owner(c: Caller) -> Result<Owner, Box<Response>> {
    let via = match c.by {
        ConsoleCaller::Session { session_id } => OwnerVia::Session { session_id },
        ConsoleCaller::Token {
            token_id,
            tenant_id,
        } => OwnerVia::Token {
            token_id,
            tenant_id,
        },
        ConsoleCaller::Agent { .. } => {
            return Err(fail(
                StatusCode::FORBIDDEN,
                "this route needs a signed-in session or a personal access token",
            ));
        }
    };
    Ok(Owner {
        tenant_id: c.tenant_id,
        user_id: c.user_id,
        role: c.role,
        via,
    })
}

/// The live agent a bearer names, without any role judgement: for routes
/// that describe the agent itself, where any live agent may read its own
/// descriptor but nothing wider.
pub async fn agent_instance(
    headers: &HeaderMap,
    ctx: &AuthCtx,
) -> Result<Option<AgentInstance>, Box<Response>> {
    agent_of(headers, ctx).await
}

/// The live agent a bearer names: an engine-issued token for an agent DID,
/// or an MCP access token. Such a caller is judged only as that agent, never
/// by a session cookie sent alongside.
async fn agent_of(
    headers: &HeaderMap,
    ctx: &AuthCtx,
) -> Result<Option<AgentInstance>, Box<Response>> {
    let (Some(token), Some(jwt)) = (bearer_token(headers), ctx.jwt.as_ref()) else {
        return Ok(None);
    };
    if token.starts_with(PAT_PREFIX) {
        return Ok(None);
    }
    if let Ok(data) = jwt.verify::<AgentTokenClaims>(token) {
        return Ok(live_agent(ctx, &data.claims).await?.map(|a| a.instance));
    }
    Ok(
        crate::oidc_provider::mcp::grant::authorize_mcp_bearer(ctx, headers)
            .await
            .ok()
            .map(|(_, instance)| instance),
    )
}

/// `agent` for a route needing `access`, in the Org the call names, else
/// its home Org, by its grants there. An agent has no account of its own,
/// so the account routes do not apply to it.
async fn as_agent(
    ctx: &AuthCtx,
    headers: &HeaderMap,
    agent: AgentInstance,
    access: Access,
    explicit: Option<&'static str>,
) -> Result<Caller, Box<Response>> {
    if access.role().is_none() {
        return Err(fail(StatusCode::NOT_FOUND, "not applicable to agents"));
    }
    let (ask, named) = ask_for(access, explicit);
    let tenant = named
        .or_else(|| header_tenant(headers))
        .unwrap_or_else(|| agent.tenant_id.clone());
    let role = role_in(ctx, &tenant, &agent.did, &ask, access).await?;
    Ok(Caller {
        tenant_id: tenant,
        user_id: agent.did.clone(),
        role,
        by: ConsoleCaller::Agent { did: agent.did },
    })
}

fn header_tenant(headers: &HeaderMap) -> Option<String> {
    Some(selected_tenant(headers, "")).filter(|t| !t.is_empty())
}

/// The caller of a route about one named Org: a person by their account,
/// an agent as itself in its own Org. The route checks the role it needs
/// in the named Org.
pub(crate) async fn org_caller(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
) -> Result<Caller, Box<Response>> {
    if ctx.organisation_only() && agent_of(headers, ctx).await?.is_none() {
        return caller(headers, ctx, keys, Access::Account).await;
    }
    caller(headers, ctx, keys, Access::Member).await
}

/// The calling agent itself, for a route an agent uses only on its own
/// behalf, such as filing an access request: no tenant role is needed.
pub(crate) async fn calling_agent(
    ctx: &AuthCtx,
    headers: &HeaderMap,
) -> Result<LiveAgent, Box<Response>> {
    agent_caller(ctx, headers).await
}

/// Whether `principal` may still act: always for a user, and for an agent
/// only while its instance is active.
pub(crate) async fn still_live(ctx: &AuthCtx, principal: &str) -> Result<bool, Box<Response>> {
    if !is_agent_did(principal) {
        return Ok(true);
    }
    Ok(crate::agent_identity::identity_store(ctx)?
        .get_instance_by_did(principal)
        .await
        .map_err(|e| internal("look up agent", e))?
        .is_some_and(|i| i.status == "active"))
}

/// `principal`'s membership role in `tenant` once [`gate::decide`] allows
/// `ask` there, refused while the tenant's lifecycle blocks `access`.
async fn role_in(
    ctx: &AuthCtx,
    tenant: &str,
    principal: &str,
    ask: &Ask,
    access: Access,
) -> Result<Option<Role>, Box<Response>> {
    if !ctx.permits_org(tenant) {
        return Err(fail(StatusCode::FORBIDDEN, "Select an organisation."));
    }
    gate::decide(ctx, principal, tenant, ask).await?;
    let store = console_store(ctx)?;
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
    effective_role(store.as_ref(), tenant, principal)
        .await
        .map_err(|e| internal("resolve role", e))
}

/// [`caller`] plus a user's `auth_epoch`, for a write that grants access to
/// the account. The user is authenticated again after the read, so a
/// takeover before it revoked the credential and one after moved the epoch.
/// An agent has no epoch (`None`): its writes stop with its revocation.
pub async fn caller_at_epoch(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    access: Access,
) -> Result<(Caller, Option<i64>), Box<Response>> {
    let found = caller(headers, ctx, keys, access).await?;
    if matches!(found.by, ConsoleCaller::Agent { .. }) {
        return Ok((found, None));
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
    Ok((found, Some(epoch)))
}

/// [`caller_at_epoch`] for a user only.
pub async fn owner_at_epoch(
    headers: &HeaderMap,
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    access: Access,
) -> Result<(Owner, i64), Box<Response>> {
    let (found, epoch) = caller_at_epoch(headers, ctx, keys, access).await?;
    let found = user_owner(found)?;
    let epoch = epoch.ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "user unknown"))?;
    Ok((found, epoch))
}

/// Whether `did` is shaped like an agent DID on this deployment's domain —
/// format only, for validating identifiers a caller supplies (service
/// bindings); identity judging stays in the lifecycle proof.
pub fn is_agent_shaped_did(did: &str) -> bool {
    crate::agent_lifecycle::proof::is_agent_did(did)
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
) -> Result<(String, ConsoleCaller), Box<Response>> {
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
            return Ok((session.user_id, ConsoleCaller::Session { session_id: sid }));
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
) -> Result<(String, ConsoleCaller), Box<Response>> {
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
        ConsoleCaller::Token {
            token_id: row.id,
            tenant_id: row.tenant_id,
        },
    ))
}
