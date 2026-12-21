//! Engine-contract service bindings (EC3) and the role check (EC1):
//! generic (Org, service DID) bindings in `auth.org_service_bindings`,
//! plus `POST /orgs/{id}/role/check` answering a subject's role and the
//! Org revision fingerprint. Domain permissions built on the role
//! belong to the calling service, never here.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::owner::is_agent_shaped_did;
use super::super::{
    Access, Caller, Reply, caller, console_store, fail, flatten, internal, new_id, now_secs,
};
use crate::agent_lifecycle::{BearerIdentity, bearer_identity};
use crate::console::store::ConsoleStore;
use crate::console::tenancy::{Role, effective_role};
use crate::console::tenancy_store::ServiceBinding;
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

type Fallible<T> = Result<T, Box<Response>>;

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub service_did: String,
    #[serde(default)]
    pub external_ref: String,
}

#[derive(Debug, Deserialize)]
pub struct RoleCheckBody {
    pub subject_did: String,
}

fn binding_json(b: &ServiceBinding) -> Value {
    json!({
        "id": b.id,
        "org": b.tenant_id,
        "service_did": b.service_did,
        "external_ref": b.external_ref,
        "created_at": b.created_at,
    })
}

/// The caller, checked against Org `org`: 404 when it holds no role
/// there or the Org is gone, 403 below Admin when `admin` is set.
async fn caller_in_org(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    org: &str,
    admin: bool,
) -> Fallible<(Caller, Arc<dyn ConsoleStore>)> {
    let store = console_store(ctx)?;
    if crate::console::tenancy::is_deleted(store.as_ref(), org)
        .await
        .map_err(|e| internal("tenant state", e))?
    {
        return Err(fail(StatusCode::NOT_FOUND, "no such Org"));
    }
    let me = caller(headers, ctx, keys, Access::Member).await?;
    let role = effective_role(store.as_ref(), org, &me.user_id)
        .await
        .map_err(|e| internal("read role", e))?;
    match role {
        None => Err(fail(StatusCode::NOT_FOUND, "no such Org")),
        Some(r) if admin && r < Role::Admin => {
            Err(fail(StatusCode::FORBIDDEN, "Org Admin required"))
        }
        Some(_) => Ok((me, store)),
    }
}

pub async fn create(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Json(body): Json<CreateBody>,
) -> Response {
    flatten(create_inner(&ctx, &keys, &headers, org, body).await)
}

async fn create_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    org: String,
    body: CreateBody,
) -> Reply {
    let (_me, store) = caller_in_org(ctx, keys, headers, &org, true).await?;
    if !is_agent_shaped_did(&body.service_did) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "service_did must be an agent DID",
        ));
    }
    if body.external_ref.chars().count() > 256 {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "external_ref must be at most 256 characters",
        ));
    }
    let binding = ServiceBinding {
        id: new_id("bind"),
        tenant_id: org,
        service_did: body.service_did,
        external_ref: body.external_ref,
        created_at: now_secs(),
    };
    if !store
        .create_service_binding(&binding)
        .await
        .map_err(|e| internal("create binding", e))?
    {
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({ "error": "org_already_bound" })),
        )
            .into_response());
    }
    Ok((StatusCode::CREATED, Json(binding_json(&binding))).into_response())
}

pub async fn list(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path(org): Path<String>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    flatten(
        list_inner(
            &ctx,
            &keys,
            &headers,
            org,
            query.get("service_did").map(String::as_str),
        )
        .await,
    )
}

async fn list_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    org: String,
    service_did: Option<&str>,
) -> Reply {
    let (_me, store) = caller_in_org(ctx, keys, headers, &org, false).await?;
    let bindings = store
        .list_service_bindings(&org, service_did)
        .await
        .map_err(|e| internal("list bindings", e))?;
    Ok(Json(json!({
        "bindings": bindings.iter().map(binding_json).collect::<Vec<_>>(),
    }))
    .into_response())
}

