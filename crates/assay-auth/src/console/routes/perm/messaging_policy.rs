//! An Org's agent messaging policy: the default for agent-to-agent messages
//! inside the Org, and explicit locks on an agent or a group. A lock is an
//! `agentid_org:<tenant>` tuple; enforcement is
//! [`crate::principal::messaging::decide`].

use std::collections::BTreeMap;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::console::routes::audit::{Event, record};
use crate::console::routes::subjects::{
    all_tuples, live_subject, object_filter, subject_in_tenant,
};
use crate::console::routes::{
    Access, Owner, Reply, Scope, console_store, fail, flatten, internal, now_secs, owner, zanzibar,
};
use crate::ctx::AuthCtx;
use crate::principal::messaging::{LOCK_INBOUND, LOCK_OUTBOUND, ORG_TYPE, OrgDefault, org_default};
use crate::principal::{AGENT_TYPE, GROUP_TYPE};
use crate::state::AdminApiKeys;
use crate::zanzibar::{ObjectRef, SubjectRef, Tuple, ZanzibarStore};

#[derive(Debug, Deserialize)]
pub struct DefaultBody {
    pub agent_messaging_default: String,
}

#[derive(Debug, Deserialize)]
pub struct LockBody {
    pub subject: String,
    pub outbound: bool,
    pub inbound: bool,
}

fn org(tenant: &str) -> ObjectRef {
    ObjectRef::new(ORG_TYPE, tenant)
}

/// Subject to `(outbound, inbound)`, for every lock the Org holds.
async fn locks(
    z: &dyn ZanzibarStore,
    tenant: &str,
) -> Result<BTreeMap<String, (bool, bool)>, Box<Response>> {
    let mut out: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    for t in all_tuples(z, object_filter(&org(tenant), None)).await? {
        let entry = out.entry(t.subject().render()).or_default();
        match t.relation.as_str() {
            LOCK_OUTBOUND => entry.0 = true,
            LOCK_INBOUND => entry.1 = true,
            _ => {}
        }
    }
    out.retain(|_, (o, i)| *o || *i);
    Ok(out)
}

fn lock_json(subject: &str, (outbound, inbound): (bool, bool)) -> Value {
    json!({ "subject": subject, "outbound": outbound, "inbound": inbound })
}

/// The Org default and every lock it holds.
pub async fn get(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Read(Scope::GrantsRead)).await?;
            get_as(&ctx, &owner).await
        }
        .await,
    )
}

/// The Org default and its locks, as `owner` sees them.
pub async fn get_as(ctx: &AuthCtx, owner: &Owner) -> Reply {
    let current = org_default(ctx, &owner.tenant_id)
        .await
        .map_err(|e| internal("read messaging default", e))?;
    let z = zanzibar(ctx)?;
    let locks: Vec<Value> = locks(z.as_ref(), &owner.tenant_id)
        .await?
        .into_iter()
        .map(|(s, l)| lock_json(&s, l))
        .collect();
    Ok(Json(json!({
        "agent_messaging_default": current.as_str(),
        "locks": locks,
    }))
    .into_response())
}

pub async fn put_default(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<DefaultBody>,
) -> Response {
    flatten(
        async {
            let owner = owner(&headers, &ctx, &keys, Access::Manage(Scope::GrantsWrite)).await?;
            put_default_as(&ctx, &owner, body).await
        }
        .await,
    )
}

/// Set the Org default as `owner`.
pub async fn put_default_as(ctx: &AuthCtx, owner: &Owner, body: DefaultBody) -> Reply {
    let new = OrgDefault::parse(body.agent_messaging_default.trim()).ok_or_else(|| {
        fail(
            StatusCode::BAD_REQUEST,
            "agent_messaging_default must be allow or deny",
        )
    })?;
    let old = org_default(ctx, &owner.tenant_id)
        .await
        .map_err(|e| internal("read messaging default", e))?;
    console_store(ctx)?
        .put_messaging_default(&owner.tenant_id, Some(new.as_str()), now_secs())
        .await
        .map_err(|e| internal("write messaging default", e))?;
    record(
        ctx,
        Event::new(
            &owner.tenant_id,
            "messaging",
            "authz.messaging.default",
            &owner.actor(),
        )
        .subject(&org(&owner.tenant_id).render())
        .detail(json!({ "old": old.as_str(), "new": new.as_str() })),
    )
    .await;
    Ok(Json(json!({ "agent_messaging_default": new.as_str() })).into_response())
}

