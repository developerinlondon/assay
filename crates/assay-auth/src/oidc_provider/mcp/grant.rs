//! Agent stamping on consent, MCP access-token issuance, and the bearer
//! check the MCP resource runs on every request.

use axum::Json;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{McpProvider, OFFLINE_ACCESS, audit, mcp, metadata, now_secs};
use crate::agent_identity::{create_instance_with_fresh_slug, random_bytes};
use crate::agent_lifecycle::profile::{KIND_SERVICE, effective_kind, effective_runtime};
use crate::ctx::AuthCtx;
use crate::oidc_provider::token as tok;
use crate::oidc_provider::types::{CustodyTransfer, OidcClient};
use crate::store::{AgentEvent, AgentIdentityStore, AgentInstance, Blueprint, CUSTODY_ENGINE};

pub const TOKEN_USE_ACCESS: &str = "access";
/// An OAuth-connected agent's last-seen is written at most this often per
/// instance and node.
const LAST_SEEN_EVERY_SECS: f64 = 60.0;
const MAX_AGENT_NAME_CHARS: usize = 80;
const IDENTITY_SCOPES: [&str; 3] = ["openid", "email", "profile"];

/// Claims of an access token issued for the MCP resource.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpAccessClaims {
    pub iss: String,
    /// Agent instance DID.
    pub sub: String,
    /// The MCP resource (RFC 8707).
    pub aud: String,
    pub client_id: String,
    pub tenant_id: String,
    pub instance_id: String,
    pub blueprint_id: String,
    pub scope: String,
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
    pub token_use: String,
}

/// An agent subject: grants for the MCP resource are recorded against the
/// instance DID, never a user id.
pub fn is_agent_subject(subject: &str) -> bool {
    subject.starts_with("did:web:")
}

/// Requested scopes narrowed to what the resource offers. Identity scopes
/// are dropped (the subject is an agent, not the user); an empty result
/// grants the resource's default scopes.
/// Owner-only console scopes (`storage:read`, `storage:write`): never
/// minted into an agent's MCP token, whatever the resource config lists.
pub const OWNER_ONLY_SCOPE_PREFIX: &str = "storage:";

pub fn resolve_scopes(requested: &str, mcp: &McpProvider) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for s in requested.split_whitespace() {
        if IDENTITY_SCOPES.contains(&s) || out.iter().any(|o| o == s) {
            continue;
        }
        if s.starts_with(OWNER_ONLY_SCOPE_PREFIX) {
            return Err(format!("scope {s:?} is for personal access tokens only"));
        }
        if s != OFFLINE_ACCESS && !mcp.config.scopes.iter().any(|m| m == s) {
            return Err(format!("scope {s:?} is not offered by this resource"));
        }
        out.push(s.to_string());
    }
    if !out.iter().any(|s| s != OFFLINE_ACCESS) {
        let mut all = mcp.config.scopes.clone();
        all.retain(|s| !s.starts_with(OWNER_ONLY_SCOPE_PREFIX));
        all.extend(out);
        return Ok(all);
    }
    Ok(out)
}

pub enum AgentChoice {
    New {
        name: String,
    },
    Existing {
        instance_id: String,
        /// The owner ticked the custody-transfer confirmation. Required to
        /// bind a client-custodied agent.
        transfer_custody: bool,
    },
}

/// Why binding an agent was refused.
#[derive(Debug, PartialEq)]
pub enum BindError {
    /// A client-custodied agent was picked without confirming the
    /// custody transfer; nothing changed.
    Unconfirmed {
        instance_id: String,
    },
    Refused(String),
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unconfirmed { .. } => f.write_str(
                "connecting this agent moves its key to NeutronID and revokes the keys it holds \
                 today; tick the confirmation to continue",
            ),
            Self::Refused(m) => f.write_str(m),
        }
    }
}

impl From<String> for BindError {
    fn from(m: String) -> Self {
        Self::Refused(m)
    }
}

/// An agent the owner may bind a client to, with what the picker shows.
pub struct ConnectableAgent {
    pub instance: AgentInstance,
    pub runtime: String,
}

impl ConnectableAgent {
    /// Binding it moves the key to the engine and revokes the old ones.
    pub fn needs_transfer(&self) -> bool {
        self.instance.custody != CUSTODY_ENGINE
    }
}

