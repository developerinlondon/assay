//! Signed statements for key changes, and the per-request liveness check
//! that makes a rotated or revoked key's machine tokens stop working.

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;

use crate::agent_identity::{err, verify_instance_proof};
use crate::ctx::AuthCtx;
use crate::store::{AgentInstance, AgentKey, did_host, is_legacy_did};

pub const ROTATION_PREFIX: &str = "agentid-key-rotation/v1";
pub const REENROL_PREFIX: &str = "agentid-reenrol/v1";
pub const JOIN_PREFIX: &str = "agentid-join/v1";
const MAX_SKEW_SECS: i64 = 300;

fn invalid() -> Box<Response> {
    err(StatusCode::BAD_REQUEST, "statement is invalid or expired")
}

/// Split `prefix\nfield...\nexp` into its middle fields, checking the
/// prefix, the field count and that `exp` lies within the next 300 s.
fn statement_fields<'a>(
    statement: &'a str,
    prefix: &str,
    fields: usize,
    now: i64,
) -> Result<Vec<&'a str>, Box<Response>> {
    let lines: Vec<&str> = statement.split('\n').collect();
    if lines.len() != fields + 2 || lines[0] != prefix {
        return Err(invalid());
    }
    let exp: i64 = lines[fields + 1].trim().parse().map_err(|_| invalid())?;
    if exp <= now || exp > now + MAX_SKEW_SECS {
        return Err(invalid());
    }
    Ok(lines[1..=fields].to_vec())
}

pub struct RotationStatement<'a> {
    pub did: &'a str,
    pub old_key_id: &'a str,
    pub new_public_key: &'a str,
}

pub fn parse_rotation<'a>(
    statement: &'a str,
    did: &str,
    now: i64,
) -> Result<RotationStatement<'a>, Box<Response>> {
    let f = statement_fields(statement, ROTATION_PREFIX, 3, now)?;
    if f[0] != did {
        return Err(invalid());
    }
    Ok(RotationStatement {
        did: f[0],
        old_key_id: f[1],
        new_public_key: f[2],
    })
}

/// Returns the public key the statement enrols.
pub fn parse_reenrol<'a>(
    statement: &'a str,
    did: &str,
    now: i64,
) -> Result<&'a str, Box<Response>> {
    let f = statement_fields(statement, REENROL_PREFIX, 2, now)?;
    if f[0] != did {
        return Err(invalid());
    }
    Ok(f[1])
}

/// Returns the public key that asks to join with `code`.
pub fn parse_join<'a>(statement: &'a str, code: &str, now: i64) -> Result<&'a str, Box<Response>> {
    let f = statement_fields(statement, JOIN_PREFIX, 2, now)?;
    if f[0] != code {
        return Err(invalid());
    }
    Ok(f[1])
}

/// The active key that verifies `signature` over `statement`. With
/// `key_id`, only that key is tried.
pub fn verifying_key<'a>(
    keys: &'a [AgentKey],
    key_id: Option<&str>,
    statement: &str,
    signature: &str,
) -> Result<&'a AgentKey, Box<Response>> {
    keys.iter()
        .filter(|k| k.is_active() && key_id.is_none_or(|id| id == k.key_id))
        .find(|k| verify_instance_proof(&k.public_key, statement, signature).is_ok())
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "proof verification failed"))
}

/// Claims every engine-issued token carries, plus the key binding of
/// agent machine tokens.
#[derive(Debug, Deserialize)]
pub struct AgentTokenClaims {
    pub sub: String,
    #[serde(default)]
    pub agent_key: Option<String>,
    #[serde(default)]
    pub iat: Option<u64>,
}

#[derive(Debug)]
pub struct LiveAgent {
    pub instance: AgentInstance,
    /// The key the token was minted with; `None` for tokens without the
    /// `agent_key` claim.
    pub key_id: Option<String>,
}

pub fn is_agent_did(sub: &str) -> bool {
    sub.strip_prefix("did:web:")
        .and_then(|rest| rest.strip_prefix(did_host()))
        .is_some_and(|rest| rest.starts_with(':'))
}

fn key_revoked() -> Box<Response> {
    err(
        StatusCode::UNAUTHORIZED,
        "agent key revoked or rotated; exchange a new token",
    )
}

