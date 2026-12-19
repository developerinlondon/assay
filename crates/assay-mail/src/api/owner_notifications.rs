//! The signed-in person's notification feed for a tenant, derived from what
//! the engine already records: failed deliveries, pending contact requests,
//! newly connected agents, key changes and mail waiting for the person.
//! Only the read mark is stored.

use std::collections::{HashMap, HashSet};

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use assay_auth::AuthCtx;
use assay_auth::console::routes::{Access, caller};
use assay_auth::console::store::AuditQuery;
use assay_auth::state::AdminApiKeys;

use super::error::{ApiError, api_error, internal};
use super::flatten;
use super::owner_common::tenant_parties;
use crate::ids::now_secs;
use crate::types::MailCtx;

const WINDOW_SECS: f64 = 14.0 * 86_400.0;
const KEY_EVENTS: [&str; 3] = ["key.rotated", "key.reenrolled", "key.replaced_by_owner"];

#[derive(Debug, Default, Deserialize)]
pub struct Params {
    filter: Option<String>,
}

struct Item {
    id: String,
    kind: &'static str,
    title: String,
    body: String,
    at: f64,
    needs_action: bool,
    actions: Vec<Value>,
    subject: Value,
}

fn action(label: &str, href: Option<&str>, kind: Option<&str>, primary: bool) -> Value {
    json!({ "label": label, "href": href, "action": kind, "primary": primary })
}

fn agent_href(instance_id: &str) -> String {
    format!("/agent?id={instance_id}")
}

pub(super) async fn list(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Query(params): Query<Params>,
) -> Response {
    flatten(list_inner(&ctx, &auth, &keys, &headers, params).await)
}