/// Blueprint ids are a global key, so the tenant is part of the hash: every
/// owner who connects the same client gets their own blueprint.
pub fn blueprint_id_for(tenant: &str, client_id: &str) -> String {
    let digest = Sha256::digest(format!("{tenant}\n{client_id}").as_bytes());
    format!("bp_mcp_{}", &data_encoding::HEXLOWER.encode(&digest)[..24])
}

async fn ensure_blueprint(
    store: &dyn AgentIdentityStore,
    tenant: &str,
    client: &OidcClient,
    grants: &[String],
) -> anyhow::Result<String> {
    let id = blueprint_id_for(tenant, &client.client_id);
    if store.get_blueprint(tenant, &id).await?.is_some() {
        return Ok(id);
    }
    let now = now_secs();
    let bp = Blueprint {
        id: id.clone(),
        tenant_id: tenant.to_string(),
        display_name: client.name.clone(),
        harness: "mcp".to_string(),
        default_skills: Vec::new(),
        transport: "mcp".to_string(),
        grants: grants.to_vec(),
        policy: json!({ "oauth_client_id": client.client_id, "custody": CUSTODY_ENGINE }),
        skills_manifest: Vec::new(),
        created_at: now,
        updated_at: now,
    };
    if let Err(e) = store.create_blueprint(&bp).await
        && store.get_blueprint(tenant, &id).await?.is_none()
    {
        return Err(e);
    }
    Ok(id)
}

/// The agent a consent approval names, and whether binding it still needs
/// the custody transfer the owner confirmed.
pub struct Binding {
    pub instance: AgentInstance,
    pub pending_transfer: bool,
}

/// Device-flow refusal for an agent that holds its own key.
pub const BROWSER_ONLY_TRANSFER: &str = "connect from a browser to move this agent";

/// Stamp a new engine-custodied instance for `client` while `actor`, the
/// approving user, still has `auth_epoch` `epoch`, or name one of the
/// owner's existing agents; either way `actor` becomes accountable for it,
/// recorded for an existing agent once its connection is bound. A
/// client-custodied agent needs the owner's confirmation and
/// `transfers_allowed`; nothing about it changes here. The transfer itself
/// runs only when the code is redeemed ([`complete_transfer`]).
#[allow(clippy::too_many_arguments)]
pub async fn stamp_or_reuse(
    store: &dyn AgentIdentityStore,
    tenant: &str,
    actor: &str,
    epoch: i64,
    client: &OidcClient,
    choice: AgentChoice,
    grants: &[String],
    transfers_allowed: bool,
) -> Result<Binding, BindError> {
    match choice {
        AgentChoice::Existing {
            instance_id,
            transfer_custody,
        } => {
            let mut instance = bind_existing(store, tenant, &instance_id).await?;
            if instance.custody == CUSTODY_ENGINE {
                instance.enrolled_by = Some(actor.to_string());
                return Ok(Binding {
                    instance,
                    pending_transfer: false,
                });
            }
            if !transfers_allowed {
                return Err(BROWSER_ONLY_TRANSFER.to_string().into());
            }
            if !transfer_custody {
                return Err(BindError::Unconfirmed {
                    instance_id: instance.id,
                });
            }
            Ok(Binding {
                instance,
                pending_transfer: true,
            })
        }
        AgentChoice::New { name } => {
            let name = name.trim();
            if name.is_empty() || name.chars().count() > MAX_AGENT_NAME_CHARS {
                return Err("name the agent (1 to 80 characters)".to_string().into());
            }
            let bp = ensure_blueprint(store, tenant, client, grants)
                .await
                .map_err(|e| internal("ensure blueprint", e))?;
            let inst = create_instance_with_fresh_slug(
                store,
                tenant,
                &bp,
                name,
                "",
                CUSTODY_ENGINE,
                actor,
                Some(epoch),
            )
            .await
            .map_err(|e| internal("stamp instance", e))?
            .ok_or_else(|| crate::agent_identity::ACCOUNT_CHANGED.to_string())?;
            audit(
                "oauth.agent.stamped",
                &[
                    ("did", &inst.did),
                    ("tenant", tenant),
                    ("client_id", &client.client_id),
                ],
            );
            Ok(Binding {
                instance: inst,
                pending_transfer: false,
            })
        }
    }
}

