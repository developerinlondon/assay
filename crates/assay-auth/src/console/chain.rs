//! The tamper-evident tenant audit chain: each chained row's `hash` covers
//! the previous row's hash and the row's immutable fields in RFC 8785 form.
//! The collapse counters (`count`, `last_at`) change after the fact and are
//! not hashed; a chained `audit.rollup` row records them instead.
//! `actor`, `subject` and `delegation` enter as salted commitments, so an
//! erasure can drop the value and its salt and the row still verifies.

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::store::{AuditRecord, Commitments};

/// `prev_hash` of the first row of a chain.
pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// The per-tenant chain head: the last chained row and the point pruning
/// has reached (`anchor_*`), from which verification starts.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AuditHead {
    pub tenant_id: String,
    pub seq: i64,
    pub hash: String,
    pub chain_start: f64,
    pub anchor_seq: i64,
    pub anchor_hash: String,
    pub dropped: i64,
}

static DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Count an append that failed in this process (also kept per tenant in
/// the head when the store can still write it).
pub fn note_dropped() {
    DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub fn dropped_in_process() -> u64 {
    DROPPED.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Microseconds, so the hash input holds no float.
pub fn micros(t: f64) -> i64 {
    (t * 1_000_000.0).round() as i64
}

/// `SHA-256(salt ‖ value)`, hex; the salt is 32 random bytes, hex.
pub fn commitment(salt: &str, value: &str) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update(value.as_bytes());
    data_encoding::HEXLOWER.encode(&h.finalize())
}

fn fresh_salt() -> String {
    data_encoding::HEXLOWER.encode(&crate::agent_identity::random_bytes::<32>())
}

fn delegation_text(r: &AuditRecord) -> Option<String> {
    r.delegation.as_ref().map(|d| d.to_string())
}

/// Salt and commit `actor`, `subject` and `delegation` of a new row.
pub fn commit_fields(r: &AuditRecord) -> Commitments {
    let pair = |v: Option<&str>| match v {
        Some(v) => {
            let salt = fresh_salt();
            let digest = commitment(&salt, v);
            (Some(salt), Some(digest))
        }
        None => (None, None),
    };
    let (actor_salt, actor_digest) = pair(Some(&r.actor));
    let (subject_salt, subject_digest) = pair(r.subject.as_deref());
    let (delegation_salt, delegation_digest) = pair(delegation_text(r).as_deref());
    Commitments {
        actor_salt,
        actor_digest,
        subject_salt,
        subject_digest,
        delegation_salt,
        delegation_digest,
        redacted: false,
    }
}

/// Each field with a salt must match its commitment; a field without one
/// was erased, which only a redacted row may have.
pub fn commitments_hold(r: &AuditRecord) -> bool {
    let c = &r.commit;
    let check = |salt: &Option<String>, digest: &Option<String>, value: Option<&str>| match (
        salt, digest, value,
    ) {
        (Some(s), Some(d), Some(v)) => commitment(s, v) == *d,
        (None, Some(_), _) => c.redacted,
        (None, None, None) => true,
        _ => false,
    };
    check(&c.actor_salt, &c.actor_digest, Some(&r.actor))
        && check(&c.subject_salt, &c.subject_digest, r.subject.as_deref())
        && check(
            &c.delegation_salt,
            &c.delegation_digest,
            delegation_text(r).as_deref(),
        )
}

fn hash_input(r: &AuditRecord, seq: i64) -> Value {
    json!({
        "id": r.id,
        "tenant_id": r.tenant_id,
        "seq": seq,
        "created_at_us": micros(r.created_at),
        "kind": r.kind,
        "action": r.action,
        "outcome": r.outcome,
        "actor_c": r.commit.actor_digest,
        "agent_did": r.agent_did,
        "key_id": r.key_id,
        "subject_c": r.commit.subject_digest,
        "detail": r.detail,
        "source": r.source,
        "delegation_c": r.commit.delegation_digest,
    })
}

pub fn row_hash(prev_hash: &str, r: &AuditRecord, seq: i64) -> String {
    let mut h = Sha256::new();
    h.update(prev_hash.as_bytes());
    h.update(b"\n");
    h.update(super::jcs::canonical(&hash_input(r, seq)).as_bytes());
    data_encoding::HEXLOWER.encode(&h.finalize())
}

/// Result of walking the chain from its anchor.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Verification {
    pub ok: bool,
    pub checked: i64,
    pub first_bad_seq: Option<i64>,
    pub last_seq: i64,
    pub last_hash: String,
}

/// Action of the chained row naming the rows an erasure redacted.
pub const ACCOUNT_ERASED: &str = "account.erased";

/// Redacted rows no later `account.erased` row names. `redacted` is
/// `(id, seq)`; `erasures` is `(seq, detail)` of `account.erased` rows.
pub fn unexplained_redactions(redacted: &[(String, i64)], erasures: &[(i64, Value)]) -> i64 {
    redacted
        .iter()
        .filter(|(id, seq)| {
            !erasures.iter().any(|(at, detail)| {
                at > seq
                    && detail["rows"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|r| r.as_str() == Some(id)))
            })
        })
        .count() as i64
}

