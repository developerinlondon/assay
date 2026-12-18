//! Delivery endpoints: `/endpoints/{did}`. A principal manages its own; a
//! tenant owner manages any principal of its tenant. Everyone else gets 404.

use axum::Json;
use axum::extract::{FromRef, FromRequestParts, Path};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use assay_auth::AuthCtx;
use assay_auth::state::AdminApiKeys;

use super::error::{ApiError, api_error, api_error_code, internal, rate_limited};
use super::flatten;
use crate::delivery::{endpoint_aad, endpoint_auth_aad, valid_credentials, valid_scheme};
use crate::ids::{new_ulid, now_secs};
use crate::outbound::sign::new_secret;
use crate::principal::{Principal, caller_principal, resolve_did};
use crate::store::{Endpoint, TEST_INTERVAL_SECS, TestQueued};
use crate::types::{AuditEntry, DeliveryCtx, MailCtx};

pub const KINDS: [&str; 2] = ["a2a", "webhook"];
pub const CE_STRUCTURED: &str = "structured";
pub const CE_BINARY: &str = "binary";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointBody {
    kind: String,
    url: String,
    /// Sent as `Authorization: <scheme> <credentials>` on every delivery,
    /// for receivers that require their own static credential.
    #[serde(default)]
    authentication: Option<Authentication>,
    /// `webhook` only: `structured` (default, `application/cloudevents+json`)
    /// or `binary` (`application/json` body, attributes in `ce-*` headers).
    #[serde(default)]
    cloudevents_mode: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Authentication {
    scheme: String,
    credentials: String,
}

/// Engine state and the request headers, for handlers that authenticate
/// the caller themselves.
pub(crate) struct Req {
    pub ctx: MailCtx,
    pub auth: AuthCtx,
    pub keys: AdminApiKeys,
    pub headers: HeaderMap,
}

impl<S> FromRequestParts<S> for Req
where
    S: Send + Sync,
    MailCtx: FromRef<S>,
    AuthCtx: FromRef<S>,
    AdminApiKeys: FromRef<S>,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self {
            ctx: MailCtx::from_ref(state),
            auth: AuthCtx::from_ref(state),
            keys: AdminApiKeys::from_ref(state),
            headers: parts.headers.clone(),
        })
    }
}

impl Req {
    pub async fn caller(&self) -> Result<Principal, Box<Response>> {
        caller_principal(&self.headers, &self.auth, &self.keys).await
    }

    /// The caller, and the principal behind `did` if the caller manages it.
    async fn managed(&self, did: &str) -> Result<(Principal, Principal), Box<Response>> {
        let caller = self.caller().await?;
        let target = managed(&self.auth, &caller, did).await?;
        Ok((caller, target))
    }
}

fn not_found() -> Box<Response> {
    api_error(ApiError::NotFound, "no such endpoint")
}

fn delivery(ctx: &MailCtx) -> Result<&DeliveryCtx, Box<Response>> {
    ctx.delivery.as_ref().ok_or_else(|| {
        Box::new(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "error": "delivery_not_configured",
                    "error_description": "this server has no delivery key; recipients pull messages",
                })),
            )
                .into_response(),
        )
    })
}

/// The principal behind `did`, if `caller` may manage its endpoint.
async fn managed(
    auth: &AuthCtx,
    caller: &Principal,
    did: &str,
) -> Result<Principal, Box<Response>> {
    let target = resolve_did(auth, did)
        .await
        .map_err(|e| internal("resolve endpoint owner", &e))?
        .ok_or_else(not_found)?;
    let own = target.did == caller.did;
    let owner = caller.is_owner() && target.tenant_id == caller.tenant_id;
    if own || owner {
        Ok(target)
    } else {
        Err(not_found())
    }
}

async fn record(ctx: &MailCtx, actor: &Principal, action: &str, did: &str) {
    let entry = AuditEntry {
        actor_did: &actor.did,
        action,
        message_id: None,
        detail: json!({ "endpoint_did": did }),
    };
    if let Err(e) = ctx.store.audit(&entry).await {
        tracing::warn!(error = %e, action, "mail: could not audit endpoint change");
    }
}

