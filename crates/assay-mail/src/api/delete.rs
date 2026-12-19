//! `DELETE /messages/{id}` and `DELETE /threads/{id}`: delete one side of
//! a conversation. The caller's own mailbox by default; an owner or admin
//! names an agent's mailbox with `?mailbox=<did>`. The other party's copy is
//! untouched; the purge clears a message once both sides deleted it.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use assay_auth::AuthCtx;
use assay_auth::console::routes::audit::{Event, record};
use assay_auth::console::routes::{Access, caller};
use assay_auth::state::AdminApiKeys;

use super::error::{ApiError, api_error, internal};
use super::flatten;
use crate::ids::{is_ulid, now_secs};
use crate::principal::caller_principal;
use crate::store::DeleteScope;
use crate::types::{DELETED_BY_ADMIN, DELETED_BY_AGENT, MailCtx};

#[derive(Debug, Default, Deserialize)]
pub struct DeleteQuery {
    pub mailbox: Option<String>,
}

struct Mailbox {
    did: String,
    tenant_id: String,
    by: &'static str,
    actor: String,
}

/// The agent itself, or an owner or admin of the agent's tenant. A mailbox
/// outside the admin's tenant is 404, as if it did not exist.
async fn mailbox(
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    named: Option<String>,
) -> Result<Mailbox, Box<Response>> {
    let Some(did) = named else {
        let caller = caller_principal(headers, auth, keys).await?;
        return Ok(Mailbox {
            actor: caller.did.clone(),
            did: caller.did,
            tenant_id: caller.tenant_id,
            by: DELETED_BY_AGENT,
        });
    };
    let admin = caller(headers, auth, keys, Access::Admin).await?;
    let identity = assay_auth::agent_identity::identity_store(auth)?;
    identity
        .get_instance_by_did(&did)
        .await
        .map_err(|e| internal("look up mailbox", &e))?
        .filter(|i| i.tenant_id == admin.tenant_id)
        .ok_or_else(|| api_error(ApiError::NotFound, "mailbox not found"))?;
    Ok(Mailbox {
        did,
        tenant_id: admin.tenant_id.clone(),
        by: DELETED_BY_ADMIN,
        actor: admin.actor(),
    })
}

async fn delete_inner(
    ctx: &MailCtx,
    auth: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    scope: DeleteScope<'_>,
    query: DeleteQuery,
) -> Result<Response, Box<Response>> {
    let (id, what) = match scope {
        DeleteScope::Message(id) => (id, "message"),
        DeleteScope::Thread(id) => (id, "thread"),
    };
    let not_found = || api_error(ApiError::NotFound, &format!("{what} not found"));
    if !is_ulid(id) {
        return Err(not_found());
    }
    let mb = mailbox(auth, keys, headers, query.mailbox).await?;
    let n = ctx
        .store
        .delete_messages(scope, &mb.did, mb.by, now_secs())
        .await
        .map_err(|e| internal("delete messages", &e))?;
    if n == 0 {
        return Err(not_found());
    }
    record(
        auth,
        Event::new(
            &mb.tenant_id,
            "message",
            &format!("{what}.deleted"),
            &mb.actor,
        )
        .agent(&mb.did)
        .subject(id)
        .detail(json!({ "count": n, "by": mb.by })),
    )
    .await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

type Deps = (State<MailCtx>, State<AuthCtx>, State<AdminApiKeys>);

pub(super) async fn message(
    (State(ctx), State(auth), State(keys)): Deps,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> Response {
    flatten(delete_inner(&ctx, &auth, &keys, &headers, DeleteScope::Message(&id), q).await)
}

pub(super) async fn thread(
    (State(ctx), State(auth), State(keys)): Deps,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> Response {
    flatten(delete_inner(&ctx, &auth, &keys, &headers, DeleteScope::Thread(&id), q).await)
}

/// Drops a removed agent's or purged account's mail data when the auth
/// module removes it.
pub struct RemovalHook(pub std::sync::Arc<dyn crate::store::MailStore>);

/// Register [`RemovalHook`] on `auth`; the engine and the operator CLI
/// both call this so a removal drops mail data wherever it runs.
pub fn register_removal_hook(
    auth: &assay_auth::AuthCtx,
    store: std::sync::Arc<dyn crate::store::MailStore>,
) {
    auth.data_hooks
        .register(std::sync::Arc::new(RemovalHook(store)));
}

#[async_trait::async_trait]
impl assay_auth::ctx::DataHook for RemovalHook {
    async fn agent_removed(&self, _tenant_id: &str, did: &str) -> anyhow::Result<()> {
        self.0.agent_removed(did, now_secs()).await
    }

    async fn account_purged(&self, _user_id: &str, did: &str) -> anyhow::Result<()> {
        self.0.agent_removed(did, now_secs()).await
    }
}