const CANNOT_CONNECT: &str = "that agent cannot be connected through OAuth";

async fn bind_existing(
    store: &dyn AgentIdentityStore,
    tenant: &str,
    instance_id: &str,
) -> Result<AgentInstance, BindError> {
    let inst = store
        .get_instance(tenant, instance_id)
        .await
        .map_err(|e| internal("lookup instance", e))?
        .ok_or_else(|| "that agent does not exist".to_string())?;
    let profile = store
        .get_profile(&inst.id)
        .await
        .map_err(|e| internal("lookup profile", e))?;
    if inst.status != "active" || effective_kind(profile.as_ref()) == KIND_SERVICE {
        return Err(CANNOT_CONNECT.to_string().into());
    }
    Ok(inst)
}

/// The audit record of a custody transfer `actor` approved for `client_id`.
pub fn transfer_event(
    instance: &AgentInstance,
    transfer: &CustodyTransfer,
    client_id: &str,
) -> AgentEvent {
    AgentEvent {
        id: format!(
            "evt_{}",
            data_encoding::BASE64URL_NOPAD.encode(&random_bytes::<12>())
        ),
        tenant_id: transfer.tenant_id.clone(),
        instance_id: instance.id.clone(),
        did: instance.did.clone(),
        event: "custody.transferred".to_string(),
        actor: transfer.actor.clone(),
        detail: json!({
            "old_custody": instance.custody,
            "new_custody": CUSTODY_ENGINE,
            "client_id": client_id,
        }),
        created_at: now_secs(),
    }
}

/// Run the transfer a redeemed code carries, for the code's subject `did`.
/// Refused when the agent changed since the owner approved (revoked,
/// already moved, made a service, or not the subject), or when the approver
/// is no longer an owner of a live tenant.
pub async fn complete_transfer(
    ctx: &AuthCtx,
    store: &dyn AgentIdentityStore,
    transfer: &CustodyTransfer,
    did: &str,
    client_id: &str,
) -> Result<(), &'static str> {
    let refused = "the agent can no longer be transferred";
    let Some(epoch) = transfer.epoch else {
        return Err(refused);
    };
    if !super::connections::may_transfer(ctx, &transfer.tenant_id, &transfer.actor).await {
        return Err(refused);
    }
    let instance = match store
        .get_instance(&transfer.tenant_id, &transfer.instance_id)
        .await
    {
        Ok(Some(i)) if i.did == did => i,
        Ok(_) => return Err(refused),
        Err(e) => {
            tracing::error!(error = %e, "lookup instance for transfer");
            return Err("token issuance failed");
        }
    };
    let event = transfer_event(&instance, transfer, client_id);
    match store.transfer_to_engine_custody(&event, epoch).await {
        Ok(true) => {
            audit(
                "oauth.agent.custody_transferred",
                &[
                    ("did", did),
                    ("tenant", &transfer.tenant_id),
                    ("actor", &transfer.actor),
                    ("client_id", client_id),
                ],
            );
            Ok(())
        }
        Ok(false) => Err(refused),
        Err(e) => {
            tracing::error!(error = %e, "transfer custody");
            Err("token issuance failed")
        }
    }
}

/// The owner's active agents a client may be bound to: engine-custodied
/// ones, and client-custodied ones by custody transfer. Services are never
/// offered.
pub async fn connectable_instances(
    store: &dyn AgentIdentityStore,
    tenant: &str,
) -> Vec<ConnectableAgent> {
    let instances = store.list_instances(tenant, None).await.unwrap_or_default();
    let profiles = store.list_profiles(tenant).await.unwrap_or_default();
    let blueprints = store.list_blueprints(tenant).await.unwrap_or_default();
    instances
        .into_iter()
        .filter(|i| i.status == "active")
        .filter_map(|instance| {
            let profile = profiles.iter().find(|p| p.instance_id == instance.id);
            if effective_kind(profile) == KIND_SERVICE {
                return None;
            }
            let blueprint = blueprints.iter().find(|b| b.id == instance.blueprint_id);
            let runtime = effective_runtime(blueprint, profile);
            Some(ConnectableAgent { instance, runtime })
        })
        .collect()
}

