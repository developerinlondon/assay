//! A tenant console over SQLite: two tenants, the engine auth router, a
//! zanzibar store with the AgentID namespaces, and OAuth for MCP clients.

#![allow(dead_code)]

use std::sync::Arc;

use assay_auth::AuthCtx;
use assay_auth::console::{ConsoleStore, SqliteConsoleStore};
use assay_auth::jwt::{JwtConfig, generate_ephemeral_ed25519};
use assay_auth::oidc_provider::OidcProviderConfig;
use assay_auth::oidc_provider::mcp::{McpConfig, McpProvider, SqliteMcpStore};
use assay_auth::oidc_provider::store::*;
use assay_auth::store::{SqliteAgentIdentityStore, SqliteSessionStore, SqliteUserStore};
use assay_auth::zanzibar::{
    CheckResult, Consistency, ObjectRef, SqliteZanzibarStore, SubjectRef, ZanzibarStore,
};
use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::lab::{Auth, Lab, OWNER, STRANGER, TestState, add_user};

pub const ISSUER: &str = "https://auth.example.com";

pub async fn console_lab() -> Lab {
    console_lab_wrapped(|store| store).await
}

/// A console lab whose console store is passed through `wrap` first, so a
/// test can put a fault-injecting store in front of the real one.
pub async fn console_lab_wrapped(
    wrap: impl FnOnce(Arc<dyn ConsoleStore>) -> Arc<dyn ConsoleStore>,
) -> Lab {
    let pool = crate::common::setup_sqlite().await;
    let jwt = JwtConfig::new(ISSUER.to_string(), vec!["engine".to_string()]);
    jwt.set_active(generate_ephemeral_ed25519("k1").unwrap(), Vec::new());
    let users = Arc::new(SqliteUserStore::new(pool.clone()));
    let sessions = Arc::new(SqliteSessionStore::new(pool.clone()));
    add_user(&users, &sessions, OWNER).await;
    add_user(&users, &sessions, STRANGER).await;
    let zanzibar: Arc<dyn ZanzibarStore> = Arc::new(SqliteZanzibarStore::new(pool.clone()));
    assay_auth::console::routes::namespaces::ensure_namespaces(zanzibar.as_ref())
        .await
        .unwrap();
    let provider = OidcProviderConfig::new(
        ISSUER,
        url::Url::parse(ISSUER).unwrap(),
        SqliteOidcClientStore::new(pool.clone()).into_dyn(),
        SqliteOidcUpstreamStore::new(pool.clone()).into_dyn(),
        SqliteOidcCodeStore::new(pool.clone()).into_dyn(),
        SqliteOidcRefreshStore::new(pool.clone()).into_dyn(),
        SqliteOidcSessionStore::new(pool.clone()).into_dyn(),
        SqliteOidcConsentStore::new(pool.clone()).into_dyn(),
        SqliteOidcUpstreamStateStore::new(pool.clone()).into_dyn(),
    )
    .with_mcp(McpProvider::new(
        McpConfig::new("https://agentid.example/mcp"),
        SqliteMcpStore::new(pool.clone()).into_dyn(),
    ));
    let ctx = AuthCtx::new(users, sessions)
        .with_jwt(jwt)
        .with_agent_identity(Arc::new(SqliteAgentIdentityStore::new(pool.clone())))
        .with_console(wrap(SqliteConsoleStore::new(pool.clone()).into_dyn()))
        .with_zanzibar(zanzibar)
        .with_oidc_provider(provider);
    let app = Router::new()
        .nest(
            "/api",
            assay_auth::router::engine_auth_router::<TestState>(),
        )
        .with_state(TestState { auth: ctx.clone() });
    Lab { app, ctx, pool }
}

pub fn agent_subject(did: &str) -> String {
    format!("agentid_agent:{did}")
}

pub async fn may_message(lab: &Lab, recipient: &str, sender: SubjectRef) -> bool {
    let z = lab.ctx.zanzibar.as_ref().unwrap();
    matches!(
        z.check(
            &ObjectRef::new("agentid_agent", recipient),
            "message_send",
            &sender,
            Consistency::Minimum,
        )
        .await
        .unwrap(),
        CheckResult::Allowed { .. }
    )
}

pub async fn grant(lab: &Lab, who: Auth<'_>, object: &str, subject: &str) -> StatusCode {
    lab.call(
        "POST",
        "/api/grants",
        who,
        Some(json!({ "object": object, "relation": "message_send", "subject": subject })),
    )
    .await
    .status
}

pub async fn group(lab: &Lab, who: Auth<'_>, slug: &str) -> StatusCode {
    lab.call("POST", "/api/groups", who, Some(json!({ "slug": slug })))
        .await
        .status
}

pub async fn join(lab: &Lab, who: Auth<'_>, slug: &str, subject: &str) -> StatusCode {
    lab.call(
        "POST",
        &format!("/api/groups/{slug}/members"),
        who,
        Some(json!({ "subject": subject })),
    )
    .await
    .status
}

pub async fn audit(lab: &Lab, who: Auth<'_>, query: &str) -> Vec<Value> {
    let r = lab
        .call("GET", &format!("/api/audit{query}"), who, None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    r.body["events"].as_array().unwrap().clone()
}

pub async fn pat(lab: &Lab, owner: &str, scopes: &[&str]) -> String {
    let r = lab
        .call(
            "POST",
            "/api/me/tokens",
            Auth::Session(owner),
            Some(json!({ "name": "ci", "scopes": scopes })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    r.body["token"].as_str().unwrap().to_string()
}
