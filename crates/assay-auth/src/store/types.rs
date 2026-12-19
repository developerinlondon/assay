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
    /// Human DID slug (the last segment of the user's DID). Minted at
    /// creation; `None` only on rows written before schema V15, where
    /// readers derive it deterministically via `User::did_slug`.
    #[serde(default)]
    pub did_slug: Option<String>,
}

/// Domain every NeutronID DID resolves under (did:web host).
pub const AGENT_DID_DOMAIN: &str = "neutronid.ai";

/// Prefix of DIDs minted before the move to [`AGENT_DID_DOMAIN`]. Stored
/// ones are rewritten at boot; one presented by a caller is refused.
pub const LEGACY_DID_PREFIX: &str = "did:web:agentid.rs:";

pub fn is_legacy_did(did: &str) -> bool {
    did.starts_with(LEGACY_DID_PREFIX)
}

impl User {
    /// Stored DID slug, or the deterministic derivation for legacy rows.
    pub fn did_slug(&self) -> String {
        match &self.did_slug {
            Some(slug) if !slug.is_empty() => slug.clone(),
            _ => derive_did_slug(
                self.email.as_deref(),
                self.display_name.as_deref(),
                &self.id,
            ),
        }
    }

    /// This human's DID: `did:web:neutronid.ai:<user-id>:<slug>`. For a
    /// personal tenant the user id is also the tenant id.
    pub fn did(&self) -> String {
        format!("did:web:{AGENT_DID_DOMAIN}:{}:{}", self.id, self.did_slug())
    }
}

pub fn derive_did_slug(email: Option<&str>, display_name: Option<&str>, user_id: &str) -> String {
    let local = email
        .map(|e| e.split('@').next().unwrap_or(""))
        .unwrap_or("");
    let slug = sanitize_did_slug(local);
    if !slug.is_empty() {
        return slug;
    }
    let slug = sanitize_did_slug(display_name.unwrap_or(""));
    if !slug.is_empty() {
        return slug;
    }
    let tail: String = user_id
        .chars()
        .rev()
        .filter(|c| c.is_alphanumeric())
        .take(8)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if tail.is_empty() {
        "user".to_string()
    } else {
        format!("user-{tail}")
    }
}

fn sanitize_did_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = true;
    for ch in raw.chars() {
        let ch = ch.to_ascii_lowercase();
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 32 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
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
    /// Tenant whose admin minted the code; `None` for a platform-admin mint.
    #[serde(default)]
    pub created_by_tenant: Option<String>,
    #[serde(default)]
    pub sent_to_email: Option<String>,
    #[serde(default)]
    pub revoked_at: Option<f64>,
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
    /// Who holds the instance key: `client` (the agent proved key
    /// possession at stamping) or `engine` (stamped through OAuth consent;
    /// no client key exists and token exchange is refused).
    #[serde(default = "default_custody")]
    pub custody: String,
    /// The signed-in human accountable for the agent's current key: who
    /// stamped it, bound it over OAuth, or issued the re-enrol code that
    /// replaced every older key. Never a foreign key, so an account's
    /// tombstone id stays put.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrolled_by: Option<String>,
    pub created_at: f64,
}

pub const CUSTODY_CLIENT: &str = "client";
pub const CUSTODY_ENGINE: &str = "engine";

fn default_custody() -> String {
    CUSTODY_CLIENT.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(email: Option<&str>, name: Option<&str>, slug: Option<&str>) -> User {
        User {
            id: "usr_abc123XYZ9".to_string(),
            email: email.map(str::to_string),
            email_verified: true,
            display_name: name.map(str::to_string),
            created_at: 0.0,
            did_slug: slug.map(str::to_string),
        }
    }

    #[test]
    fn slug_derives_from_email_local_part() {
        assert_eq!(
            user(Some("Nayeem.Syed+tag@Example.com"), None, None).did_slug(),
            "nayeem-syed-tag"
        );
        assert_eq!(
            user(Some("smn7818@gmail.com"), None, None).did_slug(),
            "smn7818"
        );
    }

    #[test]
    fn slug_falls_back_to_display_name_then_id_tail() {
        assert_eq!(
            user(None, Some("Nayeem Syed"), None).did_slug(),
            "nayeem-syed"
        );
        assert_eq!(user(None, None, None).did_slug(), "user-c123XYZ9");
    }

    #[test]
    fn stored_slug_wins_and_did_format() {
        let u = user(Some("a@b.co"), Some("Alice"), Some("alice-custom"));
        assert_eq!(u.did_slug(), "alice-custom");
        assert_eq!(u.did(), "did:web:neutronid.ai:usr_abc123XYZ9:alice-custom");
    }
}
