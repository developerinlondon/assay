//! `POST /audit/verify`: recompute the chain from its anchor, compare it
//! with the head and with what the caller expects, and hand back a freshly
//! signed head.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use crate::console::chain::{self, AuditHead, GENESIS};
use crate::console::routes::{
    Access, Reply, caller, console_store, fail, flatten, internal, now_secs,
};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

pub const MAX_ROWS_PER_CALL: i64 = 100_000;
const PAGE: i64 = 1000;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    pub seq: i64,
    pub hash: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyBody {
    /// A row the caller recorded earlier; it must still be in the chain.
    pub expect: Option<Expect>,
    /// A head this engine signed earlier (from a sink batch or a previous
    /// verify); its signature is checked and its (seq, hash) expected.
    pub signed_head: Option<String>,
    /// Continue a long walk after this seq.
    pub from_seq: Option<i64>,
}

pub async fn verify(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    body: Option<Json<VerifyBody>>,
) -> Response {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    flatten(verify_inner(&ctx, &keys, &headers, body).await)
}

fn empty_head(tenant: &str) -> AuditHead {
    AuditHead {
        tenant_id: tenant.to_string(),
        seq: 0,
        hash: GENESIS.to_string(),
        chain_start: 0.0,
        anchor_seq: 0,
        anchor_hash: GENESIS.to_string(),
        dropped: 0,
    }
}

async fn verify_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: VerifyBody,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Owner).await?;
    let store = console_store(ctx)?;
    let tenant = owner.tenant_id.clone();
    let head = store
        .audit_head(&tenant)
        .await
        .map_err(|e| internal("audit head", e))?
        .unwrap_or_else(|| empty_head(&tenant));
    let mut expect = body.expect;
    let mut signature_ok = None;
    if let Some(token) = body.signed_head.as_deref() {
        let claims = super::head::open(ctx, token).filter(|c| c.tenant == tenant);
        signature_ok = Some(claims.is_some());
        let claims = claims.ok_or_else(|| {
            fail(
                StatusCode::BAD_REQUEST,
                "signed_head is not a head this engine signed for this tenant",
            )
        })?;
        if expect.is_none() && claims.seq > head.anchor_seq {
            expect = Some(Expect {
                seq: claims.seq,
                hash: claims.hash,
            });
        }
    }
    let (mut prev_seq, mut prev_hash) = (head.anchor_seq, head.anchor_hash.clone());
    if let Some(from) = body.from_seq.filter(|f| *f > head.anchor_seq) {
        let row = store
            .audit_chain(&tenant, from - 1, 1)
            .await
            .map_err(|e| internal("audit chain", e))?;
        let row = row
            .first()
            .filter(|r| r.seq == Some(from))
            .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "from_seq is not in the chain"))?;
        prev_seq = from;
        prev_hash = row.hash.clone().unwrap_or_default();
    }
    let mut result = chain::Verification {
        ok: true,
        last_seq: prev_seq,
        last_hash: prev_hash.clone(),
        ..Default::default()
    };
    let mut expect_matched = expect
        .as_ref()
        .map(|e| e.seq == prev_seq && e.hash == prev_hash);
    let mut more = false;
    while result.ok && result.checked < MAX_ROWS_PER_CALL {
        let rows = store
            .audit_chain(&tenant, result.last_seq, PAGE)
            .await
            .map_err(|e| internal("audit chain", e))?;
        if rows.is_empty() {
            break;
        }
        if let Some(e) = expect.as_ref()
            && let Some(r) = rows.iter().find(|r| r.seq == Some(e.seq))
        {
            expect_matched = Some(r.hash.as_deref() == Some(e.hash.as_str()));
        }
        let page = chain::verify_rows(result.last_seq, result.last_hash.clone(), &rows);
        result.checked += page.checked;
        result.ok = page.ok;
        result.first_bad_seq = page.first_bad_seq;
        result.last_seq = page.last_seq;
        result.last_hash = page.last_hash;
        more = rows.len() as i64 == PAGE;
    }
    let complete = result.ok && !more;
    let head_matches = !complete || (result.last_seq == head.seq && result.last_hash == head.hash);
    let unchained = store
        .count_unchained(&tenant, head.chain_start)
        .await
        .map_err(|e| internal("unchained rows", e))?;
    let (redacted, erasures) = store
        .redaction_state(&tenant)
        .await
        .map_err(|e| internal("redactions", e))?;
    let unexplained = chain::unexplained_redactions(&redacted, &erasures);
    let now = now_secs();
    let ok = unexplained == 0
        && result.ok
        && head_matches
        && expect_matched != Some(false)
        && signature_ok != Some(false);
    Ok((
        StatusCode::OK,
        Json(json!({
            "ok": ok,
            "complete": complete,
            "checked": result.checked,
            "first_bad_seq": result.first_bad_seq,
            "continue_from_seq": (!complete && result.ok).then_some(result.last_seq),
            "head": head,
            "head_matches_chain": head_matches,
            "expect_matched": expect_matched,
            "signed_head_valid": signature_ok,
            "unchained_after_start": unchained,
            "redacted_rows": redacted.len(),
            "unexplained_redactions": unexplained,
            "dropped_appends": { "tenant": head.dropped, "this_process": chain::dropped_in_process() },
            "signed_head": super::head::sign(ctx, &head, now as u64),
            "trust_anchor": super::head::trust_anchor(ctx),
            "limits": "Proves rows were not changed or removed without the engine's signing key. Whoever holds both the database and that key can rewrite history.",
        })),
    )
        .into_response())
}
