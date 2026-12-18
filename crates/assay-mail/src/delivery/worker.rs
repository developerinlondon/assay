//! The delivery worker: claims due jobs, sends them through the URL guard,
//! and records the outcome. Every engine replica may run one; a job is
//! claimed by exactly one of them.

use std::sync::Arc;

use rand::Rng;
use serde_json::Value;
use tokio::sync::Semaphore;

use super::payload;
use crate::ids::now_secs;
use crate::outbound::http::{PostError, post};
use crate::outbound::sign;
use crate::store::{Job, JobResult};
use crate::types::{DeliveryCtx, MailCtx};

const CLAIM_BATCH: i64 = 16;
const LOCK_SECS: f64 = 60.0;
const PARALLEL: usize = 8;

pub fn spawn_delivery(ctx: &MailCtx) -> Option<tokio::task::JoinHandle<()>> {
    let delivery = ctx.delivery.clone()?;
    let ctx = ctx.clone();
    // One gate for the life of the process: sends still running from a loop
    // that panicked keep their permits, so a restarted loop cannot exceed
    // PARALLEL.
    let gate = Arc::new(Semaphore::new(PARALLEL));
    Some(assay_domain::supervise::spawn_supervised(
        "mail-delivery",
        move || {
            let ctx = ctx.clone();
            let delivery = delivery.clone();
            let gate = Arc::clone(&gate);
            async move {
                loop {
                    run_once(&ctx, &delivery, &gate).await;
                    tokio::select! {
                        _ = ctx.wake.notified() => {}
                        _ = tokio::time::sleep(delivery.poll_interval) => {}
                    }
                }
            }
        },
    ))
}

/// Claim and send every due job once. Returns how many were attempted.
pub async fn run_once(ctx: &MailCtx, delivery: &DeliveryCtx, gate: &Arc<Semaphore>) -> usize {
    let jobs = match ctx
        .store
        .claim_due(now_secs(), LOCK_SECS, CLAIM_BATCH)
        .await
    {
        Ok(jobs) => jobs,
        Err(e) => {
            tracing::warn!(error = %e, "mail delivery: claim failed");
            return 0;
        }
    };
    let count = jobs.len();
    let mut running = Vec::with_capacity(count);
    for job in jobs {
        let Ok(permit) = gate.clone().acquire_owned().await else {
            break;
        };
        let (ctx, delivery) = (ctx.clone(), delivery.clone());
        running.push(tokio::spawn(async move {
            let result = attempt(&ctx, &delivery, &job).await;
            if let Err(e) = ctx.store.finish_job(&job, &result, now_secs()).await {
                tracing::warn!(error = %e, job = %job.id, "mail delivery: could not record outcome");
            }
            drop(permit);
        }));
    }
    for handle in running {
        if let Err(e) = handle.await
            && e.is_panic()
        {
            tracing::error!(
                "mail delivery: a send panicked; its job is retried when its lease lapses"
            );
        }
    }
    count
}

struct Request {
    url: String,
    secret: String,
    headers: Vec<(String, String)>,
    body: Value,
    /// Endpoint id, for its last-outcome fields.
    endpoint: Option<String>,
    jsonrpc: bool,
}

fn dead(error: impl Into<String>) -> JobResult {
    JobResult::Dead {
        status: None,
        error: error.into(),
    }
}

fn internal_retry(delivery: &DeliveryCtx, job: &Job, e: anyhow::Error) -> JobResult {
    tracing::warn!(error = %e, job = %job.id, "mail delivery: build failed");
    JobResult::Retry {
        at: now_secs() + delivery.delay_after(job.attempts),
        status: None,
        error: "internal error".into(),
    }
}

async fn build(ctx: &MailCtx, delivery: &DeliveryCtx, job: &Job) -> Result<Request, JobResult> {
    if let Some(id) = job.target.strip_prefix("endpoint:") {
        return build_endpoint(ctx, delivery, job, id).await;
    }
    if let Some(id) = job.target.strip_prefix("push:") {
        return build_push(ctx, delivery, job, id).await;
    }
    Err(dead("unknown target"))
}

