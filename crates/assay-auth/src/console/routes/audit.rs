//! The tenant audit feed: the writer every console, token-exchange and mail
//! path calls, and `GET /audit` (JSON or CSV) plus `GET /audit/summary`.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::owner::Caller;
use super::{Access, Reply, Scope, caller, fail, flatten, internal, new_id, now_secs};
use crate::console::store::{
    AuditQuery, AuditRecord, OUTCOME_DENIED, OUTCOME_HELD, OUTCOME_OK, SOURCES,
};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

const DEFAULT_PAGE: i64 = 50;
const MAX_PAGE: i64 = 200;
const MAX_CSV_ROWS: i64 = 5000;
const DAY_SECS: f64 = 86_400.0;

/// One event for the tenant audit feed. Build with [`Event::new`], then
/// hand to [`record`]. Never put a secret value in any field.
#[derive(Clone, Debug)]
pub struct Event {
    tenant_id: String,
    kind: String,
    action: String,
    outcome: &'static str,
    actor: String,
    agent_did: Option<String>,
    key_id: Option<String>,
    subject: Option<String>,
    detail: Value,
    collapse: Option<(String, f64)>,
    source: &'static str,
}

impl Event {
    pub fn new(tenant_id: &str, kind: &str, action: &str, actor: &str) -> Self {
        Self {
            tenant_id: tenant_id.to_string(),
            kind: kind.to_string(),
            action: action.to_string(),
            outcome: OUTCOME_OK,
            actor: actor.to_string(),
            agent_did: None,
            key_id: None,
            subject: None,
            detail: json!({}),
            collapse: None,
            source: "console",
        }
    }

    pub fn denied(mut self) -> Self {
        self.outcome = OUTCOME_DENIED;
        self
    }

    /// Parked for a human decision rather than allowed or refused.
    pub fn held(mut self) -> Self {
        self.outcome = OUTCOME_HELD;
        self
    }

    /// The surface the event came through (default `console`); one of
    /// [`SOURCES`].
    pub fn source(mut self, source: &'static str) -> Self {
        debug_assert!(SOURCES.contains(&source));
        self.source = source;
        self
    }

    pub fn agent(mut self, did: &str) -> Self {
        self.agent_did = Some(did.to_string());
        self
    }

    pub fn key(mut self, key_id: Option<&str>) -> Self {
        self.key_id = key_id.map(str::to_string);
        self
    }

    pub fn subject(mut self, subject: &str) -> Self {
        self.subject = Some(subject.to_string());
        self
    }

    pub fn detail(mut self, detail: Value) -> Self {
        self.detail = detail;
        self
    }

    /// Repeats of the same `key` within `window_secs` bump one row's count
    /// instead of adding rows, so a refusal loop cannot grow the table.
    pub fn collapse(mut self, key: &str, window_secs: f64) -> Self {
        self.collapse = Some((key.to_string(), window_secs));
        self
    }
}

fn to_record(event: Event, now: f64) -> (AuditRecord, Option<f64>) {
    let (dedupe_key, window) = match event.collapse {
        Some((key, window)) => (Some(key), Some(window)),
        None => (None, None),
    };
    let row = AuditRecord {
        id: new_id("aud"),
        tenant_id: event.tenant_id,
        created_at: now,
        last_at: now,
        kind: event.kind,
        action: event.action,
        outcome: event.outcome.to_string(),
        actor: event.actor,
        agent_did: event.agent_did,
        key_id: event.key_id,
        subject: event.subject,
        detail: event.detail,
        count: 1,
        dedupe_key,
        source: event.source.to_string(),
        seq: None,
        prev_hash: None,
        hash: None,
        delegation: None,
        commit: Default::default(),
    };
    (row, window)
}

/// A system row for a store call that chains it itself.
pub fn chained_marker(tenant: &str, kind: &str, action: &str, now: f64) -> AuditRecord {
    to_record(
        Event::new(tenant, kind, action, "system").source("system"),
        now,
    )
    .0
}

/// Best effort: a failed audit write is logged and never fails the request
/// that produced it.
pub async fn record(ctx: &AuthCtx, event: Event) {
    let Some(store) = ctx.console.as_ref() else {
        return;
    };
    let (row, window) = to_record(event, now_secs());
    if let Err(e) = store.append_audit(&row, window).await {
        tracing::warn!(error = %e, kind = %row.kind, "console: could not write tenant audit");
        crate::console::chain::note_dropped();
        let _ = store.record_dropped(&row.tenant_id).await;
    }
    notify(ctx, &row).await;
}

