//! A tenant console over SQLite, or Postgres when a test asks for it: two
//! tenants, the engine auth router, a zanzibar store with the NeutronID
//! namespaces, and OAuth for MCP clients.

#![allow(dead_code)]

use std::sync::Arc;

use assay_auth::AuthCtx;
use assay_auth::console::{ConsoleStore, SqliteConsoleStore};
use assay_auth::jwt::{JwtConfig, generate_ephemeral_ed25519};
use assay_auth::oidc_provider::OidcProviderConfig;
use assay_auth::oidc_provider::mcp::{McpConfig, McpProvider, SqliteMcpStore};
use assay_auth::oidc_provider::store::*;
use assay_auth::store::{
    AgentIdentityStore, SessionStore, SqliteAgentIdentityStore, SqliteSessionStore,
    SqliteUserStore, UserStore,
};
use assay_auth::zanzibar::{
    CheckResult, Consistency, ObjectRef, SqliteZanzibarStore, SubjectRef, ZanzibarStore,
};
use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::lab::{Agent, Auth, Lab, OWNER, Reply, STRANGER, TestState, add_user, now, sign};

pub const ISSUER: &str = "https://auth.example.com";

pub async fn console_lab() -> Lab {
    console_lab_wrapped(|store| store).await
}

macro_rules! provider {
    ($pool:expr, $clients:ty, $upstreams:ty, $codes:ty, $refresh:ty, $sessions:ty,
     $consents:ty, $states:ty, $mcp:ty) => {
        OidcProviderConfig::new(
            ISSUER,
            url::Url::parse(ISSUER).unwrap(),
            <$clients>::new($pool.clone()).into_dyn(),
            <$upstreams>::new($pool.clone()).into_dyn(),
            <$codes>::new($pool.clone()).into_dyn(),
            <$refresh>::new($pool.clone()).into_dyn(),
            <$sessions>::new($pool.clone()).into_dyn(),
            <$consents>::new($pool.clone()).into_dyn(),
            <$states>::new($pool.clone()).into_dyn(),
        )
        .with_mcp(McpProvider::new(
            McpConfig::new("https://agentid.example/mcp"),
            <$mcp>::new($pool.clone()).into_dyn(),
        ))
    };
}

struct Stores {
    users: Arc<dyn UserStore>,
    sessions: Arc<dyn SessionStore>,
    identity: Arc<dyn AgentIdentityStore>,
    console: Arc<dyn ConsoleStore>,
    zanzibar: Arc<dyn ZanzibarStore>,
    provider: OidcProviderConfig,
}

/// A console lab whose console store is passed through `wrap` first, so a
/// test can put a fault-injecting store in front of the real one.
pub async fn console_lab_wrapped(
    wrap: impl FnOnce(Arc<dyn ConsoleStore>) -> Arc<dyn ConsoleStore>,
) -> Lab {
    console_lab_configured(wrap, |ctx| ctx).await
}

/// A console lab whose context is passed through `configure` before the
/// router is built.
pub async fn console_lab_configured(
    wrap: impl FnOnce(Arc<dyn ConsoleStore>) -> Arc<dyn ConsoleStore>,
    configure: impl FnOnce(AuthCtx) -> AuthCtx,
) -> Lab {
    let pool = crate::common::setup_sqlite().await;
    let stores = Stores {
        users: Arc::new(SqliteUserStore::new(pool.clone())),
        sessions: Arc::new(SqliteSessionStore::new(pool.clone())),
        identity: Arc::new(SqliteAgentIdentityStore::new(pool.clone())),
        console: wrap(SqliteConsoleStore::new(pool.clone()).into_dyn()),
        zanzibar: Arc::new(SqliteZanzibarStore::new(pool.clone())),
        provider: provider!(
            pool,
            SqliteOidcClientStore,
            SqliteOidcUpstreamStore,
            SqliteOidcCodeStore,
            SqliteOidcRefreshStore,
            SqliteOidcSessionStore,
            SqliteOidcConsentStore,
            SqliteOidcUpstreamStateStore,
            SqliteMcpStore
        ),
    };
    assemble(stores, pool, configure).await
}

/// The console lab on SQLite, or with `pg` on a fresh Postgres database;
/// `None` when `pg` and `TEST_DATABASE_URL` is unset.
pub async fn console_lab_on(pg: bool) -> Option<Lab> {
    if !pg {
        return Some(console_lab().await);
    }
    #[cfg(feature = "backend-postgres")]
    {
        use assay_auth::console::PostgresConsoleStore;
        use assay_auth::oidc_provider::mcp::PostgresMcpStore;
        use assay_auth::store::{
            PostgresAgentIdentityStore, PostgresSessionStore, PostgresUserStore,
        };
        use assay_auth::zanzibar::PostgresZanzibarStore;
        let db = crate::common::PgDb::create("console").await?;
        let pool = db.pool.clone();
        let stores = Stores {
            users: Arc::new(PostgresUserStore::new(pool.clone())),
            sessions: Arc::new(PostgresSessionStore::new(pool.clone())),
            identity: Arc::new(PostgresAgentIdentityStore::new(pool.clone())),
            console: PostgresConsoleStore::new(pool.clone()).into_dyn(),
            zanzibar: Arc::new(PostgresZanzibarStore::new(pool.clone())),
            provider: provider!(
                pool,
                PostgresOidcClientStore,
                PostgresOidcUpstreamStore,
                PostgresOidcCodeStore,
                PostgresOidcRefreshStore,
                PostgresOidcSessionStore,
                PostgresOidcConsentStore,
                PostgresOidcUpstreamStateStore,
                PostgresMcpStore
            ),
        };
        let unused = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let mut lab = assemble(stores, unused, |ctx| ctx).await;
        lab.pg = Some(db);
        Some(lab)
    }
    #[cfg(not(feature = "backend-postgres"))]
    None
}