/// Each attempt goes out only while the principal it serves (an endpoint's
/// recipient, a push config's sender) is still an active identity.
async fn still_active(
    ctx: &MailCtx,
    delivery: &DeliveryCtx,
    job: &Job,
    did: &str,
) -> Result<(), JobResult> {
    let auth = ctx
        .auth
        .as_ref()
        .ok_or_else(|| dead("no identity store to confirm the principal"))?;
    match crate::principal::resolve_did(auth, did).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(dead("principal no longer active")),
        Err(e) => Err(internal_retry(delivery, job, e)),
    }
}

use crate::api::endpoints::CE_BINARY;

async fn build_endpoint(
    ctx: &MailCtx,
    delivery: &DeliveryCtx,
    job: &Job,
    id: &str,
) -> Result<Request, JobResult> {
    let endpoint = ctx
        .store
        .get_endpoint_by_id(id)
        .await
        .map_err(|e| internal_retry(delivery, job, e))?
        .ok_or_else(|| dead("endpoint removed"))?;
    still_active(ctx, delivery, job, &endpoint.did).await?;
    let secret = delivery
        .secrets
        .open(
            &super::endpoint_aad(&endpoint.did, &endpoint.id),
            &endpoint.secret_enc,
        )
        .map_err(|_| dead("endpoint secret unreadable"))?;
    let a2a = endpoint.kind == "a2a";
    let body = if job.event == payload::EVENT_TEST {
        if a2a {
            payload::forward_test(&job.id, &endpoint.did)
        } else {
            payload::doorbell(ctx, &job.id, &endpoint.did, None)
        }
    } else {
        let stored = ctx
            .store
            .get_message(&job.message_id)
            .await
            .map_err(|e| internal_retry(delivery, job, e))?
            .ok_or_else(|| dead("message no longer exists"))?;
        if a2a {
            payload::forward(&job.id, &stored)
        } else if job.event == payload::EVENT_WAKE {
            let settings = ctx
                .store
                .get_delivery_settings(&endpoint.did)
                .await
                .map_err(|e| internal_retry(delivery, job, e))?
                .ok_or_else(|| dead("wake settings removed"))?;
            let unread = ctx
                .store
                .unread_count(&endpoint.did, now_secs())
                .await
                .map_err(|e| internal_retry(delivery, job, e))?;
            payload::wake(ctx, &job.id, &stored, &settings, unread)
        } else {
            payload::doorbell(ctx, &job.id, &endpoint.did, Some(&stored))
        }
    };
    let (mut headers, body) = if a2a {
        (
            vec![("content-type".to_string(), "application/json".to_string())],
            body,
        )
    } else if endpoint.ce_mode == CE_BINARY {
        payload::binary_mode(&body)
    } else {
        (
            vec![(
                "content-type".to_string(),
                payload::CLOUDEVENTS_JSON.to_string(),
            )],
            body,
        )
    };
    if a2a {
        headers.push(("a2a-version".to_string(), "1.0".to_string()));
    }
    if let (Some(scheme), Some(sealed)) = (&endpoint.auth_scheme, &endpoint.auth_enc) {
        let credentials = delivery
            .secrets
            .open(
                &super::endpoint_auth_aad(&endpoint.did, &endpoint.id),
                sealed,
            )
            .map_err(|_| dead("endpoint credentials unreadable"))?;
        headers.push((
            "authorization".to_string(),
            format!("{scheme} {credentials}"),
        ));
    }
    Ok(Request {
        url: endpoint.url,
        secret,
        headers,
        body,
        endpoint: Some(endpoint.id),
        jsonrpc: a2a,
    })
}

