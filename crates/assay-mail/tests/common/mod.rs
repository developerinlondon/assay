#![allow(dead_code)]

pub mod a2a;
pub mod files_lab;
pub mod mcp;
pub mod receiver;

use std::str::FromStr;
use std::sync::Arc;

use assay_auth::AuthCtx;
use assay_auth::jwt::JwtConfig;
use assay_auth::session::{SESSION_COOKIE, SessionManager};
use assay_auth::state::AdminApiKeys;
use assay_auth::store::{
    AgentInstance, Blueprint, SqliteAgentIdentityStore, SqliteSessionStore, SqliteUserStore,
};
use assay_auth::zanzibar::{
    ObjectRef, SqliteZanzibarStore, SubjectRef, Tuple, ZanzibarStore, parse_schema,
};
use assay_domain::engine::SqliteEngineSchema;
use assay_domain::events::{EngineEventBus, EventFilter, SqliteEngineEventBus};
use assay_mail::store::SqliteMailStore;
use assay_mail::{DeliveryCtx, MailCtx, MailLimits};
use axum::Router;
use axum::body::Body;
use axum::extract::FromRef;
use axum::http::{HeaderMap, Request, StatusCode};
use serde_json::Value;
use sqlx::Executor;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use tower::ServiceExt;

pub const ADMIN_KEY: &str = "test-admin-key";
const BASE: &str = "/api/v1/engine/messages";

#[derive(Clone)]
struct TestState {
    auth: AuthCtx,
    mail: MailCtx,
    keys: AdminApiKeys,
}

impl FromRef<TestState> for AuthCtx {
    fn from_ref(s: &TestState) -> Self {
        s.auth.clone()
    }
}
impl FromRef<TestState> for MailCtx {
    fn from_ref(s: &TestState) -> Self {
        s.mail.clone()
    }
}
impl FromRef<TestState> for AdminApiKeys {
    fn from_ref(s: &TestState) -> Self {
        s.keys.clone()
    }
}

#[derive(serde::Serialize)]
struct Claims {
    sub: String,
    iss: String,
    aud: String,
    iat: u64,
    exp: u64,
}

pub enum Who<'a> {
    Token(&'a str),
    Session(&'a str),
    Admin,
    Nobody,
}

pub struct Reply {
    pub status: StatusCode,
    pub body: Value,
    pub headers: HeaderMap,
}

#[derive(Clone)]
pub struct World {
    pub app: Router,
    pub pool: SqlitePool,
    pub auth: AuthCtx,
    pub mail: MailCtx,
    pub zanzibar: Arc<dyn ZanzibarStore>,
    pub bus: Arc<dyn EngineEventBus>,
}

async fn open_pool() -> SqlitePool {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tag = format!("{}_{n}", std::process::id());
    let uris: Vec<(String, String)> = ["engine", "auth", "mail"]
        .iter()
        .map(|m| {
            (
                m.to_string(),
                format!("file:mailtest_{m}_{tag}?mode=memory&cache=shared"),
            )
        })
        .collect();
    SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let uris = uris.clone();
            Box::pin(async move {
                for (name, uri) in uris {
                    conn.execute(format!("ATTACH DATABASE '{uri}' AS {name}").as_str())
                        .await?;
                }
                Ok(())
            })
        })
        .connect_with(SqliteConnectOptions::from_str("sqlite::memory:").unwrap())
        .await
        .expect("open sqlite")
}

impl World {
    pub async fn new() -> Self {
        Self::with_limits(MailLimits::default()).await
    }

    pub async fn with_limits(limits: MailLimits) -> Self {
        Self::build(limits, false, None, None).await
    }

    /// Also configures OAuth for MCP clients and mounts `/mcp`.
    pub async fn with_mcp(limits: MailLimits) -> Self {
        Self::build(limits, true, None, None).await
    }

    /// With outbound delivery configured: endpoints, push, the worker's queue.
    pub async fn with_delivery(limits: MailLimits, delivery: DeliveryCtx) -> Self {
        Self::build(limits, true, Some(delivery), None).await
    }

    /// With a files tier (an s3 backend on a [`MemoryStore`], usually).
    pub async fn with_files(files: assay_mail::files::FilesCtx) -> Self {
        Self::build(MailLimits::default(), true, None, Some(files)).await
    }