/// Held grant requests and refusals reach members who opted in by email.
async fn notify(ctx: &AuthCtx, row: &AuditRecord) {
    use crate::console::notify::tenant_event;
    let who = row.agent_did.as_deref().unwrap_or(&row.actor);
    if row.outcome == OUTCOME_HELD && row.kind == "grant" {
        let body = format!(
            "{who} asked for access ({}).\n\nApprove or deny it under Grants in the NeutronID console.",
            row.subject.as_deref().unwrap_or("unspecified")
        );
        tenant_event(
            ctx,
            &row.tenant_id,
            "grant_request",
            "NeutronID: access request waiting",
            &body,
        )
        .await;
    } else if row.outcome == OUTCOME_DENIED {
        let body = format!(
            "NeutronID refused {} by {who}. Further refusals in the next hour are not emailed.\n\nSee the Audit page for every refusal.",
            row.action
        );
        tenant_event(
            ctx,
            &row.tenant_id,
            "access_denied",
            "NeutronID: access refused",
            &body,
        )
        .await;
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct AuditParams {
    pub kind: Option<String>,
    /// Agent DID or instance id.
    pub agent: Option<String>,
    pub outcome: Option<String>,
    pub since: Option<f64>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
    pub format: Option<String>,
    pub source: Option<String>,
    /// Server-side search over actor, action, subject and agent DID.
    pub q: Option<String>,
}

fn encode_cursor(row: &AuditRecord) -> String {
    data_encoding::BASE64URL_NOPAD.encode(format!("{}|{}", row.created_at, row.id).as_bytes())
}

fn decode_cursor(raw: &str) -> Option<(f64, String)> {
    let bytes = data_encoding::BASE64URL_NOPAD.decode(raw.as_bytes()).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (at, id) = text.split_once('|')?;
    Some((at.parse().ok()?, id.to_string()))
}

async fn agent_filter(ctx: &AuthCtx, tenant: &str, raw: &str) -> Result<String, Box<Response>> {
    if raw.starts_with("did:") {
        return Ok(raw.to_string());
    }
    let store = crate::agent_identity::identity_store(ctx)?;
    match store.get_instance(tenant, raw).await {
        Ok(Some(i)) => Ok(i.did),
        Ok(None) => Err(fail(StatusCode::NOT_FOUND, "agent not found")),
        Err(e) => Err(internal("look up agent", e)),
    }
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(params): Query<AuditParams>,
) -> Response {
    flatten(list_inner(&ctx, &keys, &headers, params).await)
}

async fn list_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    params: AuditParams,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Read(Scope::AuditRead)).await?;
    let store = super::console_store(ctx)?;
    let csv = params.format.as_deref() == Some("csv");
    let cap = if csv { MAX_CSV_ROWS } else { MAX_PAGE };
    let limit = params.limit.unwrap_or(DEFAULT_PAGE).clamp(1, cap);
    let query = audit_query(ctx, &owner, params, limit + 1).await?;
    let mut rows = store
        .list_audit(&owner.tenant_id, &query)
        .await
        .map_err(|e| internal("list audit", e))?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    if csv {
        return Ok(csv_response(&rows));
    }
    let next_cursor = rows.last().filter(|_| has_more).map(encode_cursor);
    Ok(Json(json!({ "events": rows, "next_cursor": next_cursor })).into_response())
}

const MAX_SEARCH_CHARS: usize = 100;

async fn audit_query(
    ctx: &AuthCtx,
    owner: &Caller,
    params: AuditParams,
    limit: i64,
) -> Result<AuditQuery, Box<Response>> {
    let before = match params.cursor.as_deref() {
        Some(raw) => {
            Some(decode_cursor(raw).ok_or_else(|| fail(StatusCode::BAD_REQUEST, "bad cursor"))?)
        }
        None => None,
    };
    let agent_did = match params.agent.as_deref().filter(|a| !a.is_empty()) {
        Some(raw) => Some(agent_filter(ctx, &owner.tenant_id, raw).await?),
        None => None,
    };
    let search = params.q.filter(|q| !q.trim().is_empty());
    if search
        .as_ref()
        .is_some_and(|q| q.chars().count() > MAX_SEARCH_CHARS)
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "search is at most 100 characters",
        ));
    }
    Ok(AuditQuery {
        kind: params.kind.filter(|k| !k.is_empty()),
        agent_did,
        outcome: params.outcome.filter(|o| !o.is_empty()),
        since: params.since,
        before,
        viewer: Some(owner.user_id.clone()),
        source: params.source.filter(|s| !s.is_empty()),
        search,
        limit,
    })
}

