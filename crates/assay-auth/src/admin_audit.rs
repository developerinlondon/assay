//! Every write through the operator admin key lands in the hash-chained
//! tenant audit: the actor is the key's id (a hash prefix, never the key),
//! the source `admin`, and the detail holds what changed, before and after.
//! A change no tenant owns is chained under [`ADMIN_TENANT`].

use axum::http::HeaderMap;
use serde_json::Value;

use crate::ctx::AuthCtx;

/// The chain for operator changes that belong to no tenant (namespaces,
/// OAuth clients, upstream providers, sign-up invites).
pub const ADMIN_TENANT: &str = "_admin";

/// `admin:` and the first 12 hex of the presented key's SHA-256.
pub fn admin_actor(headers: &HeaderMap) -> String {
    let key = crate::gate::bearer_token(headers).unwrap_or_default();
    format!(
        "admin:{}",
        &crate::agent_lifecycle::proof::sha256_hex(key)[..12]
    )
}

/// Tenants a tuple names: the tenant segment of any NeutronID DID, a tenant
/// prefix of a group id, or a user subject.
pub fn tuple_tenants(
    object_type: &str,
    object_id: &str,
    subject_type: &str,
    subject_id: &str,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let prefix = format!("did:web:{}:", crate::store::did_host());
    for (kind, id) in [(object_type, object_id), (subject_type, subject_id)] {
        let tenant = if let Some(rest) = id.strip_prefix(&prefix) {
            rest.split(':').next().map(str::to_string)
        } else if kind == "user" {
            Some(id.to_string())
        } else {
            id.split_once('/')
                .map(|(t, _)| t.to_string())
                .filter(|t| t.starts_with("usr_"))
        };
        if let Some(t) = tenant.filter(|t| !t.is_empty())
            && !out.contains(&t)
        {
            out.push(t);
        }
    }
    out
}

/// Append one chained row per tenant (or to [`ADMIN_TENANT`] when none).
#[allow(clippy::too_many_arguments)]
pub async fn record(
    ctx: &AuthCtx,
    headers: &HeaderMap,
    tenants: &[String],
    kind: &str,
    action: &str,
    subject: &str,
    before: Value,
    after: Value,
) {
    #[cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]
    {
        use crate::console::routes::audit::{Event, record};
        let actor = admin_actor(headers);
        let admin = [ADMIN_TENANT.to_string()];
        let targets = if tenants.is_empty() {
            &admin[..]
        } else {
            tenants
        };
        for tenant in targets {
            record(
                ctx,
                Event::new(tenant, kind, action, &actor)
                    .source("admin")
                    .subject(subject)
                    .detail(serde_json::json!({ "before": before, "after": after })),
            )
            .await;
        }
    }
    #[cfg(not(all(feature = "auth-oidc-provider", feature = "auth-zanzibar")))]
    let _ = (ctx, headers, tenants, kind, action, subject, before, after);
}
