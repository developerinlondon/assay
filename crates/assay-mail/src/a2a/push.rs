//! Push-notification config methods. Only a task's sender may manage its
//! configs; token and credentials are sealed at rest and never returned.

use serde_json::{Value, json};

use super::rpc::RpcError;
use super::{Call, methods};
use crate::delivery::{push_aad, valid_credentials, valid_scheme};
use crate::ids::{new_ulid, now_secs};
use crate::outbound::sign::new_secret;
use crate::store::PushConfig;

const MAX_TOKEN_CHARS: usize = 4096;

pub(super) struct Pending {
    url: String,
    token: Option<String>,
    scheme: Option<String>,
    credentials: Option<String>,
}

fn not_supported() -> RpcError {
    RpcError {
        code: -32003,
        message: "push notifications are not configured on this server".into(),
        reason: "PUSH_NOTIFICATION_NOT_SUPPORTED",
        metadata: json!({}),
    }
}

fn opt_str(v: &Value, key: &str) -> Result<Option<String>, RpcError> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.chars().count() <= MAX_TOKEN_CHARS => Ok(Some(s.clone())),
        Some(_) => Err(RpcError::invalid_params(format!(
            "{key} must be a string of at most {MAX_TOKEN_CHARS} characters"
        ))),
    }
}

/// Validate a config before anything is stored: shape and the static URL guard.
pub(super) fn prepare(call: &Call<'_>, v: &Value) -> Result<Pending, RpcError> {
    let delivery = call.ctx.delivery.as_ref().ok_or_else(not_supported)?;
    let url = opt_str(v, "url")?.ok_or_else(|| RpcError::invalid_params("url is required"))?;
    delivery.guard.check_static(&url).map_err(|r| {
        RpcError::invalid_params(r.describe()).with_metadata(json!({ "refusal": r.code() }))
    })?;
    let auth = v.get("authentication").filter(|a| a.is_object());
    let scheme = match auth {
        Some(a) => opt_str(a, "scheme")?,
        None => None,
    };
    if scheme.as_deref().is_some_and(|s| !valid_scheme(s)) {
        return Err(RpcError::invalid_params(
            "authentication.scheme must be a token",
        ));
    }
    let token = opt_str(v, "token")?;
    let credentials = match auth {
        Some(a) => opt_str(a, "credentials")?,
        None => None,
    };
    if [&token, &credentials]
        .into_iter()
        .flatten()
        .any(|v| !valid_credentials(v))
    {
        return Err(RpcError::invalid_params(
            "token and credentials must be printable ASCII",
        ));
    }
    Ok(Pending {
        url,
        token,
        credentials,
        scheme,
    })
}

pub(super) async fn register(
    call: &Call<'_>,
    task_id: &str,
    p: Pending,
) -> Result<Value, RpcError> {
    let delivery = call.ctx.delivery.as_ref().ok_or_else(not_supported)?;
    let id = new_ulid();
    let aad = push_aad(&id);
    let secret = new_secret();
    let seal = |v: &str| {
        delivery.secrets.seal(&aad, v).map_err(|e| {
            tracing::error!(error = %e, "a2a: seal push secret");
            RpcError::internal()
        })
    };
    let config = PushConfig {
        id: id.clone(),
        task_id: task_id.to_string(),
        owner_did: call.caller.did.clone(),
        url: p.url,
        token_enc: p.token.as_deref().map(seal).transpose()?,
        auth_scheme: p.scheme,
        auth_enc: p.credentials.as_deref().map(seal).transpose()?,
        secret_enc: seal(&secret)?,
        created_at: now_secs(),
    };
    let stored = call
        .ctx
        .store
        .create_push_config(&config)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "a2a: store push config");
            RpcError::internal()
        })?;
    if !stored {
        return Err(RpcError::refused(
            "PUSH_CONFIG_LIMIT",
            "a task holds at most 4 push configs",
        ));
    }
    let mut out = render(&config);
    out["webhookSecret"] = json!(secret);
    Ok(out)
}

fn render(c: &PushConfig) -> Value {
    let mut out = json!({ "id": c.id, "taskId": c.task_id, "url": c.url });
    if let Some(scheme) = &c.auth_scheme {
        out["authentication"] = json!({ "scheme": scheme });
    }
    out
}

/// The task, if the caller sent it.
async fn owned_task(call: &Call<'_>, params: &Value) -> Result<String, RpcError> {
    let task_id = params
        .get("taskId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("taskId is required"))?;
    let task = methods::visible_task(call, task_id).await?;
    if task.sender_did != call.caller.did {
        return Err(RpcError::task_not_found());
    }
    Ok(task.id)
}

fn config_id(params: &Value) -> Result<&str, RpcError> {
    params
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("id is required"))
}

fn store_err(e: anyhow::Error) -> RpcError {
    tracing::error!(error = %e, "a2a: push config store");
    RpcError::internal()
}

pub(super) async fn create(call: &Call<'_>, params: &Value) -> Result<Value, RpcError> {
    let pending = prepare(call, params)?;
    let task_id = owned_task(call, params).await?;
    register(call, &task_id, pending).await
}

pub(super) async fn get(call: &Call<'_>, params: &Value) -> Result<Value, RpcError> {
    call.ctx.delivery.as_ref().ok_or_else(not_supported)?;
    let task_id = owned_task(call, params).await?;
    let config = call
        .ctx
        .store
        .get_push_config(&task_id, config_id(params)?)
        .await
        .map_err(store_err)?
        .ok_or_else(RpcError::task_not_found)?;
    Ok(render(&config))
}

pub(super) async fn list(call: &Call<'_>, params: &Value) -> Result<Value, RpcError> {
    call.ctx.delivery.as_ref().ok_or_else(not_supported)?;
    let task_id = owned_task(call, params).await?;
    let configs = call
        .ctx
        .store
        .list_push_configs(&task_id)
        .await
        .map_err(store_err)?;
    Ok(json!({
        "configs": configs.iter().map(render).collect::<Vec<_>>(),
        "nextPageToken": "",
    }))
}

pub(super) async fn delete(call: &Call<'_>, params: &Value) -> Result<Value, RpcError> {
    call.ctx.delivery.as_ref().ok_or_else(not_supported)?;
    let task_id = owned_task(call, params).await?;
    let gone = call
        .ctx
        .store
        .delete_push_config(&task_id, config_id(params)?)
        .await
        .map_err(store_err)?;
    if gone {
        Ok(json!({}))
    } else {
        Err(RpcError::task_not_found())
    }
}