/// Whether a token for an agent subject is still good. `Ok(None)` means
/// the subject is not a stored agent (a human, or no identity store), and
/// the token is judged on its signature alone, as before.
///
/// A token naming its key needs that key active. A token without the
/// claim dies once any of the agent's keys is revoked after its `iat`.
pub async fn live_agent(
    ctx: &AuthCtx,
    claims: &AgentTokenClaims,
) -> Result<Option<LiveAgent>, Box<Response>> {
    if is_legacy_did(&claims.sub) {
        return Err(err(
            StatusCode::UNAUTHORIZED,
            "agent DID is from the retired domain; exchange a new token",
        ));
    }
    if !is_agent_did(&claims.sub) {
        return Ok(None);
    }
    let Some(store) = ctx.agent_identity.as_ref() else {
        return Ok(None);
    };
    let lookup_failed = |e: anyhow::Error| {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("lookup agent: {e}"),
        )
    };
    let Some(instance) = store
        .get_instance_by_did(&claims.sub)
        .await
        .map_err(lookup_failed)?
    else {
        return Ok(None);
    };
    if instance.status != "active" {
        return Err(err(StatusCode::FORBIDDEN, "agent instance is not active"));
    }
    if let Some(console) = ctx.console.as_deref() {
        match crate::console::tenancy::lifecycle_block(console, &instance.tenant_id).await {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Err(err(
                    StatusCode::FORBIDDEN,
                    "the agent's tenant is suspended",
                ));
            }
            Err(e) => return Err(lookup_failed(e)),
        }
    }
    let keys = store.list_keys(&instance.id).await.map_err(lookup_failed)?;
    let key_id = match claims.agent_key.as_deref() {
        Some(id) => {
            if !keys.iter().any(|k| k.key_id == id && k.is_active()) {
                return Err(key_revoked());
            }
            Some(id.to_string())
        }
        None => {
            let issued = claims.iat.unwrap_or(0) as f64;
            if keys
                .iter()
                .filter_map(|k| k.revoked_at)
                .any(|revoked| issued <= revoked.floor())
            {
                return Err(key_revoked());
            }
            None
        }
    };
    Ok(Some(LiveAgent { instance, key_id }))
}

/// The calling agent, from an engine-issued machine token only: a trusted
/// external issuer may name any subject and must not act as an agent here.
pub async fn agent_caller(ctx: &AuthCtx, headers: &HeaderMap) -> Result<LiveAgent, Box<Response>> {
    let unauthorized = || err(StatusCode::UNAUTHORIZED, "agent machine token required");
    let token = crate::gate::bearer_token(headers).ok_or_else(unauthorized)?;
    let jwt = ctx.jwt.as_ref().ok_or_else(unauthorized)?;
    let data = jwt
        .verify::<AgentTokenClaims>(token)
        .map_err(|_| unauthorized())?;
    live_agent(ctx, &data.claims)
        .await?
        .ok_or_else(unauthorized)
}

pub fn sha256_hex(value: &str) -> String {
    use sha2::{Digest, Sha256};
    data_encoding::HEXLOWER.encode(&Sha256::digest(value.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_did_detection() {
        assert!(is_agent_did("did:web:identity.example.test:usr_a:abc"));
        assert!(!is_agent_did("usr_a"));
        assert!(!is_agent_did("did:web:identity.example.testx:usr_a:abc"));
        assert!(!is_agent_did("did:web:other.example:usr_a:abc"));
    }

    #[test]
    fn rotation_statement_shape_and_expiry() {
        let did = "did:web:identity.example.test:usr_a:abc";
        let now = 1_000;
        let ok = format!("{ROTATION_PREFIX}\n{did}\nkey-1\nNEWKEY\n{}", now + 60);
        let parsed = parse_rotation(&ok, did, now).expect("valid");
        assert_eq!(parsed.old_key_id, "key-1");
        assert_eq!(parsed.new_public_key, "NEWKEY");
        assert_eq!(parsed.did, did);
        let other = format!(
            "{ROTATION_PREFIX}\ndid:web:identity.example.test:usr_b:x\nkey-1\nK\n{}",
            now + 60
        );
        assert!(parse_rotation(&other, did, now).is_err());
        let late = format!("{ROTATION_PREFIX}\n{did}\nkey-1\nK\n{}", now + 301);
        assert!(parse_rotation(&late, did, now).is_err());
        let past = format!("{ROTATION_PREFIX}\n{did}\nkey-1\nK\n{now}");
        assert!(parse_rotation(&past, did, now).is_err());
        let extra = format!("{ROTATION_PREFIX}\n{did}\nkey-1\nK\nX\n{}", now + 60);
        assert!(parse_rotation(&extra, did, now).is_err());
        let reenrol = format!("{REENROL_PREFIX}\n{did}\nkey-1\nK\n{}", now + 60);
        assert!(parse_rotation(&reenrol, did, now).is_err());
    }

    #[test]
    fn reenrol_statement_shape() {
        let did = "did:web:identity.example.test:usr_a:abc";
        let ok = format!("{REENROL_PREFIX}\n{did}\nPUB\n{}", 1_060);
        assert_eq!(parse_reenrol(&ok, did, 1_000).expect("valid"), "PUB");
        let wrong_prefix = format!("{ROTATION_PREFIX}\n{did}\nPUB\n{}", 1_060);
        assert!(parse_reenrol(&wrong_prefix, did, 1_000).is_err());
    }
}
