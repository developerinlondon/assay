//! The engine signs the chain head as a JWT with its token key, so a
//! verifier holding only the engine's JWKS can tell whether a head was
//! issued by the engine. Limit: whoever holds both the database and the
//! engine signing key can rewrite history and re-sign.

use serde::{Deserialize, Serialize};

use crate::console::chain::AuditHead;
use crate::ctx::AuthCtx;

const HEAD_TTL_SECS: u64 = 365 * 86_400;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HeadClaims {
    pub iss: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aud: Option<String>,
    pub sub: String,
    pub tenant: String,
    pub seq: i64,
    pub hash: String,
    pub anchor_seq: i64,
    pub anchor_hash: String,
    pub chain_start_us: i64,
    pub ts: u64,
    pub iat: u64,
    pub exp: u64,
}

pub const HEAD_SUBJECT: &str = "agentid-audit-head";

#[cfg(feature = "auth-jwt")]
pub fn sign(ctx: &AuthCtx, head: &AuditHead, now: u64) -> Option<String> {
    let jwt = ctx.jwt.as_ref()?;
    let claims = HeadClaims {
        iss: jwt.issuer(),
        aud: jwt.audience().into_iter().next(),
        sub: HEAD_SUBJECT.to_string(),
        tenant: head.tenant_id.clone(),
        seq: head.seq,
        hash: head.hash.clone(),
        anchor_seq: head.anchor_seq,
        anchor_hash: head.anchor_hash.clone(),
        chain_start_us: crate::console::chain::micros(head.chain_start),
        ts: now,
        iat: now,
        exp: now + HEAD_TTL_SECS,
    };
    jwt.issue(&claims).ok()
}

#[cfg(not(feature = "auth-jwt"))]
pub fn sign(_ctx: &AuthCtx, _head: &AuditHead, _now: u64) -> Option<String> {
    None
}

/// The claims of a head this engine signed, or `None`.
#[cfg(feature = "auth-jwt")]
pub fn open(ctx: &AuthCtx, token: &str) -> Option<HeadClaims> {
    let claims = ctx.jwt.as_ref()?.verify::<HeadClaims>(token).ok()?.claims;
    (claims.sub == HEAD_SUBJECT).then_some(claims)
}

#[cfg(not(feature = "auth-jwt"))]
pub fn open(_ctx: &AuthCtx, _token: &str) -> Option<HeadClaims> {
    None
}

/// Which key vouches for heads: the engine's active signing key id.
#[cfg(feature = "auth-jwt")]
pub fn trust_anchor(ctx: &AuthCtx) -> Option<String> {
    let jwt = ctx.jwt.as_ref()?;
    Some(format!(
        "{} key {}",
        jwt.issuer(),
        jwt.active_kid().unwrap_or_default()
    ))
}

#[cfg(not(feature = "auth-jwt"))]
pub fn trust_anchor(_ctx: &AuthCtx) -> Option<String> {
    None
}
