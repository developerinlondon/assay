//! Per-agent delivery mode (push, wake or pull) with its wake settings, and
//! the per-contact wake flag. The owner sets them; the send path reads them.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use assay_auth::AuthCtx;
use assay_auth::console::routes::audit::{Event, record};
use assay_auth::console::routes::{Access, Caller, Scope, caller};
use assay_auth::state::AdminApiKeys;

use super::error::{ApiError, api_error, api_error_code, internal, rate_limited};
use super::flatten;
use super::owner::agent_of;
use super::owner_common::{MODES, Party, party_of, tenant_parties, wake_json};
use crate::ids::now_secs;
use crate::principal::PrincipalCache;
use crate::store::{DeliverySettings, TEST_INTERVAL_SECS, TestQueued};
use crate::types::MailCtx;

const DAY_SECS: f64 = 86_400.0;
const MAX_COMMAND_CHARS: usize = 512;
const MAX_LABEL_CHARS: usize = 128;
const MAX_BATCH_SECS: i64 = 3600;
const MIN_TIMEOUT_SECS: i64 = 10;
const MAX_TIMEOUT_SECS: i64 = 3600;
const DEFAULT_TIMEOUT_SECS: i64 = 600;

fn bad(message: &str) -> Box<Response> {
    api_error(ApiError::BadRequest, message)
}

pub(super) async fn list(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(list_inner(&ctx, &auth, &keys, &headers).await)
}

