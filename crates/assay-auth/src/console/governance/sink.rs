//! Streaming audit export. Chained rows go out in seq order, 100 per batch,
//! with the engine-signed head and Standard Webhooks headers; the cursor
//! moves only on a 2xx. The URL guard runs on every attempt, redirects are
//! never followed, and `last_error` holds a status class only.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::console::audit_store::AuditSink;
use crate::console::routes::audit::{Event, record};
use crate::console::routes::{
    Access, Reply, caller, console_store, fail, flatten, internal, now_secs,
};
use crate::ctx::AuthCtx;
use crate::outbound::Outbound;
use crate::outbound::http::{PostError, post};
use crate::state::AdminApiKeys;

pub const BATCH: i64 = 100;
const MAX_BACKOFF_SECS: f64 = 3600.0;

pub fn aad(tenant: &str) -> String {
    format!("audit_sink:{tenant}")
}

fn outbound(ctx: &AuthCtx) -> Result<&Outbound, Box<Response>> {
    ctx.outbound.as_deref().ok_or_else(|| {
        fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "this server has no outbound key",
        )
    })
}

fn view(s: &AuditSink) -> Value {
    json!({
        "url": s.url, "cursor_seq": s.cursor_seq, "created_at": s.created_at,
        "last_ok_at": s.last_ok_at, "last_error_at": s.last_error_at, "last_error": s.last_error,
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SinkBody {
    pub url: String,
}

pub async fn put(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<SinkBody>,
) -> Response {
    flatten(put_inner(&ctx, &keys, &headers, body).await)
}

async fn put_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: SinkBody,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Owner).await?;
    let out = outbound(ctx)?;
    out.guard
        .check_static(&body.url)
        .map_err(|r| fail(StatusCode::UNPROCESSABLE_ENTITY, &r.describe()))?;
    let store = console_store(ctx)?;
    let secret = crate::outbound::sign::new_secret();
    let now = now_secs();
    let start = store
        .audit_head(&owner.tenant_id)
        .await
        .map_err(|e| internal("audit head", e))?
        .map_or(0, |h| h.anchor_seq);
    let sink = AuditSink {
        tenant_id: owner.tenant_id.clone(),
        url: body.url,
        secret_enc: out
            .secrets
            .seal(&aad(&owner.tenant_id), &secret)
            .map_err(|e| internal("seal", e))?,
        cursor_seq: start,
        created_at: now,
        updated_at: now,
        last_ok_at: None,
        last_error_at: None,
        last_error: None,
        last_test_at: None,
    };
    store
        .put_audit_sink(&sink)
        .await
        .map_err(|e| internal("audit sink", e))?;
    record(
        ctx,
        Event::new(&owner.tenant_id, "audit", "audit.sink.set", &owner.actor()).subject(&sink.url),
    )
    .await;
    let mut v = view(&sink);
    v["secret"] = json!(secret);
    Ok((StatusCode::CREATED, Json(v)).into_response())
}

pub async fn get(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Owner).await?;
            let sink = console_store(&ctx)?
                .audit_sink(&owner.tenant_id)
                .await
                .map_err(|e| internal("audit sink", e))?
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "no audit sink"))?;
            Ok(Json(view(&sink)).into_response())
        }
        .await,
    )
}

pub async fn delete(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Owner).await?;
            let gone = console_store(&ctx)?
                .delete_audit_sink(&owner.tenant_id)
                .await
                .map_err(|e| internal("audit sink", e))?;
            if !gone {
                return Err(fail(StatusCode::NOT_FOUND, "no audit sink"));
            }
            record(
                &ctx,
                Event::new(
                    &owner.tenant_id,
                    "audit",
                    "audit.sink.removed",
                    &owner.actor(),
                ),
            )
            .await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

/// Send an empty batch now; at most once a minute, never retried.
pub async fn test(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Owner).await?;
            let store = console_store(&ctx)?;
            let sink = store
                .audit_sink(&owner.tenant_id)
                .await
                .map_err(|e| internal("audit sink", e))?
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "no audit sink"))?;
            if !store
                .claim_sink_test(&owner.tenant_id, now_secs())
                .await
                .map_err(|e| internal("test slot", e))?
            {
                return Err(fail(StatusCode::TOO_MANY_REQUESTS, "one test a minute"));
            }
            let id = format!("audit_{}_test_{}", owner.tenant_id, now_secs() as i64);
            let result = deliver(&ctx, &sink, &id, Vec::new()).await;
            Ok(Json(json!({ "delivered": result.is_ok(), "error": result.err() })).into_response())
        }
        .await,
    )
}

