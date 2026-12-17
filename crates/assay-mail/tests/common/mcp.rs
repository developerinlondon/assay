//! MCP side of the test world: an OIDC provider with the MCP resource, agents
//! stamped through the consent path's own function, tokens minted by the
//! token endpoint's own function, and JSON-RPC calls against `/mcp`.

use assay_auth::oidc_provider::OidcProviderConfig;
use assay_auth::oidc_provider::mcp::grant::{AgentChoice, McpAccessClaims, issue_tokens};
use assay_auth::oidc_provider::mcp::{McpConfig, McpProvider, SqliteMcpStore};
use assay_auth::oidc_provider::store::*;
use assay_auth::oidc_provider::types::{OidcClient, TokenAuthMethod};
use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tower::ServiceExt;

use super::{Reply, World};

pub const ISSUER: &str = "https://engine.test";
pub const RESOURCE: &str = "https://agentid.rs/mcp";
pub const METADATA_URL: &str = "https://agentid.rs/.well-known/oauth-protected-resource/mcp";
pub const MODERN: &str = "2026-07-28";

pub fn provider(pool: &SqlitePool) -> OidcProviderConfig {
    OidcProviderConfig::new(
        ISSUER,
        url::Url::parse(ISSUER).unwrap(),
        SqliteOidcClientStore::new(pool.clone()).into_dyn(),
        SqliteOidcUpstreamStore::new(pool.clone()).into_dyn(),
        SqliteOidcCodeStore::new(pool.clone()).into_dyn(),
        SqliteOidcRefreshStore::new(pool.clone()).into_dyn(),
        SqliteOidcSessionStore::new(pool.clone()).into_dyn(),
        SqliteOidcConsentStore::new(pool.clone()).into_dyn(),
        SqliteOidcUpstreamStateStore::new(pool.clone()).into_dyn(),
    )
    .with_mcp(McpProvider::new(
        McpConfig::new(RESOURCE),
        SqliteMcpStore::new(pool.clone()).into_dyn(),
    ))
}

pub fn client() -> OidcClient {
    let mut c = OidcClient::new("https://client.example/mcp.json", "Example MCP client", 1.0);
    c.token_endpoint_auth_method = TokenAuthMethod::None;
    c.grant_types = vec!["authorization_code".to_string()];
    c
}

/// An agent connected over MCP: the instance an owner's consent stamps.
pub struct McpAgent {
    pub did: String,
    pub instance_id: String,
    pub tenant_id: String,
    pub token: String,
}

/// How a JSON-RPC request is framed.
#[derive(Clone, Copy)]
pub enum Framing {
    /// No `_meta`, no headers: a client of the 2025-xx revisions.
    Legacy,
    /// `_meta` plus the mirrored headers of revision 2026-07-28.
    Modern,
}

impl World {
    /// Stamp an engine-custodied instance in `tenant` (whose owner exists)
    /// and mint it an access token for the resource.
    pub async fn connect_mcp_agent(&self, tenant: &str, name: &str) -> McpAgent {
        let store = self.auth.agent_identity.as_ref().expect("identity store");
        let clients = &self
            .auth
            .oidc_provider
            .as_ref()
            .expect("oidc provider")
            .clients;
        let mcp = self
            .auth
            .oidc_provider
            .as_ref()
            .and_then(|p| p.mcp.as_ref())
            .expect("mcp provider");
        let instance = assay_auth::oidc_provider::mcp::connections::connect_agent(
            mcp,
            store.as_ref(),
            tenant,
            &client(),
            AgentChoice::New {
                name: name.to_string(),
            },
            &[],
            false,
        )
        .await
        .expect("stamp")
        .instance;
        let token = self.mint_mcp_token(&instance.did, &["mail"]).await;
        McpAgent {
            did: instance.did,
            instance_id: instance.id,
            tenant_id: instance.tenant_id,
            token,
        }
    }

    pub async fn mint_mcp_token(&self, did: &str, scopes: &[&str]) -> String {
        let scopes: Vec<String> = scopes.iter().map(|s| s.to_string()).collect();
        let response = issue_tokens(&self.auth, &client(), did, &scopes).await;
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        body["access_token"]
            .as_str()
            .unwrap_or_else(|| panic!("no access token: {body}"))
            .to_string()
    }

    /// Sign arbitrary MCP claims with the engine key, starting from a valid
    /// set for `agent` and letting the test change any field.
    pub fn forge_mcp_token(
        &self,
        agent: &McpAgent,
        edit: impl FnOnce(&mut McpAccessClaims),
    ) -> String {
        let now = assay_mail::ids::now_secs() as i64;
        let mut claims = McpAccessClaims {
            iss: ISSUER.to_string(),
            sub: agent.did.clone(),
            aud: RESOURCE.to_string(),
            client_id: client().client_id,
            tenant_id: agent.tenant_id.clone(),
            instance_id: agent.instance_id.clone(),
            blueprint_id: "bp".to_string(),
            scope: "mail".to_string(),
            iat: now,
            exp: now + 900,
            jti: "forged".to_string(),
            token_use: "access".to_string(),
        };
        edit(&mut claims);
        self.auth.jwt.as_ref().unwrap().issue(&claims).unwrap()
    }

    /// Raw HTTP to `/mcp`.
    pub async fn mcp_http(
        &self,
        method: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Reply {
        let mut req = Request::builder()
            .method(method)
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let response = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 4 << 20)
            .await
            .unwrap();
        Reply {
            status,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            headers,
        }
    }

    /// One JSON-RPC request, framed for `framing`.
    pub async fn rpc(&self, token: &str, framing: Framing, method: &str, params: Value) -> Reply {
        let mut params = params;
        let mut headers: Vec<(&str, String)> = Vec::new();
        if let Framing::Modern = framing {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": MODERN,
                "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "0" },
                "io.modelcontextprotocol/clientCapabilities": {},
            });
            headers.push(("mcp-protocol-version", MODERN.to_string()));
            headers.push(("mcp-method", method.to_string()));
            if let Some(name) = params.get("name").and_then(Value::as_str) {
                headers.push(("mcp-name", name.to_string()));
            }
        }
        let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        self.mcp_http("POST", Some(token), &headers, Some(body))
            .await
    }

    /// `tools/call` in the legacy framing; returns the JSON-RPC `result`.
    pub async fn tool(&self, token: &str, name: &str, arguments: Value) -> Value {
        let reply = self
            .rpc(
                token,
                Framing::Legacy,
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await;
        assert_eq!(reply.status, 200, "{name}: {}", reply.body);
        reply.body["result"].clone()
    }
}