/// Recompute `rows` (ascending, contiguous seq expected) from `prev`.
pub fn verify_rows(mut prev_seq: i64, mut prev_hash: String, rows: &[AuditRecord]) -> Verification {
    let mut out = Verification {
        ok: true,
        ..Default::default()
    };
    for r in rows {
        let seq = r.seq.unwrap_or(-1);
        let linked = seq == prev_seq + 1 && r.prev_hash.as_deref() == Some(prev_hash.as_str());
        let expected = row_hash(&prev_hash, r, seq);
        if !linked || !commitments_hold(r) || r.hash.as_deref() != Some(expected.as_str()) {
            out.ok = false;
            out.first_bad_seq = Some(seq);
            break;
        }
        out.checked += 1;
        prev_seq = seq;
        prev_hash = expected;
    }
    out.last_seq = prev_seq;
    out.last_hash = prev_hash;
    out
}

/// Who an erasure removes, and the name their rows carry afterwards.
#[derive(Clone, Debug)]
pub struct Erasure {
    pub user_id: String,
    pub did: String,
    /// Stable for this user within one tenant.
    pub pseudonym: String,
}

impl Erasure {
    fn names(&self, value: &str) -> bool {
        let user = format!("user:{}", self.user_id);
        value == self.user_id
            || value == self.did
            || value
                .strip_prefix(user.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '#']))
    }

    /// Whether the user acted in `r`.
    pub fn names_actor(&self, r: &AuditRecord) -> bool {
        self.names(&r.actor)
    }

    /// The row with every reference to the user replaced, or `None` when
    /// it names them nowhere. Replaced fields lose their salt.
    pub fn redact(&self, r: &AuditRecord) -> Option<AuditRecord> {
        let actor = self.names(&r.actor);
        let subject = r.subject.as_deref().is_some_and(|s| self.names(s));
        let delegation = r.delegation.as_ref().is_some_and(|d| {
            d.as_array().is_some_and(|links| {
                links
                    .iter()
                    .any(|l| l["sub"].as_str().is_some_and(|s| self.names(s)))
            })
        });
        if !(actor || subject || delegation) {
            return None;
        }
        let mut out = r.clone();
        if actor {
            out.actor = self.pseudonym.clone();
            out.commit.actor_salt = None;
        }
        if subject {
            out.subject = Some(self.pseudonym.clone());
            out.commit.subject_salt = None;
        }
        if delegation {
            out.delegation = None;
            out.commit.delegation_salt = None;
        }
        out.dedupe_key = None;
        out.commit.redacted = true;
        Some(out)
    }
}