fn internal(context: &str, e: impl std::fmt::Display) -> String {
    tracing::error!(error = %e, "{context}");
    "something went wrong connecting the agent; try again".to_string()
}

pub(crate) fn token_error(status: StatusCode, code: &str, desc: &str) -> Response {
    let mut r = (
        status,
        Json(json!({ "error": code, "error_description": desc })),
    )
        .into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn random_jti() -> String {
    use rand::RngCore;
    let mut buf = [0u8; 16];
    rand::rng().fill_bytes(&mut buf);
    data_encoding::BASE64URL_NOPAD.encode(&buf)
}

/// `false` while the tenant is scheduled for deletion, being purged or
/// deleted, and when its state cannot be read.
async fn tenant_open(ctx: &AuthCtx, tenant: &str) -> bool {
    if !ctx.permits_org(tenant) {
        return false;
    }
    match ctx.console.as_deref() {
        None => true,
        Some(store) => matches!(
            crate::console::tenancy::lifecycle_block(store, tenant).await,
            Ok(None)
        ),
    }
}

/// Mint an access token (and a rotating refresh token when the client
/// holds the refresh grant) for the agent instance `did`.
pub async fn issue_tokens(
    ctx: &AuthCtx,
    client: &OidcClient,
    did: &str,
    scopes: &[String],
) -> Response {
    let (Some(provider), Some(jwt), Some(store)) = (
        ctx.oidc_provider.as_ref(),
        ctx.jwt.as_ref(),
        ctx.agent_identity.as_ref(),
    ) else {
        return token_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "agent tokens are not configured",
        );
    };
    let Some(mcp) = mcp(provider) else {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "no MCP resource is configured",
        );
    };
    let instance = match store.get_instance_by_did(did).await {
        Ok(Some(i)) if i.status == "active" && i.custody == CUSTODY_ENGINE => i,
        Ok(Some(i)) if i.status == "active" => {
            return token_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "the agent holds its own key",
            );
        }
        Ok(_) => {
            let _ = provider.refresh.revoke_for_user(did).await;
            return token_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "the agent was revoked",
            );
        }
        Err(e) => {
            return token_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", {
                tracing::error!(error = %e, "lookup agent");
                "token issuance failed"
            });
        }
    };
    if !tenant_open(ctx, &instance.tenant_id).await {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "the agent's tenant is suspended",
        );
    }
    let now = now_secs() as i64;
    let ttl = mcp.config.access_token_ttl_secs;
    let scope = scopes.join(" ");
    let claims = McpAccessClaims {
        iss: provider.issuer.clone(),
        sub: instance.did.clone(),
        aud: mcp.resource(),
        client_id: client.client_id.clone(),
        tenant_id: instance.tenant_id.clone(),
        instance_id: instance.id.clone(),
        blueprint_id: instance.blueprint_id.clone(),
        scope: scope.clone(),
        iat: now,
        exp: now + ttl,
        jti: random_jti(),
        token_use: TOKEN_USE_ACCESS.to_string(),
    };
    let access_token = match jwt.issue(&claims) {
        Ok(t) => t,
        Err(e) => {
            return token_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", {
                tracing::error!(error = %e, "sign access token");
                "token issuance failed"
            });
        }
    };
    let mut body = json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expires_in": ttl,
        "scope": scope,
    });
    if client.allows_grant("refresh_token") {
        let plaintext = tok::mint_refresh_token();
        let row = tok::build_refresh_row(&instance.did, &client.client_id, scopes, &plaintext);
        if let Err(e) = provider.refresh.create(&row).await {
            return token_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", {
                tracing::error!(error = %e, "persist refresh");
                "token issuance failed"
            });
        }
        body["refresh_token"] = json!(plaintext);
    }
    if let Err(e) = super::mark_used(provider, &client.client_id).await {
        tracing::warn!(error = %e, "mark dynamic client used");
    }
    audit(
        "oauth.mcp.token_issued",
        &[("did", &instance.did), ("client_id", &client.client_id)],
    );
    let mut r = (StatusCode::OK, Json(body)).into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// Verify a bearer token for the MCP resource: signature and issuer, then