fn view(e: &Endpoint, secret: Option<&str>) -> serde_json::Value {
    let mut out = json!({
        "id": e.id,
        "did": e.did,
        "kind": e.kind,
        "url": e.url,
        "created_by": e.created_by,
        "created_at": e.created_at,
        "updated_at": e.updated_at,
        "last_ok_at": e.last_ok_at,
        "last_error_at": e.last_error_at,
        "last_error": e.last_error,
        "cloudevents_mode": e.ce_mode,
    });
    if let Some(scheme) = &e.auth_scheme {
        out["authentication"] = json!({ "scheme": scheme });
    }
    if let Some(secret) = secret {
        out["secret"] = json!(secret);
    }
    out
}

pub(super) async fn put(
    req: Req,
    Path(did): Path<String>,
    Json(body): Json<EndpointBody>,
) -> Response {
    flatten(put_inner(&req, &did, body).await)
}

async fn put_inner(req: &Req, did: &str, body: EndpointBody) -> Result<Response, Box<Response>> {
    let (caller, target) = req.managed(did).await?;
    let view = put_for(&req.ctx, &caller, &target, body).await?;
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

/// Set `target`'s endpoint as `caller`, who already passed the manage
/// check. Returns the view with the new signing secret, shown once.
pub(crate) async fn put_for(
    ctx: &MailCtx,
    caller: &Principal,
    target: &Principal,
    body: EndpointBody,
) -> Result<serde_json::Value, Box<Response>> {
    let delivery = delivery(ctx)?;
    let ce_mode = match (body.kind.as_str(), body.cloudevents_mode.as_deref()) {
        (_, None) => CE_STRUCTURED,
        ("webhook", Some(m)) if m == CE_STRUCTURED || m == CE_BINARY => m,
        _ => {
            return Err(api_error(
                ApiError::BadRequest,
                "cloudevents_mode is structured or binary, for webhook endpoints only",
            ));
        }
    }
    .to_string();
    if !KINDS.contains(&body.kind.as_str()) {
        return Err(api_error(
            ApiError::BadRequest,
            "kind must be a2a or webhook",
        ));
    }
    delivery
        .guard
        .check_static(&body.url)
        .map_err(|r| api_error_code(ApiError::Unprocessable, r.code(), &r.describe()))?;
    let auth = body.authentication;
    if auth
        .as_ref()
        .is_some_and(|a| !valid_scheme(&a.scheme) || !valid_credentials(&a.credentials))
    {
        return Err(api_error(
            ApiError::BadRequest,
            "authentication needs a token scheme and printable credentials",
        ));
    }
    let secret = new_secret();
    let now = now_secs();
    let id = new_ulid();
    let endpoint = Endpoint {
        id: id.clone(),
        did: target.did.clone(),
        tenant_id: target.tenant_id.clone(),
        kind: body.kind,
        url: body.url,
        secret_enc: delivery
            .secrets
            .seal(&endpoint_aad(&target.did, &id), &secret)
            .map_err(|e| internal("seal endpoint secret", &e))?,
        auth_scheme: auth.as_ref().map(|a| a.scheme.clone()),
        auth_enc: match &auth {
            Some(a) => Some(
                delivery
                    .secrets
                    .seal(&endpoint_auth_aad(&target.did, &id), &a.credentials)
                    .map_err(|e| internal("seal endpoint credentials", &e))?,
            ),
            None => None,
        },
        created_by: caller.did.clone(),
        created_at: now,
        updated_at: now,
        last_ok_at: None,
        last_error_at: None,
        last_error: None,
        ce_mode,
    };
    ctx.store
        .put_endpoint(&endpoint)
        .await
        .map_err(|e| internal("store endpoint", &e))?;
    record(ctx, caller, "endpoint_set", &target.did).await;
    Ok(view(&endpoint, Some(&secret)))
}

pub(super) async fn get(req: Req, Path(did): Path<String>) -> Response {
    flatten(get_inner(&req, &did).await)
}

async fn get_inner(req: &Req, did: &str) -> Result<Response, Box<Response>> {
    let (_, target) = req.managed(did).await?;
    Ok(Json(get_for(&req.ctx, &target).await?).into_response())
}

/// `target`'s endpoint with its newest delivery attempt.
pub(crate) async fn get_for(
    ctx: &MailCtx,
    target: &Principal,
) -> Result<serde_json::Value, Box<Response>> {
    let endpoint = ctx
        .store
        .get_endpoint(&target.did)
        .await
        .map_err(|e| internal("load endpoint", &e))?
        .ok_or_else(not_found)?;
    let mut out = view(&endpoint, None);
    out["last_delivery"] = ctx
        .store
        .last_job(&format!("endpoint:{}", endpoint.id))
        .await
        .map_err(|e| internal("load last delivery", &e))?
        .unwrap_or(serde_json::Value::Null);
    Ok(out)
}

pub(super) async fn delete(req: Req, Path(did): Path<String>) -> Response {
    flatten(delete_inner(&req, &did).await)
}

async fn delete_inner(req: &Req, did: &str) -> Result<Response, Box<Response>> {
    let ctx = &req.ctx;
    let (caller, target) = req.managed(did).await?;
    let gone = ctx
        .store
        .delete_endpoint(&target.did)
        .await
        .map_err(|e| internal("delete endpoint", &e))?;
    if !gone {
        return Err(not_found());
    }
    record(ctx, &caller, "endpoint_removed", &target.did).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(super) async fn rotate(req: Req, Path(did): Path<String>) -> Response {
    flatten(rotate_inner(&req, &did).await)
}

async fn rotate_inner(req: &Req, did: &str) -> Result<Response, Box<Response>> {
    let ctx = &req.ctx;
    let delivery = delivery(ctx)?;
    let (caller, target) = req.managed(did).await?;
    let endpoint = ctx
        .store
        .get_endpoint(&target.did)
        .await
        .map_err(|e| internal("load endpoint", &e))?
        .ok_or_else(not_found)?;
    let secret = new_secret();
    let sealed = delivery
        .secrets
        .seal(&endpoint_aad(&target.did, &endpoint.id), &secret)
        .map_err(|e| internal("seal endpoint secret", &e))?;
    let hit = ctx
        .store
        .rotate_endpoint_secret(&target.did, &sealed, now_secs())
        .await
        .map_err(|e| internal("rotate endpoint secret", &e))?;
    if !hit {
        return Err(not_found());
    }
    record(ctx, &caller, "endpoint_rotated", &target.did).await;
    Ok(Json(json!({ "did": target.did, "secret": secret })).into_response())
}

pub(super) async fn test(req: Req, Path(did): Path<String>) -> Response {
    flatten(test_inner(&req, &did).await)
}

async fn test_inner(req: &Req, did: &str) -> Result<Response, Box<Response>> {
    let ctx = &req.ctx;
    delivery(ctx)?;
    let (_, target) = req.managed(did).await?;
    let endpoint = ctx
        .store
        .get_endpoint(&target.did)
        .await
        .map_err(|e| internal("load endpoint", &e))?
        .ok_or_else(not_found)?;
    let job = match ctx
        .store
        .enqueue_test(&endpoint.id, now_secs())
        .await
        .map_err(|e| internal("queue endpoint test", &e))?
    {
        TestQueued::Queued(id) => id,
        TestQueued::Pending => {
            return Err(api_error_code(
                ApiError::Conflict,
                "test_pending",
                "a test delivery to this endpoint has not finished",
            ));
        }
        TestQueued::TooSoon => return Err(rate_limited(TEST_INTERVAL_SECS as u64)),
    };
    ctx.wake.notify_waiters();
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "job_id": job, "webhook_id": format!("msg_{job}") })),
    )
        .into_response())
}
