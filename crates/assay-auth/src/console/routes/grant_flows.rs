//! Expiring grants, presets, the owner's "why denied" explain and the
//! expired-grant sweeper. Every grant write goes through [`write_grant`],
//! which re-times an existing tuple and audits the change.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::audit::{Event, record};
use super::grants::{tuple_json, validated_tuple};
use super::subjects::grant_object;
use super::{Access, Caller, Reply, Scope, caller, fail, flatten, internal, now_secs, zanzibar};
use crate::ctx::AuthCtx;
use crate::principal::messaging::{DenyReason, Grant as MsgGrant, MessagingDecision};
use crate::principal::{AGENT_TYPE, MESSAGE_SEND, SERVICE_CONSUMER, SERVICE_TYPE};
use crate::state::AdminApiKeys;
use crate::zanzibar::{CheckResult, Consistency, SubjectRef, Tuple, TupleFilter};

pub const MAX_GRANT_DAYS: u32 = 365;
const DAY: f64 = 86_400.0;
const SWEEP_BATCH: i64 = 1000;

/// The only subject allowed from outside the tenant: a direct, active
/// `agentid_agent` holding `message_send`. `None` when `raw` is not such a
/// foreign agent (the caller then applies the in-tenant rules).
pub async fn foreign_agent(
    ctx: &AuthCtx,
    tenant: &str,
    relation: &str,
    raw: &str,
) -> Result<Option<SubjectRef>, Box<Response>> {
    let Some(subject) = SubjectRef::parse(raw.trim()) else {
        return Ok(None);
    };
    let foreign = subject.subject_type == AGENT_TYPE
        && subject.subject_rel.is_empty()
        && crate::principal::parse_did(&subject.subject_id).is_some_and(|(t, _)| t != tenant);
    if !foreign {
        return Ok(None);
    }
    let refused = || fail(StatusCode::BAD_REQUEST, "invalid subject");
    if relation != MESSAGE_SEND {
        return Err(refused());
    }
    let active = crate::agent_identity::identity_store(ctx)?
        .get_instance_by_did(&subject.subject_id)
        .await
        .map_err(|e| internal("look up agent", e))?
        .is_some_and(|i| i.status == "active");
    if active {
        Ok(Some(subject))
    } else {
        Err(refused())
    }
}

/// `days` (1 to 365) or `permanent`. With `required`, one of them must be
/// stated; otherwise an omitted expiry is permanent.
pub fn expiry(
    days: Option<u32>,
    permanent: Option<bool>,
    required: bool,
) -> Result<Option<f64>, Box<Response>> {
    match (days, permanent.unwrap_or(false)) {
        (Some(_), true) => Err(fail(
            StatusCode::BAD_REQUEST,
            "give days or permanent, not both",
        )),
        (Some(d), false) if (1..=MAX_GRANT_DAYS).contains(&d) => {
            Ok(Some(now_secs() + f64::from(d) * DAY))
        }
        (Some(_), false) => Err(fail(StatusCode::BAD_REQUEST, "days must be 1 to 365")),
        (None, true) => Ok(None),
        (None, false) if required => Err(fail(
            StatusCode::BAD_REQUEST,
            "state days (1 to 365) or permanent: true",
        )),
        (None, false) => Ok(None),
    }
}

fn change(previous: Option<Option<f64>>, next: Option<f64>) -> &'static str {
    match (previous, next) {
        (None, _) => "created",
        (Some(p), n) if p == n => "unchanged",
        (Some(_), None) => "made_permanent",
        (Some(None), Some(_)) => "shortened",
        (Some(Some(p)), Some(n)) if n > p => "extended",
        _ => "shortened",
    }
}

/// Create or re-time a grant and audit what changed.
pub async fn write_grant(
    ctx: &AuthCtx,
    owner: &Caller,
    action: &str,
    tuple: &Tuple,
    expires_at: Option<f64>,
    preset: Option<&str>,
) -> Result<(), Box<Response>> {
    let previous = zanzibar(ctx)?
        .set_grant(tuple, expires_at)
        .await
        .map_err(|e| internal("write grant", e))?;
    let mut detail = json!({
        "object": tuple.object().render(),
        "relation": tuple.relation,
        "expires_at": expires_at,
        "change": change(previous, expires_at),
    });
    if let Some(Some(p)) = previous {
        detail["previous_expires_at"] = json!(p);
    }
    if let Some(preset) = preset {
        detail["preset"] = json!(preset);
    }
    record(
        ctx,
        Event::new(&owner.tenant_id, "grant", action, &owner.actor())
            .subject(&tuple.subject().render())
            .detail(detail),
    )
    .await;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetBody {
    /// `messaging_peer`: the two agent DIDs.
    pub a: Option<String>,
    pub b: Option<String>,
    /// `service_consumer`: the service DID and the subject.
    pub service: Option<String>,
    pub subject: Option<String>,
    pub expires_in_days: Option<u32>,
}

pub const PRESETS: [&str; 2] = ["messaging_peer", "service_consumer"];

fn need(v: &Option<String>, field: &str) -> Result<String, Box<Response>> {
    v.clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, &format!("{field} is required")))
}