/// A lock names an agent or a group of the caller's Org. Setting one needs
/// a live subject; clearing one only needs it to be the Org's, so a lock on
/// a since-revoked agent can still be removed.
async fn lock_subject(
    ctx: &AuthCtx,
    tenant: &str,
    body: &LockBody,
) -> Result<SubjectRef, Box<Response>> {
    let bad = || {
        fail(
            StatusCode::BAD_REQUEST,
            "subject must be an agent of your Org (agentid_agent:<did>) or one of your groups (agentid_group:<tenant>/<slug>#member)",
        )
    };
    let subject = if body.outbound || body.inbound {
        live_subject(ctx, tenant, &body.subject).await?
    } else {
        SubjectRef::parse(body.subject.trim())
            .filter(|s| subject_in_tenant(s, tenant))
            .ok_or_else(bad)?
    };
    match subject.subject_type.as_str() {
        AGENT_TYPE | GROUP_TYPE => Ok(subject),
        _ => Err(bad()),
    }
}

pub async fn put_lock(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<LockBody>,
) -> Response {
    flatten(put_lock_inner(&ctx, &keys, &headers, body).await)
}

async fn put_lock_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    body: LockBody,
) -> Reply {
    let owner = owner(headers, ctx, keys, Access::Manage(Scope::GrantsWrite)).await?;
    put_lock_as(ctx, &owner, body).await
}

/// Set or clear the locks on `body.subject` as `owner`.
pub async fn put_lock_as(ctx: &AuthCtx, owner: &Owner, body: LockBody) -> Reply {
    let subject = lock_subject(ctx, &owner.tenant_id, &body).await?;
    let z = zanzibar(ctx)?;
    let rendered = subject.render();
    let old = locks(z.as_ref(), &owner.tenant_id)
        .await?
        .get(&rendered)
        .copied()
        .unwrap_or_default();
    let new = (body.outbound, body.inbound);
    for (relation, was, want) in [(LOCK_OUTBOUND, old.0, new.0), (LOCK_INBOUND, old.1, new.1)] {
        let t = Tuple::direct(org(&owner.tenant_id), relation, subject.clone());
        if want && !was {
            z.write_tuple(&t)
                .await
                .map_err(|e| internal("write messaging lock", e))?;
        } else if was && !want {
            z.delete_tuple(&t)
                .await
                .map_err(|e| internal("delete messaging lock", e))?;
        }
    }
    if old != new {
        record(
            ctx,
            Event::new(
                &owner.tenant_id,
                "messaging",
                "authz.messaging.lock",
                &owner.actor(),
            )
            .subject(&rendered)
            .detail(json!({
                "old": { "outbound": old.0, "inbound": old.1 },
                "new": { "outbound": new.0, "inbound": new.1 },
            })),
        )
        .await;
    }
    Ok(Json(lock_json(&rendered, new)).into_response())
}

/// Lock tuples go with the Org when it is purged.
pub(crate) async fn purge(ctx: &AuthCtx, tenant: &str) -> Result<(), Box<Response>> {
    let z = zanzibar(ctx)?;
    for t in all_tuples(z.as_ref(), object_filter(&org(tenant), None)).await? {
        z.delete_tuple(&t)
            .await
            .map_err(|e| internal("delete messaging lock", e))?;
    }
    console_store(ctx)?
        .put_messaging_default(tenant, None, now_secs())
        .await
        .map_err(|e| internal("clear messaging default", e))?;
    Ok(())
}