/// `aud == resource`, access use, and an agent subject. Tokens minted for
/// any other audience are refused.
pub fn verify_mcp_access_token(
    jwt: &crate::jwt::JwtConfig,
    resource: &str,
    token: &str,
) -> Result<McpAccessClaims, &'static str> {
    let data = jwt
        .verify_provider_token::<McpAccessClaims>(token)
        .map_err(|_| "invalid token")?;
    let claims = data.claims;
    let expected = super::canonical_resource(resource).ok_or("resource misconfigured")?;
    if claims.aud != expected {
        return Err("token audience is not this resource");
    }
    if claims.token_use != TOKEN_USE_ACCESS || !is_agent_subject(&claims.sub) {
        return Err("not an MCP access token");
    }
    if crate::store::is_legacy_did(&claims.sub) {
        return Err("agent DID is from the retired domain");
    }
    Ok(claims)
}

/// Full per-request check for the MCP endpoint: bearer header, token
/// validity for the configured resource, a still-active instance, and a
/// connection the owner has not disconnected since the token was issued.
/// Failures carry the RFC 9728 `WWW-Authenticate` challenge.
pub async fn authorize_mcp_bearer(
    ctx: &AuthCtx,
    headers: &HeaderMap,
) -> Result<(McpAccessClaims, AgentInstance), Box<Response>> {
    let provider = ctx.oidc_provider.as_ref();
    let mcp = provider.and_then(mcp);
    let (Some(mcp), Some(jwt), Some(store)) = (mcp, ctx.jwt.as_ref(), ctx.agent_identity.as_ref())
    else {
        return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
    };
    let resource = mcp.resource();
    let challenge = |error: Option<&str>| {
        let mut r = StatusCode::UNAUTHORIZED.into_response();
        let value =
            metadata::www_authenticate(&resource, error, Some(&mcp.config.scopes.join(" ")));
        if let Ok(v) = HeaderValue::from_str(&value) {
            r.headers_mut().insert(header::WWW_AUTHENTICATE, v);
        }
        Box::new(r)
    };
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim)
        .ok_or_else(|| challenge(None))?;
    let claims = verify_mcp_access_token(jwt, &resource, token)
        .map_err(|_| challenge(Some("invalid_token")))?;
    let inst = match store.get_instance_by_did(&claims.sub).await {
        Ok(Some(inst)) if inst.status == "active" => inst,
        _ => return Err(challenge(Some("invalid_token"))),
    };
    if !tenant_open(ctx, &inst.tenant_id).await {
        return Err(challenge(Some("invalid_token")));
    }
    match mcp
        .store
        .connection_since(&inst.tenant_id, &claims.client_id)
        .await
    {
        Ok(Some(since)) if claims.iat as f64 >= since.floor() => {}
        _ => return Err(challenge(Some("invalid_token"))),
    }
    let now = now_secs();
    if let Some(console) = ctx.console.as_ref()
        && mcp.limiter.allow(
            &format!("last-seen:{}", inst.id),
            1,
            LAST_SEEN_EVERY_SECS,
            now,
        )
        && let Err(e) = console
            .touch_last_seen(&inst.tenant_id, &inst.id, None, now)
            .await
    {
        tracing::warn!(error = %e, "record MCP agent last-seen");
    }
    Ok((claims, inst))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oidc_provider::mcp::McpConfig;
    use std::sync::Arc;

    fn provider() -> McpProvider {
        McpProvider::new(
            McpConfig::new("https://identity.example.test/mcp"),
            Arc::new(crate::oidc_provider::mcp::tests::NoStore),
        )
    }

    #[test]
    fn storage_scopes_are_never_minted_into_mcp_tokens() {
        let mut p = provider();
        p.config.scopes.push("storage:write".into());
        assert!(resolve_scopes("messages storage:read", &p).is_err());
        assert!(resolve_scopes("storage:write", &p).is_err());
        let all = resolve_scopes("", &p).unwrap();
        assert!(all.iter().all(|s| !s.starts_with("storage:")), "{all:?}");
    }

    #[test]
    fn scopes_drop_identity_and_default_to_resource_scopes() {
        let p = provider();
        assert_eq!(resolve_scopes("", &p).unwrap(), vec!["messages"]);
        assert_eq!(
            resolve_scopes("openid profile", &p).unwrap(),
            vec!["messages"]
        );
        assert_eq!(
            resolve_scopes("offline_access", &p).unwrap(),
            vec!["messages", "offline_access"]
        );
        assert_eq!(
            resolve_scopes("messages messages", &p).unwrap(),
            vec!["messages"]
        );
        assert!(resolve_scopes("admin", &p).is_err());
    }

    #[test]
    fn transfer_event_names_the_acting_user_not_the_tenant() {
        let inst = AgentInstance {
            id: "inst_a".into(),
            blueprint_id: "bp".into(),
            tenant_id: "usr_t".into(),
            slug: "s".into(),
            display_name: "A".into(),
            did: "did:web:identity.example.test:usr_t:s".into(),
            public_key: String::new(),
            status: "active".into(),
            card_signature: None,
            card_statement: None,
            custody: "client".into(),
            enrolled_by: None,
            created_at: 0.0,
        };
        let t = CustodyTransfer {
            instance_id: "inst_a".into(),
            tenant_id: "usr_t".into(),
            actor: "usr_member".into(),
            epoch: Some(0),
        };
        let e = transfer_event(&inst, &t, "dcr_x");
        assert_eq!(e.actor, "usr_member");
        assert_eq!(e.tenant_id, "usr_t");
        assert_eq!(e.detail["old_custody"], "client");
        assert_eq!(e.detail["client_id"], "dcr_x");
    }

    #[test]
    fn blueprint_id_is_stable_per_tenant_and_client() {
        assert_eq!(blueprint_id_for("t", "a"), blueprint_id_for("t", "a"));
        assert_ne!(blueprint_id_for("t", "a"), blueprint_id_for("t", "b"));
        assert_ne!(blueprint_id_for("t", "a"), blueprint_id_for("u", "a"));
        assert!(blueprint_id_for("t", "a").starts_with("bp_mcp_"));
    }

    fn jwt() -> crate::jwt::JwtConfig {
        let cfg = crate::jwt::JwtConfig::new(
            "https://auth.identity.example.test/auth".to_string(),
            vec!["https://auth.identity.example.test/auth".to_string()],
        );
        cfg.set_active(
            crate::jwt::generate_ephemeral_ed25519("k").unwrap(),
            Vec::new(),
        );
        cfg
    }

    fn claims(aud: &str, sub: &str, token_use: &str) -> McpAccessClaims {
        let now = now_secs() as i64;
        McpAccessClaims {
            iss: "https://auth.identity.example.test/auth".to_string(),
            sub: sub.to_string(),
            aud: aud.to_string(),
            client_id: "c".to_string(),
            tenant_id: "usr_a".to_string(),
            instance_id: "inst_a".to_string(),
            blueprint_id: "bp".to_string(),
            scope: "messages".to_string(),
            iat: now,
            exp: now + 900,
            jti: "j".to_string(),
            token_use: token_use.to_string(),
        }
    }

    #[test]
    fn verifier_accepts_only_tokens_for_this_resource() {
        let j = jwt();
        let did = "did:web:identity.example.test:usr_a:abc";
        let good = j
            .issue(&claims("https://identity.example.test/mcp", did, "access"))
            .unwrap();
        assert!(verify_mcp_access_token(&j, "https://identity.example.test/mcp", &good).is_ok());

        let other_aud = j
            .issue(&claims("https://other.example/mcp", did, "access"))
            .unwrap();
        assert_eq!(
            verify_mcp_access_token(&j, "https://identity.example.test/mcp", &other_aud),
            Err("token audience is not this resource")
        );
        let user_sub = j
            .issue(&claims(
                "https://identity.example.test/mcp",
                "usr_a",
                "access",
            ))
            .unwrap();
        assert!(
            verify_mcp_access_token(&j, "https://identity.example.test/mcp", &user_sub).is_err()
        );
        let id_use = j
            .issue(&claims("https://identity.example.test/mcp", did, "id"))
            .unwrap();
        assert!(verify_mcp_access_token(&j, "https://identity.example.test/mcp", &id_use).is_err());
    }
}