/// The tuples a preset writes in this tenant, plus any it must ask another
/// tenant's owner for (`(object, subject)` of a cross-tenant side).
async fn preset_tuples(
    ctx: &AuthCtx,
    tenant: &str,
    name: &str,
    body: &PresetBody,
) -> Result<(Vec<Tuple>, Vec<(String, String)>), Box<Response>> {
    let agent = |did: &str| format!("{AGENT_TYPE}:{did}");
    match name {
        "messaging_peer" => {
            let (a, b) = (need(&body.a, "a")?, need(&body.b, "b")?);
            if a == b {
                return Err(fail(StatusCode::BAD_REQUEST, "a and b must differ"));
            }
            let mut own = Vec::new();
            let mut ask = Vec::new();
            for (object, subject) in [(&a, &b), (&b, &a)] {
                let mine = crate::principal::parse_did(object).is_some_and(|(t, _)| t == tenant);
                if mine {
                    own.push(
                        validated_tuple(ctx, tenant, &agent(object), MESSAGE_SEND, &agent(subject))
                            .await?,
                    );
                } else {
                    ask.push((agent(object), agent(subject)));
                }
            }
            if own.is_empty() {
                return Err(fail(
                    StatusCode::BAD_REQUEST,
                    "neither agent is in this tenant",
                ));
            }
            Ok((own, ask))
        }
        "service_consumer" => {
            let service = format!("{SERVICE_TYPE}:{}", need(&body.service, "service")?);
            let subject = need(&body.subject, "subject")?;
            let t = validated_tuple(ctx, tenant, &service, SERVICE_CONSUMER, &subject).await?;
            Ok((vec![t], Vec::new()))
        }
        _ => Err(fail(StatusCode::NOT_FOUND, "no such preset")),
    }
}

pub async fn apply_preset(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<PresetBody>,
) -> Response {
    flatten(preset_inner(&ctx, &keys, &headers, &name, body).await)
}

async fn preset_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    name: &str,
    body: PresetBody,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    let expires_at = expiry(body.expires_in_days, None, false)?;
    let (own, ask) = preset_tuples(ctx, &owner.tenant_id, name, &body).await?;
    // Filing is what gets refused, and refiling returns the open request, so
    // it goes first: a refused preset writes none of its own grants.
    let mut requested = Vec::new();
    for (object, subject) in ask {
        let r = super::cross_requests::file(ctx, &object, MESSAGE_SEND, &subject, None).await?;
        requested.push(json!({ "object": object, "subject": subject, "request_id": r }));
    }
    let mut written = Vec::new();
    for t in &own {
        write_grant(ctx, &owner, "authz.grant.add", t, expires_at, Some(name)).await?;
        written.push(tuple_json(t, "in"));
    }
    Ok((
        StatusCode::CREATED,
        Json(json!({ "preset": name, "grants": written, "expires_at": expires_at, "requested": requested })),
    )
        .into_response())
}

#[derive(Debug, Deserialize)]
pub struct ExplainParams {
    pub object: String,
    pub relation: String,
    pub subject: String,
}

/// Owner only: whether `subject` holds `relation` on one of the tenant's
/// objects, the tuples that grant it, and matching grants that expired. For
/// `message_send` between live principals, `decision` is the path mail takes;
/// a lock, the owner rule or an allowing Org default sets `allowed` and
/// `reason`, otherwise `reason` stays the tuple answer.
pub async fn explain(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(p): Query<ExplainParams>,
) -> Response {
    flatten(explain_inner(&ctx, &keys, &headers, p).await)
}

