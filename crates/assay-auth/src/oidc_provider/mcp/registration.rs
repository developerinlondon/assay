//! RFC 7591 dynamic client registration for public MCP clients. Open (no
//! initial access token), rate limited per address and capped in total;
//! registrations idle past the configured TTL are deleted.

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use super::cimd::build_public_client;
use super::store::{ClientRegistration, KIND_DCR};
use super::{DCR_PREFIX, PeerIp, audit, client_ip, mcp, now_secs, sweep_expired};
use crate::ctx::AuthCtx;

const PER_IP_PER_HOUR: u32 = 20;
const GLOBAL_PER_HOUR: u32 = 1000;
pub const SWEEP_BATCH: i64 = 500;

#[derive(Debug, Deserialize)]
pub struct RegistrationRequest {
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    #[serde(default)]
    pub client_name: Option<String>,
    #[serde(default)]
    pub grant_types: Option<Vec<String>>,
    #[serde(default)]
    pub response_types: Option<Vec<String>>,
    #[serde(default)]
    pub token_endpoint_auth_method: Option<String>,
}

fn reg_error(status: StatusCode, code: &str, desc: &str) -> Response {
    (
        status,
        Json(json!({ "error": code, "error_description": desc })),
    )
        .into_response()
}

fn internal(context: &str, e: anyhow::Error) -> Response {
    tracing::error!(error = %e, "{context}");
    reg_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "registration failed",
    )
}

fn random_client_id() -> String {
    use rand::RngCore;
    let mut buf = [0u8; 18];
    rand::rng().fill_bytes(&mut buf);
    format!(
        "{DCR_PREFIX}{}",
        data_encoding::BASE64URL_NOPAD.encode(&buf)
    )
}

/// `POST {issuer}/register`.
pub async fn register_post(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    peer: PeerIp,
    body: axum::body::Bytes,
) -> Response {
    let Some(provider) = ctx.oidc_provider.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(mcp) = mcp(provider).filter(|m| m.config.dcr_enabled) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let now = now_secs();
    let ip = client_ip(&headers, &peer, mcp);
    if !mcp
        .limiter
        .allow(&format!("dcr:{ip}"), PER_IP_PER_HOUR, 3600.0, now)
        || !mcp.limiter.allow("dcr:*", GLOBAL_PER_HOUR, 3600.0, now)
    {
        audit("oauth.dcr.rate_limited", &[("ip", &ip)]);
        return reg_error(
            StatusCode::TOO_MANY_REQUESTS,
            "invalid_client_metadata",
            "registration rate limit exceeded",
        );
    }
    let req: RegistrationRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return reg_error(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                &format!("body: {e}"),
            );
        }
    };
    if req
        .response_types
        .as_ref()
        .is_some_and(|r| r.iter().any(|t| t != "code"))
    {
        return reg_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "only response_type \"code\" is supported",
        );
    }

    if let Err(e) = sweep_expired(provider, SWEEP_BATCH).await {
        tracing::warn!(error = %e, "sweep expired registrations");
    }
    match mcp.store.count_dcr_registrations().await {
        Ok(n) if n >= mcp.config.max_registrations => {
            // Full: make room by dropping the oldest registration that never
            // obtained a token; refuse only if every one is in use.
            match mcp.store.oldest_unused_dcr().await {
                Ok(Some(victim)) => {
                    if let Err(e) = provider.clients.delete(&victim).await {
                        return internal("evict registration", e);
                    }
                    if let Err(e) = mcp.store.delete_registration(&victim).await {
                        return internal("evict registration", e);
                    }
                    audit("oauth.dcr.evicted", &[("client_id", &victim)]);
                }
                Ok(None) => {
                    return reg_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "invalid_client_metadata",
                        "registration capacity reached",
                    );
                }
                Err(e) => return internal("find unused registration", e),
            }
        }
        Ok(_) => {}
        Err(e) => return internal("count registrations", e),
    }

    let client_id = random_client_id();
    let name = req.client_name.as_deref().unwrap_or("MCP client");
    let client = match build_public_client(
        &client_id,
        name,
        &req.redirect_uris,
        req.grant_types.as_deref(),
        req.token_endpoint_auth_method.as_deref(),
        &mcp.config.scopes,
        now,
    ) {
        Ok(c) => c,
        Err(e) => {
            let code = if e.contains("redirect_uri") {
                "invalid_redirect_uri"
            } else {
                "invalid_client_metadata"
            };
            return reg_error(StatusCode::BAD_REQUEST, code, &e);
        }
    };
    if let Err(e) = provider.clients.create(&client).await {
        return internal("persist client", e);
    }
    let registration = ClientRegistration {
        client_id: client_id.clone(),
        kind: KIND_DCR.to_string(),
        created_at: now,
        last_used_at: now,
        expires_at: now + mcp.config.registration_unused_ttl_secs,
    };
    if let Err(e) = mcp.store.put_registration(&registration).await {
        let _ = provider.clients.delete(&client_id).await;
        return internal("persist registration", e);
    }
    audit(
        "oauth.dcr.registered",
        &[
            ("client_id", &client_id),
            ("client_name", &client.name),
            ("ip", &ip),
        ],
    );
    (
        StatusCode::CREATED,
        Json(json!({
            "client_id": client_id,
            "client_id_issued_at": now as i64,
            "client_name": client.name,
            "redirect_uris": client.redirect_uris,
            "grant_types": client.grant_types,
            "response_types": client.response_types,
            "token_endpoint_auth_method": "none",
        })),
    )
        .into_response()
}
