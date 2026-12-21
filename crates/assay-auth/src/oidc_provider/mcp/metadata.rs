//! RFC 8414 authorization server metadata and RFC 9728 protected resource
//! metadata.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::{DEVICE_CODE_GRANT, McpProvider, OFFLINE_ACCESS, mcp};
use crate::ctx::AuthCtx;
use crate::oidc_provider::discovery::build_discovery;

/// Add the MCP-facing fields to a discovery document. One document serves
/// both `oauth-authorization-server` and `openid-configuration`.
pub fn extend_metadata(doc: &mut Value, issuer: &str, mcp: &McpProvider) {
    let Some(obj) = doc.as_object_mut() else {
        return;
    };
    let mut grants = vec!["authorization_code", "refresh_token"];
    if mcp.config.device_enabled {
        grants.push(DEVICE_CODE_GRANT);
        obj.insert(
            "device_authorization_endpoint".into(),
            json!(format!("{issuer}/device_authorization")),
        );
    }
    obj.insert("grant_types_supported".into(), json!(grants));
    if mcp.config.dcr_enabled {
        obj.insert(
            "registration_endpoint".into(),
            json!(format!("{issuer}/register")),
        );
    }
    obj.insert(
        "client_id_metadata_document_supported".into(),
        json!(mcp.config.cimd_enabled),
    );
    let mut scopes: Vec<String> = ["openid", "email", "profile", "org"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    scopes.extend(mcp.config.scopes.iter().cloned());
    scopes.push(OFFLINE_ACCESS.to_string());
    obj.insert("scopes_supported".into(), json!(scopes));
    obj.insert("response_modes_supported".into(), json!(["query"]));
}

pub fn authorization_server_metadata(issuer: &str, mcp: &McpProvider) -> Value {
    let mut doc = build_discovery(issuer);
    extend_metadata(&mut doc, issuer, mcp);
    doc
}

pub fn protected_resource_metadata(issuer: &str, mcp: &McpProvider) -> Value {
    let mut doc = json!({
        "resource": mcp.resource(),
        "authorization_servers": [issuer],
        "scopes_supported": mcp.config.scopes,
        "bearer_methods_supported": ["header"],
    });
    if let Some(name) = &mcp.config.resource_name {
        doc["resource_name"] = json!(name);
    }
    doc
}

/// RFC 9728 §3.1 path-inserted metadata URL for `resource`.
pub fn resource_metadata_url(resource: &str) -> Option<String> {
    let url = url::Url::parse(resource).ok()?;
    let path = url.path().trim_end_matches('/');
    Some(format!(
        "{}/.well-known/oauth-protected-resource{path}",
        url.origin().ascii_serialization()
    ))
}

/// `WWW-Authenticate` value for a 401/403 from the MCP resource.
pub fn www_authenticate(resource: &str, error: Option<&str>, scope: Option<&str>) -> String {
    let mut parts = Vec::new();
    if let Some(e) = error {
        parts.push(format!("error=\"{e}\""));
    }
    if let Some(s) = scope {
        parts.push(format!("scope=\"{s}\""));
    }
    if let Some(url) = resource_metadata_url(resource) {
        parts.push(format!("resource_metadata=\"{url}\""));
    }
    format!("Bearer {}", parts.join(", "))
}

fn issuer_and_mcp(ctx: &AuthCtx) -> Option<(String, McpProvider)> {
    let provider = ctx.oidc_provider.as_ref()?;
    Some((provider.issuer.clone(), mcp(provider)?.clone()))
}

fn issuer_path(issuer: &str) -> String {
    url::Url::parse(issuer)
        .map(|u| u.path().trim_end_matches('/').to_string())
        .unwrap_or_default()
}

/// `GET {issuer}/.well-known/oauth-authorization-server`.
pub async fn authorization_server_handler(State(ctx): State<AuthCtx>) -> Response {
    match issuer_and_mcp(&ctx) {
        Some((issuer, mcp)) => Json(authorization_server_metadata(&issuer, &mcp)).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `GET /.well-known/{oauth-authorization-server,openid-configuration}/<issuer path>`.
pub async fn authorization_server_inserted(
    State(ctx): State<AuthCtx>,
    Path(requested): Path<String>,
) -> Response {
    match issuer_and_mcp(&ctx) {
        Some((issuer, mcp))
            if issuer_path(&issuer) == format!("/{}", requested.trim_end_matches('/')) =>
        {
            Json(authorization_server_metadata(&issuer, &mcp)).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `GET /.well-known/oauth-protected-resource`.
pub async fn protected_resource_root(State(ctx): State<AuthCtx>) -> Response {
    match issuer_and_mcp(&ctx) {
        Some((issuer, mcp)) => Json(protected_resource_metadata(&issuer, &mcp)).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `GET /.well-known/oauth-protected-resource/<resource path>`.
pub async fn protected_resource_inserted(
    State(ctx): State<AuthCtx>,
    Path(requested): Path<String>,
) -> Response {
    match issuer_and_mcp(&ctx) {
        Some((issuer, mcp))
            if issuer_path(&mcp.resource()) == format!("/{}", requested.trim_end_matches('/')) =>
        {
            Json(protected_resource_metadata(&issuer, &mcp)).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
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
    fn as_metadata_advertises_what_is_implemented() {
        let doc =
            authorization_server_metadata("https://auth.identity.example.test/auth", &provider());
        assert_eq!(doc["issuer"], "https://auth.identity.example.test/auth");
        assert_eq!(doc["code_challenge_methods_supported"], json!(["S256"]));
        assert_eq!(doc["client_id_metadata_document_supported"], json!(true));
        assert_eq!(
            doc["registration_endpoint"],
            "https://auth.identity.example.test/auth/register"
        );
        assert_eq!(
            doc["device_authorization_endpoint"],
            "https://auth.identity.example.test/auth/device_authorization"
        );
        assert_eq!(
            doc["authorization_response_iss_parameter_supported"],
            json!(true)
        );
        assert!(
            doc["scopes_supported"]
                .as_array()
                .unwrap()
                .contains(&json!("org"))
        );
        let grants = doc["grant_types_supported"].as_array().unwrap();
        assert!(grants.contains(&json!(DEVICE_CODE_GRANT)));
        assert!(
            doc["token_endpoint_auth_methods_supported"]
                .as_array()
                .unwrap()
                .contains(&json!("none"))
        );
    }

    #[test]
    fn disabled_features_are_not_advertised() {
        let mut p = provider();
        p.config.dcr_enabled = false;
        p.config.device_enabled = false;
        p.config.cimd_enabled = false;
        let doc = authorization_server_metadata("https://i.example", &p);
        assert!(doc.get("registration_endpoint").is_none());
        assert!(doc.get("device_authorization_endpoint").is_none());
        assert_eq!(doc["client_id_metadata_document_supported"], json!(false));
    }

    #[test]
    fn protected_resource_metadata_names_resource_and_issuer() {
        let doc =
            protected_resource_metadata("https://auth.identity.example.test/auth", &provider());
        assert_eq!(doc["resource"], "https://identity.example.test/mcp");
        assert_eq!(
            doc["authorization_servers"],
            json!(["https://auth.identity.example.test/auth"])
        );
        assert!(
            !doc["scopes_supported"]
                .as_array()
                .unwrap()
                .contains(&json!(OFFLINE_ACCESS))
        );
    }

    #[test]
    fn www_authenticate_points_at_path_inserted_metadata() {
        assert_eq!(
            www_authenticate("https://identity.example.test/mcp", None, Some("messages")),
            "Bearer scope=\"messages\", resource_metadata=\"https://identity.example.test/.well-known/oauth-protected-resource/mcp\""
        );
    }
}