async fn list_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    params: Params,
) -> Result<Response, Box<Response>> {
    let filter = params.filter.as_deref().unwrap_or("all");
    if !["all", "unread", "needs_action"].contains(&filter) {
        return Err(api_error(ApiError::BadRequest, "unknown filter"));
    }
    let owner = caller(headers, auth, keys, Access::Member).await?;
    let now = now_secs();
    let since = now - WINDOW_SECS;
    let (instances, parties) = tenant_parties(auth, &owner).await?;
    let by_did: HashMap<&str, &assay_auth::store::AgentInstance> =
        instances.iter().map(|i| (i.did.as_str(), i)).collect();
    let name_of = |did: &str| {
        by_did
            .get(did)
            .map_or_else(|| did.to_string(), |i| i.display_name.clone())
    };
    let mut items: Vec<Item> = Vec::new();

    let mut seen: HashSet<String> = HashSet::new();
    for f in ctx
        .store
        .failed_deliveries(&owner.tenant_id, since)
        .await
        .map_err(|e| internal("load failed deliveries", &e))?
    {
        if !seen.insert(f.did.clone()) {
            continue;
        }
        let instance = by_did.get(f.did.as_str());
        let why = match (f.last_status, &f.last_error) {
            (Some(code), _) => format!("HTTP {code}"),
            (None, Some(e)) => e.clone(),
            _ => "no answer".to_string(),
        };
        let outcome = if f.state == "dead" {
            "Mail is stored and will not be retried."
        } else {
            "Mail is stored and still retrying."
        };
        items.push(Item {
            id: format!("delivery_failed:{}", f.job_id),
            kind: "delivery_failed",
            title: format!("Delivery failed: {}", name_of(&f.did)),
            body: format!(
                "Delivery to the endpoint failed {} time{} ({why}). {outcome}",
                f.attempts,
                if f.attempts == 1 { "" } else { "s" }
            ),
            at: f.updated_at,
            needs_action: true,
            actions: vec![
                action("Open delivery settings", Some("/delivery"), None, false),
                action("Test delivery", None, Some("test_delivery"), false),
            ],
            subject: json!({ "instance_id": instance.map(|i| i.id.clone()), "did": f.did }),
        });
    }

    if let Some(console) = auth.console.as_ref() {
        for r in console
            .list_grant_requests(&owner.tenant_id, Some("pending"))
            .await
            .map_err(|e| internal("load grant requests", &e))?
            .into_iter()
            .filter(|r| r.relation == crate::principal::GRANT_RELATION)
        {
            items.push(Item {
                id: format!("contact_request:{}", r.id),
                kind: "contact_request",
                title: format!("Contact request from {}", r.requested_by),
                body: format!(
                    "{} asks to message {}. Their mail waits until you approve.",
                    r.subject, r.object
                ),
                at: r.created_at,
                needs_action: true,
                actions: vec![
                    action("Review request", Some("/contacts"), None, true),
                    action("Decline", None, Some("decline_request"), false),
                ],
                subject: json!({ "request_id": r.id }),
            });
        }
        let query = AuditQuery {
            kind: Some("key".into()),
            since: Some(since),
            limit: 50,
            ..AuditQuery::default()
        };
        for e in console
            .list_audit(&owner.tenant_id, &query)
            .await
            .map_err(|e| internal("load key events", &e))?
            .into_iter()
            .filter(|e| KEY_EVENTS.contains(&e.action.as_str()))
        {
            let did = e.agent_did.clone().unwrap_or_default();
            items.push(Item {
                id: format!("key_rotated:{}", e.id),
                kind: "key_rotated",
                title: format!("Key rotated: {}", name_of(&did)),
                body: format!(
                    "{}'s signing key changed ({}). Mail signed with the old key before the change still verifies.",
                    name_of(&did),
                    e.action
                ),
                at: e.created_at,
                needs_action: false,
                actions: vec![],
                subject: json!({ "did": did }),
            });
        }
    }

    for i in instances.iter().filter(|i| i.created_at > since) {
        let mode = ctx
            .store
            .get_delivery_settings(&i.did)
            .await
            .map_err(|e| internal("load delivery settings", &e))?
            .map_or("pull".to_string(), |s| s.mode);
        items.push(Item {
            id: format!("agent_connected:{}", i.id),
            kind: "agent_connected",
            title: format!("Agent connected: {}", i.display_name),
            body: format!(
                "{} signed in and was stamped as an instance. Delivery mode: {}.",
                i.display_name,
                mode.to_uppercase_first()
            ),
            at: i.created_at,
            needs_action: false,
            actions: vec![action(
                "Open in Agents",
                Some(&agent_href(&i.id)),
                None,
                false,
            )],
            subject: json!({ "instance_id": i.id }),
        });
    }

    if let Some(person) = parties.iter().find(|p| p.kind == "human") {
        let unread = ctx
            .store
            .unread_count(&person.did, now)
            .await
            .map_err(|e| internal("count unread", &e))?;
        if unread > 0 {
            items.push(Item {
                id: "mail_waiting".to_string(),
                kind: "mail_waiting",
                title: format!("Mail waiting for {}", person.name),
                body: format!(
                    "{unread} message{} addressed to you {} unread.",
                    if unread == 1 { "" } else { "s" },
                    if unread == 1 { "is" } else { "are" }
                ),
                at: now,
                needs_action: false,
                actions: vec![action("Open inbox", Some("/inbox"), None, false)],
                subject: json!({}),
            });
        }
    }

    let read_before = ctx
        .store
        .notifications_read_before(&owner.tenant_id, &owner.user_id)
        .await
        .map_err(|e| internal("load read mark", &e))?;
    items.sort_by(|a, b| b.at.total_cmp(&a.at));
    let unread_total = items.iter().filter(|i| i.at > read_before).count();
    let action_total = items.iter().filter(|i| i.needs_action).count();
    let total = items.len();
    let shown: Vec<Value> = items
        .into_iter()
        .filter(|i| match filter {
            "unread" => i.at > read_before,
            "needs_action" => i.needs_action,
            _ => true,
        })
        .map(|i| {
            json!({
                "id": i.id,
                "kind": i.kind,
                "title": i.title,
                "body": i.body,
                "created_at": i.at,
                "unread": i.at > read_before,
                "needs_action": i.needs_action,
                "actions": i.actions,
                "subject": i.subject,
            })
        })
        .collect();
    Ok(Json(json!({
        "notifications": shown,
        "counts": { "all": total, "unread": unread_total, "needs_action": action_total },
    }))
    .into_response())
}

pub(super) async fn mark_read(
    State(ctx): State<MailCtx>,
    State(auth): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &auth, &keys, Access::Member).await?;
            ctx.store
                .mark_notifications_read(&owner.tenant_id, &owner.user_id, now_secs())
                .await
                .map_err(|e| internal("store read mark", &e))?;
            Ok(Json(json!({ "ok": true })).into_response())
        }
        .await,
    )
}

trait UpperFirst {
    fn to_uppercase_first(&self) -> String;
}

impl UpperFirst for str {
    fn to_uppercase_first(&self) -> String {
        let mut chars = self.chars();
        chars
            .next()
            .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
            .unwrap_or_default()
    }
}
