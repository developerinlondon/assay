//! The A2A v1.0 agent card and its detached JWS signature (A2A section 8.4:
//! `EdDSA` over the RFC 8785 canonical card without `signatures`).

use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::agent_identity::{AGENT_DID_DOMAIN, a2a_url, err};
use crate::agent_lifecycle::{persona, profile as p};
use crate::store::{AgentInstance, Blueprint};

pub const DID_EXTENSION_URI: &str = "https://neutronid.ai/ext/did/v1";
pub const MESSAGES_EXTENSION_URI: &str = "https://neutronid.ai/ext/messages/v1";

/// The public card. Blueprint free text is never published: the
/// description is the profile's, else a publishable runtime, else the
/// display name. Private service endpoints and private persona never
/// appear here.
pub(crate) fn agent_card_for(
    instance: &AgentInstance,
    blueprint: &Blueprint,
    profile: Option<&crate::store::AgentProfile>,
) -> Value {
    let skills: Vec<Value> = if !blueprint.skills_manifest.is_empty() {
        blueprint
            .skills_manifest
            .iter()
            .map(|e| skill(&e.name))
            .collect()
    } else {
        blueprint.default_skills.iter().map(|s| skill(s)).collect()
    };
    let runtime = p::public_label(p::effective_runtime(Some(blueprint), profile));
    let transport = p::public_label(p::effective_transport(Some(blueprint), profile))
        .unwrap_or_else(|| "unspecified".to_string());
    let description = profile
        .and_then(|pr| pr.description.clone())
        .or_else(|| runtime.clone())
        .unwrap_or_else(|| instance.display_name.clone());
    let mut did_params = json!({
        "did": instance.did,
        "kind": p::effective_kind(profile),
        "transport": transport,
        "dispatchable": true,
    });
    if let Some(runtime) = runtime {
        did_params["runtime"] = json!(runtime);
    }
    if let Some(pr) = profile.filter(|pr| !pr.model_backends.is_empty()) {
        did_params["modelBackends"] = json!(pr.model_backends);
    }
    let mut extensions = vec![
        json!({ "uri": MESSAGES_EXTENSION_URI, "required": false }),
        json!({ "uri": DID_EXTENSION_URI, "required": false, "params": did_params }),
    ];
    extensions.extend(persona::card_extension(profile));
    let mut card = json!({
        "name": instance.display_name,
        "description": description,
        "version": "1.0.0",
        "provider": { "organization": "NeutronID", "url": format!("https://{AGENT_DID_DOMAIN}") },
        "supportedInterfaces": [{
            "url": a2a_url(instance),
            "protocolBinding": "JSONRPC",
            "protocolVersion": "1.0",
        }],
        "capabilities": {
            "streaming": false,
            "pushNotifications": true,
            "extensions": extensions,
        },
        "securitySchemes": {
            "agentidJwt": { "httpAuthSecurityScheme": { "scheme": "Bearer", "bearerFormat": "JWT" } },
        },
        "securityRequirements": [{ "schemes": { "agentidJwt": { "list": [] } } }],
        "defaultInputModes": ["text/plain", "text/markdown", "application/json", "application/octet-stream"],
        "defaultOutputModes": ["text/plain", "text/markdown", "application/json"],
        "skills": skills,
    });
    if let Some(icon) = persona::icon_data_url(profile) {
        card["iconUrl"] = json!(icon);
    }
    card
}

fn skill(name: &str) -> Value {
    json!({ "id": name, "name": name, "description": name, "tags": [] })
}

pub use crate::console::jcs::canonical;

/// The JWS signing input: `BASE64URL(protected) || '.' || BASE64URL(payload)`.
pub fn signing_input(protected_b64: &str, card: &Value) -> String {
    let mut unsigned = card.clone();
    if let Some(obj) = unsigned.as_object_mut() {
        obj.remove("signatures");
    }
    format!(
        "{protected_b64}.{}",
        data_encoding::BASE64URL_NOPAD.encode(canonical(&unsigned).as_bytes())
    )
}

#[derive(Debug, Deserialize)]
struct ProtectedHeader {
    alg: String,
    kid: String,
}

/// The key id a protected header names, if it is `EdDSA` and its `kid` is
/// `<did>#<key_id>` of this DID.
fn header_key_id(protected_b64: &str, did: &str) -> Option<String> {
    let raw = data_encoding::BASE64URL_NOPAD
        .decode(protected_b64.as_bytes())
        .ok()?;
    let header: ProtectedHeader = serde_json::from_slice(&raw).ok()?;
    if header.alg != "EdDSA" {
        return None;
    }
    let key_id = header.kid.strip_prefix(did)?.strip_prefix('#')?;
    (!key_id.is_empty()).then(|| key_id.to_string())
}

/// Verify a detached JWS over `card` with an active key of `did`.
#[cfg(feature = "auth-jwt")]
pub(crate) fn verify_card_jws(
    did: &str,
    card: &Value,
    protected_b64: &str,
    signature_b64: &str,
    keys: &[crate::store::AgentKey],
) -> Result<(), Box<Response>> {
    let bad = || err(StatusCode::BAD_REQUEST, "card signature does not verify");
    let key_id = header_key_id(protected_b64, did).ok_or_else(bad)?;
    let input = signing_input(protected_b64, card);
    crate::agent_lifecycle::proof::verifying_key(keys, Some(&key_id), &input, signature_b64)
        .map(|_| ())
        .map_err(|_| bad())
}

/// The card with its stored signature attached when that signature still
/// verifies over exactly this card with an active key.
pub(crate) fn signed_agent_card(
    instance: &AgentInstance,
    blueprint: &Blueprint,
    profile: Option<&crate::store::AgentProfile>,
    keys: &[crate::store::AgentKey],
) -> Value {
    let mut card = agent_card_for(instance, blueprint, profile);
    #[cfg(feature = "auth-jwt")]
    if let (Some(protected), Some(signature)) = (&instance.card_statement, &instance.card_signature)
        && verify_card_jws(&instance.did, &card, protected, signature, keys).is_ok()
    {
        card["signatures"] = json!([{ "protected": protected, "signature": signature }]);
    }
    #[cfg(not(feature = "auth-jwt"))]
    let _ = keys;
    card
}

#[cfg(feature = "auth-jwt")]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardSignatureBody {
    pub did: String,
    /// BASE64URL JWS protected header: `{"alg":"EdDSA","kid":"<did>#<key_id>"}`.
    pub protected: String,
    pub signature: String,
}
