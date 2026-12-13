//! Plain-old-data records persisted by the auth stores.
//!
//! Field shapes are deliberately database-agnostic: timestamps are
//! `f64` seconds since UNIX epoch (matches the engine's existing
//! convention), opaque ids/credential bytes are owned `String`/`Vec<u8>`.

use serde::{Deserialize, Serialize};

/// Authoritative user record. The `id` is opaque — typically a
/// `usr_<base64url>` string minted at signup time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub email: Option<String>,
    pub email_verified: bool,
    pub display_name: Option<String>,
    pub created_at: f64,
}

/// One stored WebAuthn credential. `transports` is a comma-separated
/// list (CSV) per the `auth.passkeys.transports` column shape — the
/// PG/SQLite stores serialise this on write.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PasskeyCred {
    pub credential_id: Vec<u8>,
    pub public_key: Vec<u8>,
    pub sign_count: u32,
    pub transports: Vec<String>,
    pub created_at: f64,
    /// Full serialised [`webauthn_rs::prelude::Passkey`] JSON blob. This
    /// is the *authoritative* re-verification material: the server feeds
    /// it (carrying the persisted sign-count) back into the library on
    /// the authentication ceremony so counter / clone-detection works.
    /// `None` only for legacy rows written before the column existed —
    /// those rows can no longer drive a discoverable login and must be
    /// re-registered.
    #[serde(default)]
    pub passkey_json: Option<String>,
}

/// One hashed, single-use sign-up invite. The plaintext code is shown
/// to the operator once at mint time; only its SHA-256 hex digest is
/// stored. `used_by_user_id`/`used_at` are set when the invite is
/// redeemed by a self-service sign-up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SignupInvite {
    pub code_hash: String,
    pub created_at: f64,
    pub expires_at: Option<f64>,
    pub used_by_user_id: Option<String>,
    pub used_at: Option<f64>,
}

/// Opaque server-side session. `id` is the cookie value the client
/// presents on every request; `csrf_token` is sent in a parallel
/// non-HttpOnly cookie and must match a header/form field on
/// state-changing requests (double-submit pattern).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub user_id: String,
    pub csrf_token: String,
    pub created_at: f64,
    pub expires_at: f64,
    pub ip_hash: Option<String>,
    pub user_agent_hash: Option<String>,
}

/// One pinned skill in a blueprint's recovery manifest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillManifestEntry {
    pub name: String,
    pub source: String,
    #[serde(default)]
    pub r#ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// Non-callable agent template; instances are stamped from it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Blueprint {
    pub id: String,
    pub tenant_id: String,
    pub display_name: String,
    pub harness: String,
    pub default_skills: Vec<String>,
    pub transport: String,
    pub grants: Vec<String>,
    pub policy: serde_json::Value,
    #[serde(default)]
    pub skills_manifest: Vec<SkillManifestEntry>,
    pub created_at: f64,
    pub updated_at: f64,
}

/// Entitlement state for a tenant's subscription to a service DID.
/// Money stays with the billing provider (`billing_ref`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Subscription {
    pub id: String,
    pub subscriber_tenant_id: String,
    pub service_tenant_id: String,
    pub service_slug: String,
    pub service_did: String,
    pub plan: String,
    pub limits: serde_json::Value,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_ref: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

/// Agent stamped from a blueprint, with its own slug, DID and key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentInstance {
    pub id: String,
    pub blueprint_id: String,
    pub tenant_id: String,
    pub slug: String,
    pub display_name: String,
    pub did: String,
    pub public_key: String,
    pub status: String,
    /// Instance-signed card statement + signature; cleared on key rotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_statement: Option<String>,
    pub created_at: f64,
}