async fn list_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
) -> Result<Response, Box<Response>> {
    let owner = caller(headers, auth, keys, Access::Manage(Scope::MailRead)).await?;
    let now = now_secs();
    let (instances, _) = tenant_parties(auth, &owner).await?;
    let settings: HashMap<String, DeliverySettings> = ctx
        .store
        .list_delivery_settings(&owner.tenant_id)
        .await
        .map_err(|e| internal("list delivery settings", &e))?
        .into_iter()
        .map(|s| (s.did.clone(), s))
        .collect();
    let failures: HashMap<String, i64> = ctx
        .store
        .endpoint_health(&owner.tenant_id, now - DAY_SECS)
        .await
        .map_err(|e| internal("load delivery health", &e))?
        .into_iter()
        .map(|h| (h.did, h.failures))
        .collect();
    let reads: HashMap<String, f64> = ctx
        .store
        .last_reads(&owner.tenant_id)
        .await
        .map_err(|e| internal("load last reads", &e))?
        .into_iter()
        .collect();
    let mut agents: Vec<Value> = Vec::new();
    let mut counts = HashMap::from([("push", 0), ("wake", 0), ("pull", 0)]);
    let mut failing = 0;
    for i in instances.iter().filter(|i| i.status == "active") {
        let endpoint = ctx
            .store
            .get_endpoint(&i.did)
            .await
            .map_err(|e| internal("load endpoint", &e))?;
        let stored = settings.get(&i.did);
        let mode = stored
            .map(|s| s.mode.as_str())
            .unwrap_or(if endpoint.is_some() { "push" } else { "pull" });
        *counts.entry(mode).or_insert(0) += 1;
        let failed = failures.get(&i.did).copied().unwrap_or(0);
        failing += failed;
        let unread = ctx
            .store
            .unread_count(&i.did, now)
            .await
            .map_err(|e| internal("count unread", &e))?;
        let last_test = match &endpoint {
            Some(e) => ctx
                .store
                .last_test(&e.id)
                .await
                .map_err(|e| internal("load last test", &e))?,
            None => None,
        };
        let last_delivery = match (mode, &endpoint) {
            ("pull", _) | (_, None) => reads.get(&i.did).copied(),
            (_, Some(e)) => e.last_ok_at,
        };
        let ready = match mode {
            "pull" => true,
            "wake" => endpoint.is_some() && stored.is_some_and(|s| s.wake_command.is_some()),
            _ => endpoint.is_some(),
        };
        agents.push(json!({
            "instance_id": i.id,
            "did": i.did,
            "name": i.display_name,
            "mode": mode,
            "mode_set": stored.is_some(),
            "wake": stored.map(wake_json),
            "label": stored.and_then(|s| s.label.clone()),
            "endpoint": endpoint.as_ref().map(|e| json!({
                "kind": e.kind,
                "url": e.url,
                "last_ok_at": e.last_ok_at,
                "last_error_at": e.last_error_at,
                "last_error": e.last_error,
            })),
            "ready": ready,
            "unread": unread,
            "last_delivery_at": last_delivery,
            "failures_24h": failed,
            "last_test": last_test.map(|t| json!({
                "state": t.state,
                "at": t.updated_at,
                "error": t.last_error,
            })),
        }));
    }
    Ok(Json(json!({
        "agents": agents,
        "counts": {
            "all": agents.len(),
            "push": counts["push"],
            "wake": counts["wake"],
            "pull": counts["pull"],
        },
        "failures_24h": failing,
    }))
    .into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutBody {
    mode: String,
    #[serde(default)]
    wake: Option<WakeBody>,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeBody {
    command: Option<String>,
    host: Option<String>,
    session: Option<String>,
    batch_secs: Option<i64>,
    timeout_secs: Option<i64>,
    cross_tenant: Option<bool>,
}

fn printable(value: &str, max: usize) -> bool {
    value.chars().count() <= max && !value.chars().any(char::is_control)
}

fn text(
    value: Option<String>,
    keep: Option<String>,
    max: usize,
) -> Result<Option<String>, Box<Response>> {
    match value {
        None => Ok(keep),
        Some(v) if v.trim().is_empty() => Ok(None),
        Some(v) if printable(&v, max) => Ok(Some(v.trim().to_string())),
        Some(_) => Err(bad("wake text fields must be short printable text")),
    }
}

fn merged(
    owner: &Caller,
    did: &str,
    body: PutBody,
    before: Option<DeliverySettings>,
    now: f64,
) -> Result<DeliverySettings, Box<Response>> {
    if !MODES.contains(&body.mode.as_str()) {
        return Err(bad("mode must be push, wake or pull"));
    }
    let prior = before.unwrap_or(DeliverySettings {
        did: did.to_string(),
        tenant_id: owner.tenant_id.clone(),
        mode: body.mode.clone(),
        wake_command: None,
        wake_host: None,
        wake_session: None,
        wake_batch_secs: 0,
        wake_timeout_secs: DEFAULT_TIMEOUT_SECS,
        wake_cross_tenant: false,
        label: None,
        updated_by: owner.actor(),
        updated_at: now,
    });
    let wake = body.wake;
    let (command, host, session, batch, timeout, cross) = match wake {
        Some(w) => (
            w.command,
            w.host,
            w.session,
            w.batch_secs,
            w.timeout_secs,
            w.cross_tenant,
        ),
        None => (None, None, None, None, None, None),
    };
    let command = text(command, prior.wake_command.clone(), MAX_COMMAND_CHARS)?;
    let batch = batch.unwrap_or(prior.wake_batch_secs);
    let timeout = timeout.unwrap_or(prior.wake_timeout_secs);
    if !(0..=MAX_BATCH_SECS).contains(&batch) {
        return Err(bad("batch_secs must be between 0 and 3600"));
    }
    if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&timeout) {
        return Err(bad("timeout_secs must be between 10 and 3600"));
    }
    if body.mode == "wake" && command.is_none() {
        return Err(bad("wake needs a command"));
    }
    Ok(DeliverySettings {
        did: did.to_string(),
        tenant_id: owner.tenant_id.clone(),
        mode: body.mode,
        wake_command: command,
        wake_host: text(host, prior.wake_host.clone(), MAX_LABEL_CHARS)?,
        wake_session: text(session, prior.wake_session.clone(), MAX_LABEL_CHARS)?,
        wake_batch_secs: batch,
        wake_timeout_secs: timeout,
        wake_cross_tenant: cross.unwrap_or(prior.wake_cross_tenant),
        label: text(body.label, prior.label.clone(), MAX_LABEL_CHARS)?,
        updated_by: owner.actor(),
        updated_at: now,
    })
}

pub(super) async fn put(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(instance_id): Path<String>,
    Json(body): Json<PutBody>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &auth, &keys, Access::Admin).await?;
            let agent = agent_of(&auth, &owner, &instance_id).await?;
            let before = ctx
                .store
                .get_delivery_settings(&agent.did)
                .await
                .map_err(|e| internal("load delivery settings", &e))?;
            let next = merged(&owner, &agent.did, body, before.clone(), now_secs())?;
            if next.mode == "push"
                && ctx
                    .store
                    .get_endpoint(&agent.did)
                    .await
                    .map_err(|e| internal("load endpoint", &e))?
                    .is_none()
            {
                return Err(api_error_code(
                    ApiError::Conflict,
                    "endpoint_required",
                    "push needs an endpoint: set one for this agent first",
                ));
            }
            ctx.store
                .put_delivery_settings(&next)
                .await
                .map_err(|e| internal("store delivery settings", &e))?;
            record(
                &auth,
                Event::new(
                    &owner.tenant_id,
                    "message",
                    "delivery.mode_set",
                    &owner.actor(),
                )
                .agent(&agent.did)
                .detail(json!({
                    "from": before.as_ref().map(|b| b.mode.clone()),
                    "to": next.mode,
                })),
            )
            .await;
            Ok(Json(json!({
                "did": agent.did,
                "mode": next.mode,
                "wake": wake_json(&next),
            }))
            .into_response())
        }
        .await,
    )
}

