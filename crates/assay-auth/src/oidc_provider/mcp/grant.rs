//! Agent stamping on consent, MCP access-token issuance, and the bearer
//! check the MCP resource runs on every request.

use axum::Json;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{McpProvider, OFFLINE_ACCESS, audit, mcp, metadata, now_secs};
use crate::agent_identity::create_instance_with_fresh_slug;
use crate::ctx::AuthCtx;
use crate::oidc_provider::token as tok;
use crate::oidc_provider::types::OidcClient;
use crate::store::{AgentIdentityStore, AgentInstance, Blueprint, CUSTODY_ENGINE};

pub const TOKEN_USE_ACCESS: &str = "access";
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
pub fn resolve_scopes(requested: &str, mcp: &McpProvider) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for s in requested.split_whitespace() {
        if IDENTITY_SCOPES.contains(&s) || out.iter().any(|o| o == s) {
            continue;
        }
        if s != OFFLINE_ACCESS && !mcp.config.scopes.iter().any(|m| m == s) {
            return Err(format!("scope {s:?} is not offered by this resource"));
        }
        out.push(s.to_string());
    }
    if !out.iter().any(|s| s != OFFLINE_ACCESS) {
        let mut all = mcp.config.scopes.clone();
        all.extend(out);
        return Ok(all);
    }
    Ok(out)
}

pub enum AgentChoice {
    New { name: String },
    Existing { instance_id: String },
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

/// Stamp a new engine-custodied instance for `client`, or bind to one of
/// the owner's existing engine-custodied instances.
pub async fn stamp_or_reuse(
    store: &dyn AgentIdentityStore,
    tenant: &str,
    client: &OidcClient,
    choice: AgentChoice,
    grants: &[String],
) -> Result<AgentInstance, String> {
    match choice {
        AgentChoice::Existing { instance_id } => {
            let inst = store
                .get_instance(tenant, &instance_id)
                .await
                .map_err(|e| internal("lookup instance", e))?
                .ok_or_else(|| "that agent does not exist".to_string())?;
            if inst.status != "active" || inst.custody != CUSTODY_ENGINE {
                return Err("that agent cannot be connected through OAuth".to_string());
            }
            Ok(inst)
        }
        AgentChoice::New { name } => {
            let name = name.trim();
            if name.is_empty() || name.chars().count() > MAX_AGENT_NAME_CHARS {
                return Err("name the agent (1 to 80 characters)".to_string());
            }
            let bp = ensure_blueprint(store, tenant, client, grants)
                .await
                .map_err(|e| internal("ensure blueprint", e))?;
            let inst =
                create_instance_with_fresh_slug(store, tenant, &bp, name, "", CUSTODY_ENGINE)
                    .await
                    .map_err(|e| internal("stamp instance", e))?;
            audit(
                "oauth.agent.stamped",
                &[
                    ("did", &inst.did),
                    ("tenant", tenant),
                    ("client_id", &client.client_id),
                ],
            );
            Ok(inst)
        }
    }
}

/// Engine-custodied instances the owner may bind a new client to.
pub async fn connectable_instances(
    store: &dyn AgentIdentityStore,
    tenant: &str,
) -> Vec<AgentInstance> {
    store
        .list_instances(tenant, None)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i.status == "active" && i.custody == CUSTODY_ENGINE)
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
        Ok(Some(i)) if i.status == "active" => i,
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
    Ok(claims)
}

/// Full per-request check for the MCP endpoint: bearer header, token
/// validity for the configured resource, and a still-active instance.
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
    match store.get_instance_by_did(&claims.sub).await {
        Ok(Some(inst)) if inst.status == "active" => Ok((claims, inst)),
        _ => Err(challenge(Some("invalid_token"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oidc_provider::mcp::McpConfig;
    use std::sync::Arc;

    fn provider() -> McpProvider {
        McpProvider::new(
            McpConfig::new("https://agentid.rs/mcp"),
            Arc::new(crate::oidc_provider::mcp::tests::NoStore),
        )
    }

    #[test]
    fn scopes_drop_identity_and_default_to_resource_scopes() {
        let p = provider();
        assert_eq!(resolve_scopes("", &p).unwrap(), vec!["mail"]);
        assert_eq!(resolve_scopes("openid profile", &p).unwrap(), vec!["mail"]);
        assert_eq!(
            resolve_scopes("offline_access", &p).unwrap(),
            vec!["mail", "offline_access"]
        );
        assert_eq!(resolve_scopes("mail mail", &p).unwrap(), vec!["mail"]);
        assert!(resolve_scopes("admin", &p).is_err());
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
            "https://auth.agentid.rs/auth".to_string(),
            vec!["https://auth.agentid.rs/auth".to_string()],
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
            iss: "https://auth.agentid.rs/auth".to_string(),
            sub: sub.to_string(),
            aud: aud.to_string(),
            client_id: "c".to_string(),
            tenant_id: "usr_a".to_string(),
            instance_id: "inst_a".to_string(),
            blueprint_id: "bp".to_string(),
            scope: "mail".to_string(),
            iat: now,
            exp: now + 900,
            jti: "j".to_string(),
            token_use: token_use.to_string(),
        }
    }

    #[test]
    fn verifier_accepts_only_tokens_for_this_resource() {
        let j = jwt();
        let did = "did:web:agentid.rs:usr_a:abc";
        let good = j
            .issue(&claims("https://agentid.rs/mcp", did, "access"))
            .unwrap();
        assert!(verify_mcp_access_token(&j, "https://agentid.rs/mcp", &good).is_ok());

        let other_aud = j
            .issue(&claims("https://other.example/mcp", did, "access"))
            .unwrap();
        assert_eq!(
            verify_mcp_access_token(&j, "https://agentid.rs/mcp", &other_aud),
            Err("token audience is not this resource")
        );
        let user_sub = j
            .issue(&claims("https://agentid.rs/mcp", "usr_a", "access"))
            .unwrap();
        assert!(verify_mcp_access_token(&j, "https://agentid.rs/mcp", &user_sub).is_err());
        let id_use = j
            .issue(&claims("https://agentid.rs/mcp", did, "id"))
            .unwrap();
        assert!(verify_mcp_access_token(&j, "https://agentid.rs/mcp", &id_use).is_err());
    }
}
