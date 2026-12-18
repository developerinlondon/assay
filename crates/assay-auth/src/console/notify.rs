//! Email notifications for members who opted in, per event, through the
//! engine's SMTP relay (the one password recovery uses).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;

use crate::ctx::AuthCtx;

#[async_trait::async_trait]
pub trait Notifier: Send + Sync + 'static {
    async fn send(&self, recipient: &str, subject: &str, body: &str) -> anyhow::Result<()>;
}

/// `access_denied` can fire on every refused call; one email per tenant
/// per hour is enough to send someone to the audit page.
const THROTTLED: [(&str, f64); 1] = [("access_denied", 3600.0)];

fn throttled(tenant: &str, event: &str, now: f64) -> bool {
    let Some((_, window)) = THROTTLED.iter().find(|(e, _)| *e == event) else {
        return false;
    };
    static LAST: OnceLock<Mutex<HashMap<(String, String), f64>>> = OnceLock::new();
    let mut last = LAST
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let key = (tenant.to_string(), event.to_string());
    if last.get(&key).is_some_and(|at| now - at < *window) {
        return true;
    }
    last.insert(key, now);
    false
}

fn wants_email(prefs: Option<&Value>, event: &str) -> bool {
    match prefs.and_then(|p| p["events"][event]["email"].as_bool()) {
        Some(choice) => choice,
        None => super::routes::tenant::notifications::defaults()["events"][event]["email"]
            .as_bool()
            .unwrap_or(false),
    }
}

/// Verified addresses of the users who asked for `event` by email.
async fn recipients(ctx: &AuthCtx, users: Vec<String>, event: &str) -> Vec<String> {
    let Some(store) = ctx.console.as_ref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for user in users {
        let prefs = store.notification_prefs(&user).await.ok().flatten();
        if !wants_email(prefs.as_ref(), event) {
            continue;
        }
        if let Ok(Some(u)) = ctx.users.get_user_by_id(&user).await
            && u.email_verified
            && let Some(email) = u.email
        {
            out.push(email);
        }
    }
    out
}

async fn members(ctx: &AuthCtx, tenant: &str) -> Vec<String> {
    let Some(store) = ctx.console.as_ref() else {
        return Vec::new();
    };
    let mut users: Vec<String> = store
        .list_members(tenant)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.role != super::tenancy::ROLE_NONE && m.role != "viewer")
        .map(|m| m.user_id)
        .collect();
    if super::tenancy::is_founder(tenant, tenant) && !users.iter().any(|u| u == tenant) {
        users.push(tenant.to_string());
    }
    users
}

fn dispatch(notifier: Arc<dyn Notifier>, to: Vec<String>, subject: String, body: String) {
    tokio::spawn(async move {
        for r in to {
            if let Err(e) = notifier.send(&r, &subject, &body).await {
                tracing::warn!(error = %e, "console: notification email not sent");
            }
        }
    });
}

/// Email every member of `tenant` who opted in to `event`. Returns at once;
/// delivery runs in the background and failures are logged.
pub async fn tenant_event(ctx: &AuthCtx, tenant: &str, event: &str, subject: &str, body: &str) {
    let Some(notifier) = ctx.notifier.clone() else {
        return;
    };
    if throttled(tenant, event, crate::agent_identity::now_secs()) {
        return;
    }
    let to = recipients(ctx, members(ctx, tenant).await, event).await;
    dispatch(notifier, to, subject.to_string(), body.to_string());
}

/// Email the tenant's owners whatever their preferences: for changes that
/// weaken the tenant's own safeguards.
pub async fn owners_event(ctx: &AuthCtx, tenant: &str, subject: &str, body: &str) {
    let (Some(notifier), Some(store)) = (ctx.notifier.clone(), ctx.console.as_ref()) else {
        return;
    };
    let mut owners: Vec<String> = store
        .list_members(tenant)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.role == "owner")
        .map(|m| m.user_id)
        .collect();
    if super::tenancy::is_founder(tenant, tenant) && !owners.iter().any(|u| u == tenant) {
        owners.push(tenant.to_string());
    }
    let mut to = Vec::new();
    for user in owners {
        if let Ok(Some(u)) = ctx.users.get_user_by_id(&user).await
            && u.email_verified
            && let Some(email) = u.email
        {
            to.push(email);
        }
    }
    dispatch(notifier, to, subject.to_string(), body.to_string());
}

/// Email one user about their own account, whatever their preferences.
pub async fn account_event(ctx: &AuthCtx, user: &crate::store::User, subject: &str, body: &str) {
    let Some(notifier) = ctx.notifier.clone() else {
        return;
    };
    let to: Vec<String> = user
        .email
        .clone()
        .filter(|_| user.email_verified)
        .into_iter()
        .collect();
    dispatch(notifier, to, subject.to_string(), body.to_string());
}

/// Email one user, e.g. about their own new sign-in.
pub async fn user_event(ctx: &AuthCtx, user: &str, event: &str, subject: &str, body: &str) {
    let Some(notifier) = ctx.notifier.clone() else {
        return;
    };
    let to = recipients(ctx, vec![user.to_string()], event).await;
    dispatch(notifier, to, subject.to_string(), body.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preferences_override_defaults_and_access_denied_is_hourly() {
        assert!(wants_email(None, "grant_request"));
        assert!(!wants_email(None, "message_received"));
        let off = json!({ "events": { "grant_request": { "email": false } } });
        assert!(!wants_email(Some(&off), "grant_request"));
        assert!(!throttled("t1", "access_denied", 1000.0));
        assert!(throttled("t1", "access_denied", 1000.0 + 3599.0));
        assert!(!throttled("t1", "access_denied", 1000.0 + 3600.0));
        assert!(!throttled("t2", "access_denied", 1000.0));
        assert!(!throttled("t1", "grant_request", 1000.0));
        assert!(!throttled("t1", "grant_request", 1000.0));
    }
}