    async fn build(
        limits: MailLimits,
        mcp: bool,
        delivery: Option<DeliveryCtx>,
        files: Option<assay_mail::files::FilesCtx>,
    ) -> Self {
        let pool = open_pool().await;
        SqliteEngineSchema::new(pool.clone())
            .migrate()
            .await
            .expect("engine schema");
        assay_auth::schema::migrate_sqlite(&pool)
            .await
            .expect("auth schema");
        assay_mail::schema::migrate_sqlite(&pool)
            .await
            .expect("mail schema");

        let zanzibar: Arc<dyn ZanzibarStore> = Arc::new(SqliteZanzibarStore::new(pool.clone()));
        for ns in parse_schema(
            "definition agentid_group { relation member: agentid_agent }
             definition agentid_agent {
                 relation message_send: agentid_agent | agentid_group#member
             }
             definition agentid_org {
                 relation messaging_lock_outbound: agentid_agent | agentid_group#member
                 relation messaging_lock_inbound: agentid_agent | agentid_group#member
             }",
        )
        .expect("zanzibar schema")
        {
            zanzibar
                .define_namespace(&ns)
                .await
                .expect("define namespace");
        }

        let jwt = JwtConfig::new(
            "https://engine.test".to_string(),
            vec!["engine".to_string()],
        );
        jwt.rotate_sqlite(&pool).await.expect("jwt key");
        let mut auth = AuthCtx::new(
            SqliteUserStore::new(pool.clone()).into_dyn(),
            SqliteSessionStore::new(pool.clone()).into_dyn(),
        )
        .with_agent_identity(Arc::new(SqliteAgentIdentityStore::new(pool.clone())))
        .with_console(assay_auth::console::SqliteConsoleStore::new(pool.clone()).into_dyn())
        .with_zanzibar(zanzibar.clone())
        .with_jwt(jwt);
        if mcp {
            auth = auth.with_oidc_provider(mcp::provider(&pool));
        }

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS engine.events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts REAL NOT NULL DEFAULT (CAST(strftime('%s','now') AS REAL)),
                namespace TEXT NOT NULL,
                subsystem TEXT NOT NULL,
                kind TEXT NOT NULL,
                payload TEXT NOT NULL DEFAULT '{}')",
        )
        .execute(&pool)
        .await
        .expect("engine.events");
        let bus: Arc<dyn EngineEventBus> =
            Arc::new(SqliteEngineEventBus::new(pool.clone()).await.expect("bus"));
        let mut mail = MailCtx::new(
            Arc::new(SqliteMailStore::new(pool.clone())),
            bus.clone(),
            limits,
        )
        .with_auth(auth.clone())
        .with_allowed_origins(&["https://console.example".to_string()]);
        if let Some(files) = files {
            mail = mail.with_files(files);
        }
        if let Some(delivery) = delivery {
            mail = mail.with_delivery(delivery);
        }
        let state = TestState {
            auth: auth.clone(),
            mail: mail.clone(),
            keys: AdminApiKeys::from_keys([ADMIN_KEY]),
        };
        let app = Router::new()
            .nest(
                BASE,
                assay_mail::api::router::<TestState>().layer(axum::middleware::from_fn_with_state(
                    mail.clone(),
                    assay_mail::api::origin_guard,
                )),
            )
            .merge(assay_mail::a2a::router::<TestState>())
            .merge(assay_mail::mcp::router::<TestState>())
            .with_state(state);
        Self {
            app,
            pool,
            auth,
            mail,
            zanzibar,
            bus,
        }
    }

    /// A human owner; the tenant id is the user id. Returns the human DID.
    pub async fn add_owner(&self, user_id: &str, slug: &str) -> String {
        sqlx::query(
            "INSERT INTO auth.users (id, display_name, did_slug, created_at) VALUES (?, ?, ?, 0.0)",
        )
        .bind(user_id)
        .bind(slug)
        .bind(slug)
        .execute(&self.pool)
        .await
        .expect("insert user");
        format!("did:web:neutronid.ai:{user_id}:{slug}")
    }

    /// An active agent instance in `tenant`. Returns its DID.
    pub async fn add_agent(&self, tenant: &str, slug: &str, display_name: &str) -> String {
        sqlx::query("INSERT OR IGNORE INTO auth.users (id, display_name, did_slug, created_at) VALUES (?, ?, ?, 0.0)")
            .bind(tenant)
            .bind(tenant)
            .bind(tenant)
            .execute(&self.pool)
            .await
            .expect("tenant owner row");
        let store = self.auth.agent_identity.as_ref().expect("identity store");
        let blueprint_id = format!("bpt_{tenant}_{slug}");
        store
            .create_blueprint(&Blueprint {
                id: blueprint_id.clone(),
                tenant_id: tenant.to_string(),
                display_name: display_name.to_string(),
                harness: "test".to_string(),
                default_skills: vec![],
                transport: "mcp".to_string(),
                grants: vec![],
                policy: serde_json::json!({}),
                skills_manifest: vec![],
                created_at: 1.0,
                updated_at: 1.0,
            })
            .await
            .expect("blueprint");
        let did = format!("did:web:neutronid.ai:{tenant}:{slug}");
        store
            .create_instance(&AgentInstance {
                id: format!("inst_{tenant}_{slug}"),
                blueprint_id,
                tenant_id: tenant.to_string(),
                slug: slug.to_string(),
                display_name: display_name.to_string(),
                did: did.clone(),
                public_key: String::new(),
                status: "active".to_string(),
                card_signature: None,
                card_statement: None,
                custody: "client".to_string(),
                enrolled_by: None,
                created_at: 2.0,
            })
            .await
            .expect("instance");
        did
    }

    pub async fn revoke_agent(&self, tenant: &str, slug: &str) {
        let store = self.auth.agent_identity.as_ref().expect("identity store");
        let hit = store
            .update_instance(
                tenant,
                &format!("inst_{tenant}_{slug}"),
                None,
                Some("revoked"),
                None,
            )
            .await
            .expect("revoke");
        assert!(hit);
    }

    pub fn token(&self, did: &str) -> String {
        let jwt = self.auth.jwt.as_ref().expect("jwt");
        let now = assay_mail::ids::now_secs() as u64;
        jwt.issue(&Claims {
            sub: did.to_string(),
            iss: jwt.issuer(),
            aud: jwt.audience().remove(0),
            iat: now,
            exp: now + 900,
        })
        .expect("issue jwt")
    }

    pub async fn session(&self, user_id: &str) -> String {
        let mgr = SessionManager::with_default_duration(self.auth.sessions.clone());
        mgr.create(user_id).await.expect("session").id
    }

    /// `message_send` tuple: `sender` may message `recipient_did`.
    pub async fn allow(&self, recipient_did: &str, sender: SubjectRef) {
        let tuple = Tuple::direct(
            ObjectRef::new("agentid_agent", recipient_did),
            "message_send",
            sender,
        );
        self.zanzibar
            .write_tuple(&tuple)
            .await
            .expect("write tuple");
    }

    /// The Org's `agent_messaging_default`, written straight to the store.
    pub async fn org_default(&self, tenant: &str, value: &str) {
        let store = self.auth.console.as_ref().expect("console store");
        assay_auth::console::TenancyStore::put_messaging_default(
            store.as_ref(),
            tenant,
            Some(value),
            1.0,
        )
        .await
        .expect("messaging default");
    }

    /// `relation` is `messaging_lock_outbound` or `messaging_lock_inbound`.
    pub async fn lock(&self, tenant: &str, relation: &str, subject: SubjectRef) {
        self.zanzibar
            .write_tuple(&Tuple::direct(
                ObjectRef::new("agentid_org", tenant),
                relation,
                subject,
            ))
            .await
            .expect("write lock");
    }

    pub fn agent_subject(did: &str) -> SubjectRef {
        SubjectRef::direct("agentid_agent", did)
    }

    pub async fn call(&self, who: Who<'_>, method: &str, path: &str, body: Option<Value>) -> Reply {
        self.request(who, method, &format!("{BASE}{path}"), &[], body)
            .await
    }

    /// A request to any path, with extra headers.
    pub async fn request(
        &self,
        who: Who<'_>,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Reply {
        let mut req = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        req = match who {
            Who::Token(did) => req.header("authorization", format!("Bearer {}", self.token(did))),
            Who::Session(user) => req.header(
                "cookie",
                format!("{SESSION_COOKIE}={}", self.session(user).await),
            ),
            Who::Admin => req.header("authorization", format!("Bearer {ADMIN_KEY}")),
            Who::Nobody => req,
        };
        let request = match body {
            Some(json) => req
                .header("content-type", "application/json")
                .body(Body::from(json.to_string())),
            None => req.body(Body::empty()),
        }
        .expect("request");
        let response = self.app.clone().oneshot(request).await.expect("response");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 64 << 20)
            .await
            .expect("body");
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Reply {
            status,
            body,
            headers,
        }
    }

    pub async fn send(&self, who: Who<'_>, body: Value) -> Reply {
        self.call(who, "POST", "/messages", Some(body)).await
    }

    pub async fn inbox(&self, who: Who<'_>) -> Reply {
        self.call(who, "GET", "/inbox", None).await
    }

    pub async fn events(&self, kind: &str) -> Vec<assay_domain::events::Event> {
        let filter = EventFilter {
            kinds: vec![kind.to_string()],
            ..Default::default()
        };
        self.bus
            .read_since("mail", None, &filter, 1000)
            .await
            .expect("read events")
    }

    pub async fn audit_actions(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT action FROM mail.audit ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .expect("audit rows")
    }
}