async fn assemble(
    s: Stores,
    pool: sqlx::SqlitePool,
    configure: impl FnOnce(AuthCtx) -> AuthCtx,
) -> Lab {
    let jwt = JwtConfig::new(ISSUER.to_string(), vec!["engine".to_string()]);
    jwt.set_active(generate_ephemeral_ed25519("k1").unwrap(), Vec::new());
    add_user(s.users.as_ref(), s.sessions.as_ref(), OWNER).await;
    add_user(s.users.as_ref(), s.sessions.as_ref(), STRANGER).await;
    assay_auth::console::routes::namespaces::ensure_namespaces(s.zanzibar.as_ref())
        .await
        .unwrap();
    let ctx = AuthCtx::new(s.users, s.sessions)
        .with_jwt(jwt)
        .with_agent_identity(s.identity)
        .with_console(s.console)
        .with_zanzibar(s.zanzibar)
        .with_oidc_provider(s.provider);
    let ctx = configure(ctx);
    let app = Router::new()
        .nest(
            "/api",
            assay_auth::router::engine_auth_router::<TestState>(),
        )
        .nest("/auth", assay_auth::router::oidc_spec_router::<TestState>())
        .with_state(TestState { auth: ctx.clone() });
    Lab {
        app,
        ctx,
        pool,
        #[cfg(feature = "backend-postgres")]
        pg: None,
    }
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

pub async fn org_default(lab: &Lab, value: &str) {
    let r = lab
        .call(
            "PUT",
            "/api/permissions/messaging-policy",
            Auth::Session(OWNER),
            Some(json!({ "agent_messaging_default": value })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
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

pub async fn mint(l: &Lab, a: &Agent, resource: Option<&str>, version: &str) -> Reply {
    let statement = match (version, resource) {
        ("v2", Some(r)) => format!(
            "neutronid-token-exchange/v2\n{}\n{r}\n{}",
            a.did,
            now() + 120
        ),
        _ => format!("neutronid-token-exchange/v1\n{}\n{}", a.did, now() + 120),
    };
    let mut body =
        json!({ "did": a.did, "statement": statement, "signature": sign(&a.key, &statement) });
    if let Some(r) = resource {
        body["resource"] = json!(r);
    }
    l.call("POST", "/api/agent-token", Auth::None, Some(body))
        .await
}

pub fn claims(token: &str) -> Value {
    let payload = token.split('.').nth(1).unwrap();
    serde_json::from_slice(
        &data_encoding::BASE64URL_NOPAD
            .decode(payload.as_bytes())
            .unwrap(),
    )
    .unwrap()
}

pub async fn service(l: &Lab) -> Agent {
    let svc = l.agent(OWNER, "kasm", 7).await;
    let r = l
        .call(
            "PATCH",
            &format!("/api/agent-instances/{}", svc.id),
            Auth::Session(OWNER),
            Some(json!({ "kind": "service" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    svc
}

pub async fn consume(
    l: &Lab,
    who: &str,
    svc: &Agent,
    agent: &Agent,
    days: Option<u32>,
) -> StatusCode {
    let mut body = json!({
        "object": format!("agentid_service:{}", svc.did),
        "relation": "consumer",
        "subject": agent_subject(&agent.did),
    });
    if let Some(d) = days {
        body["expires_in_days"] = json!(d);
    }
    l.call("POST", "/api/grants", Auth::Session(who), Some(body))
        .await
        .status
}

/// A data hook that records each call as `kind tenant-or-user did` and
/// fails while `failing` is set.
#[derive(Default)]
pub struct RecordingHook {
    pub calls: std::sync::Mutex<Vec<String>>,
    pub failing: std::sync::atomic::AtomicBool,
}

impl RecordingHook {
    fn note(&self, call: String) -> anyhow::Result<()> {
        if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("hook down");
        }
        self.calls.lock().unwrap().push(call);
        Ok(())
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl assay_auth::ctx::DataHook for RecordingHook {
    async fn agent_removed(&self, tenant_id: &str, did: &str) -> anyhow::Result<()> {
        self.note(format!("agent {tenant_id} {did}"))
    }

    async fn account_purged(&self, user_id: &str, did: &str) -> anyhow::Result<()> {
        self.note(format!("account {user_id} {did}"))
    }
}