/// Counts per kind, outcome and source under the same filters as the list,
/// so the console can label each filter chip.
pub async fn facets(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(params): Query<AuditParams>,
) -> Response {
    flatten(facets_inner(&ctx, &keys, &headers, params).await)
}

async fn facets_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    params: AuditParams,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Read(Scope::AuditRead)).await?;
    let store = super::console_store(ctx)?;
    let query = audit_query(ctx, &owner, params, 0).await?;
    let rows = store
        .audit_facets(&owner.tenant_id, &query)
        .await
        .map_err(|e| internal("audit facets", e))?;
    let (mut kind, mut outcome, mut source) = (json!({}), json!({}), json!({}));
    let mut total = 0;
    for (k, o, s, n) in rows {
        for (map, key) in [(&mut kind, k), (&mut outcome, o), (&mut source, s)] {
            map[&key] = json!(map[&key].as_i64().unwrap_or(0) + n);
        }
        total += n;
    }
    Ok(
        Json(json!({ "total": total, "kind": kind, "outcome": outcome, "source": source }))
            .into_response(),
    )
}

/// A cell an attacker could have influenced (a group name, a DID) must not
/// open as a formula in a spreadsheet.
fn csv_cell(raw: &str) -> String {
    let guarded = if raw.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{raw}")
    } else {
        raw.to_string()
    };
    format!("\"{}\"", guarded.replace('"', "\"\""))
}

fn csv_response(rows: &[AuditRecord]) -> Response {
    let mut out = String::from(
        "id,created_at,last_at,kind,action,outcome,actor,agent_did,key_id,subject,count,detail\n",
    );
    for r in rows {
        let cells = [
            r.id.clone(),
            r.created_at.to_string(),
            r.last_at.to_string(),
            r.kind.clone(),
            r.action.clone(),
            r.outcome.clone(),
            r.actor.clone(),
            r.agent_did.clone().unwrap_or_default(),
            r.key_id.clone().unwrap_or_default(),
            r.subject.clone().unwrap_or_default(),
            r.count.to_string(),
            r.detail.to_string(),
        ];
        let line: Vec<String> = cells.iter().map(|c| csv_cell(c)).collect();
        out.push_str(&line.join(","));
        out.push('\n');
    }
    let mut response = (StatusCode::OK, out).into_response();
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"audit.csv\""),
    );
    response
}

pub async fn summary(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(summary_inner(&ctx, &keys, &headers).await)
}

async fn summary_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Read(Scope::AuditRead)).await?;
    let store = super::console_store(ctx)?;
    let since = now_secs() - DAY_SECS;
    let denied = store
        .count_audit(&owner.tenant_id, OUTCOME_DENIED, since)
        .await
        .map_err(|e| internal("count audit", e))?;
    Ok(Json(json!({ "denied_24h": denied, "since": since })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_cells_are_quoted_and_formula_guarded() {
        assert_eq!(csv_cell("plain"), "\"plain\"");
        assert_eq!(csv_cell("a\"b"), "\"a\"\"b\"");
        assert_eq!(csv_cell("=HYPERLINK(1)"), "\"'=HYPERLINK(1)\"");
        assert_eq!(csv_cell("@x"), "\"'@x\"");
    }

    #[test]
    fn cursor_round_trips() {
        let row = AuditRecord {
            id: "aud_x".into(),
            tenant_id: "t".into(),
            created_at: 1_765_000_000.123_456,
            last_at: 0.0,
            kind: "k".into(),
            action: "a".into(),
            outcome: "ok".into(),
            actor: "u".into(),
            agent_did: None,
            key_id: None,
            subject: None,
            detail: json!({}),
            count: 1,
            dedupe_key: None,
            source: "console".into(),
            seq: None,
            prev_hash: None,
            hash: None,
            delegation: None,
            commit: Default::default(),
        };
        assert_eq!(
            decode_cursor(&encode_cursor(&row)),
            Some((row.created_at, "aud_x".to_string()))
        );
        assert_eq!(decode_cursor("!!"), None);
    }
}