pub(super) async fn test(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(instance_id): Path<String>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &auth, &keys, Access::Admin).await?;
            let agent = agent_of(&auth, &owner, &instance_id).await?;
            let endpoint = ctx
                .store
                .get_endpoint(&agent.did)
                .await
                .map_err(|e| internal("load endpoint", &e))?;
            let Some(endpoint) = endpoint else {
                return Err(api_error_code(
                    ApiError::Conflict,
                    "nothing_to_test",
                    "this agent has no endpoint; it checks its own inbox",
                ));
            };
            if ctx.delivery.is_none() {
                return Err(api_error_code(
                    ApiError::Unprocessable,
                    "delivery_not_configured",
                    "this server has no delivery key",
                ));
            }
            let job = match ctx
                .store
                .enqueue_test(&endpoint.id, now_secs())
                .await
                .map_err(|e| internal("queue delivery test", &e))?
            {
                TestQueued::Queued(id) => id,
                TestQueued::Pending => {
                    return Err(api_error_code(
                        ApiError::Conflict,
                        "test_pending",
                        "a test delivery to this agent has not finished",
                    ));
                }
                TestQueued::TooSoon => return Err(rate_limited(TEST_INTERVAL_SECS as u64)),
            };
            ctx.wake.notify_waiters();
            Ok((StatusCode::ACCEPTED, Json(json!({ "job_id": job }))).into_response())
        }
        .await,
    )
}

pub(super) async fn contacts(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(instance_id): Path<String>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &auth, &keys, Access::Manage(Scope::MailRead)).await?;
            let agent = agent_of(&auth, &owner, &instance_id).await?;
            let (_, parties) = tenant_parties(&auth, &owner).await?;
            let known: HashMap<String, Party> =
                parties.iter().map(|p| (p.did.clone(), p.clone())).collect();
            let settings = ctx
                .store
                .list_delivery_settings(&owner.tenant_id)
                .await
                .map_err(|e| internal("list delivery settings", &e))?;
            let own = settings.iter().find(|s| s.did == agent.did);
            let flags = ctx
                .store
                .contact_wake_flags(&agent.did)
                .await
                .map_err(|e| internal("load wake flags", &e))?;
            let mail = ctx
                .store
                .contact_mail(&agent.did)
                .await
                .map_err(|e| internal("load contact mail", &e))?;
            let mut cache = PrincipalCache::default();
            let mut contacts = Vec::with_capacity(mail.len());
            for c in &mail {
                let party = party_of(&auth, &mut cache, &known, &c.contact_did).await;
                let tenant = cache
                    .principal(&auth, &c.contact_did)
                    .await
                    .map(|p| p.tenant_id);
                contacts.push(json!({
                    "did": c.contact_did,
                    "name": party.name,
                    "kind": party.kind,
                    "tenant_id": tenant,
                    "same_tenant": tenant.as_deref() == Some(owner.tenant_id.as_str()),
                    "last_message_at": c.last_at,
                    "waiting": c.waiting,
                }));
            }
            let modes: HashMap<&str, &str> = settings
                .iter()
                .map(|s| (s.did.as_str(), s.mode.as_str()))
                .collect();
            Ok(Json(json!({
                "agent": {
                    "did": agent.did,
                    "name": agent.display_name,
                    "mode": own.map_or("pull", |s| s.mode.as_str()),
                    "cross_tenant_wake": own.is_some_and(|s| s.wake_cross_tenant),
                },
                "contacts": contacts,
                "wake_flags": flags.into_iter().collect::<HashMap<_, _>>(),
                "modes": modes,
            }))
            .into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeFlag {
    wake: bool,
}

pub(super) async fn set_wake(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path((instance_id, contact_did)): Path<(String, String)>,
    Json(body): Json<WakeFlag>,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &auth, &keys, Access::Admin).await?;
            let agent = agent_of(&auth, &owner, &instance_id).await?;
            if !contact_did.starts_with("did:") || contact_did.len() > 512 {
                return Err(bad("contact must be a DID"));
            }
            ctx.store
                .set_contact_wake(
                    &owner.tenant_id,
                    &agent.did,
                    &contact_did,
                    body.wake,
                    now_secs(),
                )
                .await
                .map_err(|e| internal("store wake flag", &e))?;
            record(
                &auth,
                Event::new(
                    &owner.tenant_id,
                    "message",
                    "contact.wake_set",
                    &owner.actor(),
                )
                .agent(&agent.did)
                .subject(&contact_did)
                .detail(json!({ "wake": body.wake })),
            )
            .await;
            Ok(Json(json!({ "contact": contact_did, "wake": body.wake })).into_response())
        }
        .await,
    )
}