pub async fn remove(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Path((org, binding_id)): Path<(String, String)>,
) -> Response {
    flatten(remove_inner(&ctx, &keys, &headers, org, binding_id).await)
}

async fn remove_inner(
    ctx: &AuthCtx,
    keys: &AdminApiKeys,
    headers: &HeaderMap,
    org: String,
    binding_id: String,
) -> Reply {
    let (_me, store) = caller_in_org(ctx, keys, headers, &org, true).await?;
    if !store
        .delete_service_binding(&org, &binding_id)
        .await
        .map_err(|e| internal("delete binding", e))?
    {
        return Err(fail(StatusCode::NOT_FOUND, "no such binding"));
    }
    Ok(Json(json!({ "deleted": true })).into_response())
}

/// `GET /services/{service_did}/org-binding`: which Org a service is
/// bound to, for the service's own server-side lookup. The binding is
/// a public fact (the service's DID document is public too), so this
/// route carries no caller check beyond the routes-table guard.
pub async fn for_service(State(ctx): State<AuthCtx>, Path(service_did): Path<String>) -> Response {
    flatten(
        async {
            let store = console_store(&ctx)?;
            let binding = store
                .org_for_service(&service_did)
                .await
                .map_err(|e| internal("read binding", e))?;
            match binding {
                Some(b) => Ok(Json(binding_json(&b)).into_response()),
                None => Err(fail(
                    StatusCode::NOT_FOUND,
                    "service is not bound to an Org",
                )),
            }
        }
        .await,
    )
}

/// The user id segment of a human DID `did:web:<domain>:<user-id>:<slug>`.
fn subject_user_id(did: &str) -> Option<String> {
    let mut parts = did.split(':');
    if parts.next()? != "did" || parts.next()? != "web" {
        return None;
    }
    let _domain = parts.next()?;
    let user_id = parts.next()?;
    if parts.next().is_none() || parts.next().is_some() || !user_id.starts_with("usr_") {
        return None;
    }
    Some(user_id.to_string())
}

/// `POST /orgs/{id}/role/check`: the subject's role in the Org and the
/// Org revision fingerprint a service can cache against. Callers are
/// services acting server-side: only an agent bearer authenticates, so
/// a browser session probing other subjects' roles gets 403.
pub async fn role_check(
    State(ctx): State<AuthCtx>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Json(body): Json<RoleCheckBody>,
) -> Response {
    flatten(role_check_inner(&ctx, &headers, org, body).await)
}

async fn role_check_inner(
    ctx: &AuthCtx,
    headers: &HeaderMap,
    org: String,
    body: RoleCheckBody,
) -> Reply {
    let authed = matches!(
        bearer_identity(ctx, headers).await,
        Some(Ok(BearerIdentity::Agent(_)))
    );
    if !authed {
        return Err(fail(StatusCode::FORBIDDEN, "service credential required"));
    }
    let Some(user_id) = subject_user_id(&body.subject_did) else {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "subject_did must be a human DID",
        ));
    };
    let store = console_store(ctx)?;
    let role = effective_role(store.as_ref(), &org, &user_id)
        .await
        .map_err(|e| internal("read role", e))?;
    let rev = store
        .tenant_rev(&org)
        .await
        .map_err(|e| internal("read rev", e))?;
    Ok(Json(json!({
        "org": org,
        "role": role.map(Role::as_str),
        "rev": rev,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::subject_user_id;

    #[test]
    fn subject_user_id_reads_the_user_segment() {
        assert_eq!(
            subject_user_id("did:web:identity.example.test:usr_abc123:nayeem").as_deref(),
            Some("usr_abc123")
        );
        assert_eq!(
            subject_user_id("did:web:identity.example.test:org_x:peg"),
            None
        );
        assert_eq!(
            subject_user_id("did:web:identity.example.test:usr_abc"),
            None
        );
        assert_eq!(subject_user_id("usr_abc123"), None);
        assert_eq!(subject_user_id("did:key:z6Mk"), None);
    }
}