fn status_class(status: u16) -> String {
    format!("HTTP {}xx", status / 100)
}

/// POST one batch. `Err` carries the class kept in `last_error`.
async fn deliver(
    ctx: &AuthCtx,
    sink: &AuditSink,
    webhook_id: &str,
    events: Vec<Value>,
) -> Result<(), String> {
    let out = ctx.outbound.as_deref().ok_or("no outbound key")?;
    let store = ctx.console.as_ref().ok_or("no console store")?;
    let secret = out
        .secrets
        .open(&aad(&sink.tenant_id), &sink.secret_enc)
        .map_err(|_| "secret unreadable".to_string())?;
    let head = store
        .audit_head(&sink.tenant_id)
        .await
        .map_err(|_| "head unavailable".to_string())?;
    let signed = head
        .as_ref()
        .and_then(|h| super::head::sign(ctx, h, now_secs() as u64));
    let body = serde_json::to_vec(&json!({
        "type": "rs.neutronid.audit.batch",
        "tenant": sink.tenant_id,
        "events": events,
        "signed_head": signed,
    }))
    .map_err(|_| "encode".to_string())?;
    let ts = now_secs() as i64;
    let mut headers = vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("webhook-id".to_string(), webhook_id.to_string()),
        ("webhook-timestamp".to_string(), ts.to_string()),
    ];
    if let Some(sig) = crate::outbound::sign::sign(&secret, webhook_id, ts, &body) {
        headers.push(("webhook-signature".to_string(), sig));
    }
    match post(&out.guard, &sink.url, &headers, body).await {
        Ok(o) if (200..300).contains(&o.status) => Ok(()),
        Ok(o) => Err(status_class(o.status)),
        Err(PostError::Refused(r)) => Err(r.code().to_string()),
        Err(PostError::Transport(_)) => Err("transport".to_string()),
    }
}

/// Account rows are shown only to the user who acted, so the export
/// carries just their chain position.
fn export_row(r: &crate::console::store::AuditRecord) -> Value {
    if r.kind == "account" {
        return json!({ "seq": r.seq, "prev_hash": r.prev_hash, "hash": r.hash, "redacted": true });
    }
    serde_json::to_value(r).unwrap_or(Value::Null)
}

fn backoff() -> &'static Mutex<HashMap<String, (u32, f64)>> {
    static B: OnceLock<Mutex<HashMap<String, (u32, f64)>>> = OnceLock::new();
    B.get_or_init(Default::default)
}

/// One delivery round over every sink.
pub async fn sink_pass(ctx: &AuthCtx) -> anyhow::Result<usize> {
    let Some(store) = ctx.console.as_ref() else {
        return Ok(0);
    };
    if ctx.outbound.is_none() {
        return Ok(0);
    }
    let now = now_secs();
    let mut sent = 0;
    for sink in store.all_audit_sinks().await? {
        let waiting = backoff()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&sink.tenant_id)
            .is_some_and(|(_, at)| *at > now);
        if waiting {
            continue;
        }
        let rows = store
            .audit_chain(&sink.tenant_id, sink.cursor_seq, BATCH)
            .await?;
        let (Some(first), Some(last)) = (
            rows.first().and_then(|r| r.seq),
            rows.last().and_then(|r| r.seq),
        ) else {
            continue;
        };
        let events: Vec<Value> = rows.iter().map(export_row).collect();
        let id = format!("audit_{}_{first}_{last}", sink.tenant_id);
        match deliver(ctx, &sink, &id, events).await {
            Ok(()) => {
                store
                    .sink_progress(&sink.tenant_id, Some(last), None, now)
                    .await?;
                backoff()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&sink.tenant_id);
                sent += rows.len();
            }
            Err(class) => {
                store
                    .sink_progress(&sink.tenant_id, None, Some(&class), now)
                    .await?;
                let mut b = backoff().lock().unwrap_or_else(|p| p.into_inner());
                let entry = b.entry(sink.tenant_id.clone()).or_insert((0, now));
                entry.0 += 1;
                entry.1 = now + (30.0 * 2f64.powi(entry.0 as i32)).min(MAX_BACKOFF_SECS);
            }
        }
    }
    Ok(sent)
}