async fn build_push(
    ctx: &MailCtx,
    delivery: &DeliveryCtx,
    job: &Job,
    id: &str,
) -> Result<Request, JobResult> {
    let config = ctx
        .store
        .get_push_config_by_id(id)
        .await
        .map_err(|e| internal_retry(delivery, job, e))?
        .ok_or_else(|| dead("push config removed"))?;
    still_active(ctx, delivery, job, &config.owner_did).await?;
    let aad = super::push_aad(&config.id);
    let open = |v: &Option<String>| -> Result<Option<String>, JobResult> {
        v.as_ref()
            .map(|sealed| delivery.secrets.open(&aad, sealed))
            .transpose()
            .map_err(|_| dead("push secret unreadable"))
    };
    let secret = delivery
        .secrets
        .open(&aad, &config.secret_enc)
        .map_err(|_| dead("push secret unreadable"))?;
    let token = open(&config.token_enc)?;
    let credentials = open(&config.auth_enc)?;
    let task = ctx
        .store
        .get_task(&job.message_id)
        .await
        .map_err(|e| internal_retry(delivery, job, e))?
        .ok_or_else(|| dead("task no longer exists"))?;
    let messages = ctx
        .store
        .task_messages(&task.id, now_secs())
        .await
        .map_err(|e| internal_retry(delivery, job, e))?;
    let mut headers = vec![
        ("content-type".to_string(), payload::A2A_JSON.to_string()),
        ("a2a-version".to_string(), "1.0".to_string()),
    ];
    if let (Some(scheme), Some(credentials)) = (&config.auth_scheme, credentials) {
        headers.push((
            "authorization".to_string(),
            format!("{scheme} {credentials}"),
        ));
    }
    if let Some(token) = token {
        headers.push(("x-a2a-notification-token".to_string(), token));
    }
    Ok(Request {
        url: config.url,
        secret,
        headers,
        body: payload::status_update(&task, &messages),
        endpoint: None,
        jsonrpc: false,
    })
}

fn retryable(status: u16) -> bool {
    matches!(status, 408 | 425 | 429) || status >= 500
}

fn retry_or_dead(
    delivery: &DeliveryCtx,
    job: &Job,
    status: Option<u16>,
    error: String,
) -> JobResult {
    if job.attempts >= delivery.max_attempts || job.event == payload::EVENT_TEST {
        return JobResult::Dead { status, error };
    }
    let base = delivery.delay_after(job.attempts);
    let jittered = if base > 0.0 {
        rand::rng().random_range(base / 2.0..=base)
    } else {
        0.0
    };
    JobResult::Retry {
        at: now_secs() + jittered,
        status,
        error,
    }
}

/// A JSON-RPC answer with an `error` member is a refusal, not a delivery.
fn jsonrpc_error(body: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let code = v.get("error")?.get("code").and_then(Value::as_i64);
    Some(format!(
        "recipient answered JSON-RPC error {}",
        code.unwrap_or(0)
    ))
}

async fn attempt(ctx: &MailCtx, delivery: &DeliveryCtx, job: &Job) -> JobResult {
    let request = match build(ctx, delivery, job).await {
        Ok(r) => r,
        Err(result) => return result,
    };
    let body = serde_json::to_vec(&request.body).unwrap_or_default();
    let webhook_id = format!("msg_{}", job.id);
    let ts = now_secs() as i64;
    let mut headers = request.headers;
    headers.push(("webhook-id".to_string(), webhook_id.clone()));
    headers.push(("webhook-timestamp".to_string(), ts.to_string()));
    if let Some(sig) = sign::sign(&request.secret, &webhook_id, ts, &body) {
        headers.push(("webhook-signature".to_string(), sig));
    }
    let result = match post(&delivery.guard, &request.url, &headers, body).await {
        Ok(out) if (200..300).contains(&out.status) => {
            match request.jsonrpc.then(|| jsonrpc_error(&out.body)).flatten() {
                Some(error) => JobResult::Dead {
                    status: Some(out.status),
                    error,
                },
                None => JobResult::Delivered { status: out.status },
            }
        }
        Ok(out) if retryable(out.status) => retry_or_dead(
            delivery,
            job,
            Some(out.status),
            format!("HTTP {}", out.status),
        ),
        Ok(out) => JobResult::Dead {
            status: Some(out.status),
            error: format!("HTTP {}", out.status),
        },
        Err(PostError::Refused(r)) => dead(r.code()),
        Err(PostError::Transport(why)) => retry_or_dead(delivery, job, None, why),
    };
    if let Some(endpoint) = &request.endpoint {
        let error = match &result {
            JobResult::Delivered { .. } => None,
            JobResult::Retry { error, .. } | JobResult::Dead { error, .. } => Some(error.as_str()),
        };
        if let Err(e) = ctx
            .store
            .record_endpoint_outcome(endpoint, error, now_secs())
            .await
        {
            tracing::warn!(error = %e, "mail delivery: could not record endpoint outcome");
        }
    }
    result
}