async fn explain_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    p: ExplainParams,
) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Owner).await?;
    let (object, _) = grant_object(ctx, &owner.tenant_id, &p.object, &p.relation, false).await?;
    let subject = SubjectRef::parse(p.subject.trim())
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "malformed subject"))?;
    let z = zanzibar(ctx)?;
    let result = z
        .check(&object, &p.relation, &subject, Consistency::Minimum)
        .await
        .map_err(|e| internal("check", e))?;
    let now = now_secs();
    let expired: Vec<Value> = z
        .list_grants(&TupleFilter {
            object_type: Some(object.object_type.clone()),
            object_id: Some(object.object_id.clone()),
            relation: Some(p.relation.clone()),
            subject_type: Some(subject.subject_type.clone()),
            subject_id: Some(subject.subject_id.clone()),
            ..TupleFilter::default()
        })
        .await
        .map_err(|e| internal("list grants", e))?
        .into_iter()
        .filter(|(t, e)| e.is_some_and(|e| e <= now) && t.subject() == subject)
        .map(|(t, e)| json!({ "tuple": tuple_json(&t, "in"), "expired_at": e }))
        .collect();
    // Mail lets a tenant's owner message every agent in the tenant without a
    // tuple; explain answers the way the send check does.
    let owner_rule = p.relation == MESSAGE_SEND
        && subject.subject_type == crate::principal::USER_TYPE
        && subject.subject_id == owner.tenant_id;
    let decision = if p.relation == MESSAGE_SEND {
        messaging_decision(ctx, &object.object_id, &subject).await?
    } else {
        None
    };
    let result = if owner_rule {
        CheckResult::Allowed {
            resolved_via: Vec::new(),
        }
    } else {
        result
    };
    let (allowed, via, reason) = match result {
        CheckResult::Allowed { .. } if owner_rule => (true, Vec::new(), "tenant_owner"),
        CheckResult::Allowed { resolved_via } => (true, resolved_via, "allowed"),
        CheckResult::DepthExceeded => (false, Vec::new(), "depth_exceeded"),
        CheckResult::CycleDetected => (false, Vec::new(), "cycle"),
        CheckResult::Denied if !expired.is_empty() => (false, Vec::new(), "expired"),
        CheckResult::Denied => (false, Vec::new(), "no_tuple"),
    };
    let (allowed, via, reason) = match decision {
        None
        | Some(MessagingDecision::Allow(MsgGrant::Tuple))
        | Some(MessagingDecision::Deny(DenyReason::NoGrant | DenyReason::OrgDefaultDeny)) => {
            (allowed, via, reason)
        }
        Some(d) => (d.grant().is_some(), Vec::new(), d.as_str()),
    };
    let via: Vec<Value> = via.iter().map(|t| tuple_json(t, "in")).collect();
    Ok(Json(json!({
        "allowed": allowed,
        "reason": reason,
        "decision": decision.map(MessagingDecision::as_str),
        "resolved_via": via,
        "expired": expired,
    }))
    .into_response())
}

/// The mail decision for a `message_send` question whose recipient and
/// sender are both live principals; `None` for a group subject or anything
/// that does not resolve.
async fn messaging_decision(
    ctx: &AuthCtx,
    recipient_did: &str,
    subject: &SubjectRef,
) -> Result<Option<MessagingDecision>, Box<Response>> {
    use crate::principal::{USER_TYPE, human_principal, resolve_did};
    let lookup = |e| internal("resolve principal", e);
    let Some(recipient) = resolve_did(ctx, recipient_did).await.map_err(lookup)? else {
        return Ok(None);
    };
    let sender = match (subject.subject_type.as_str(), subject.is_direct()) {
        (AGENT_TYPE, true) => resolve_did(ctx, &subject.subject_id).await,
        (USER_TYPE, true) => human_principal(ctx, &subject.subject_id).await,
        _ => return Ok(None),
    }
    .map_err(lookup)?;
    let Some(sender) = sender else {
        return Ok(None);
    };
    crate::principal::messaging::decide(ctx, &sender, &recipient)
        .await
        .map(Some)
        .map_err(|e| internal("messaging decision", e))
}

/// The tenant an object belongs to: an agent or service DID, or a group's
/// `tenant/slug`.
fn object_tenant(t: &Tuple) -> Option<String> {
    crate::principal::parse_did(&t.object_id)
        .map(|(tenant, _)| tenant.to_string())
        .or_else(|| {
            t.object_id
                .split_once('/')
                .map(|(tenant, _)| tenant.to_string())
        })
}

/// Delete expired grants (they already stopped counting at expiry) and
/// audit each under its object's tenant.
pub async fn sweep_expired(ctx: &AuthCtx) -> anyhow::Result<usize> {
    let Some(z) = ctx.zanzibar.as_ref() else {
        return Ok(0);
    };
    let gone = z.delete_expired(now_secs(), SWEEP_BATCH).await?;
    for t in &gone {
        let subject_tenant = crate::principal::parse_did(&t.subject_id)
            .map(|(tenant, _)| tenant.to_string())
            .or_else(|| {
                t.subject_id
                    .split_once('/')
                    .map(|(tenant, _)| tenant.to_string())
            });
        let mut tenants: Vec<String> = object_tenant(t).into_iter().collect();
        if let Some(st) = subject_tenant.filter(|st| !tenants.contains(st)) {
            tenants.push(st);
        }
        for tenant in tenants {
            record(
                ctx,
                Event::new(&tenant, "grant", "authz.grant.expired", "system")
                    .source("system")
                    .subject(&t.subject().render())
                    .detail(json!({ "object": t.object().render(), "relation": t.relation })),
            )
            .await;
        }
    }
    Ok(gone.len())
}

#[cfg(test)]
mod tests {
    use super::change;

    #[test]
    fn expiry_changes_are_named() {
        assert_eq!(change(None, Some(1.0)), "created");
        assert_eq!(change(Some(Some(1.0)), Some(2.0)), "extended");
        assert_eq!(change(Some(Some(2.0)), Some(1.0)), "shortened");
        assert_eq!(change(Some(None), Some(1.0)), "shortened");
        assert_eq!(change(Some(Some(1.0)), None), "made_permanent");
        assert_eq!(change(Some(None), None), "unchanged");
    }
}
