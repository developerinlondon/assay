//! End-to-end checks for OAuth-for-MCP: each test pins one rule an MCP
//! client or an attacker relies on.

#![cfg(all(feature = "backend-sqlite", feature = "auth-oidc-provider"))]

mod common;
#[path = "oidc_mcp/organisations.rs"]
mod organisations;

use std::collections::HashMap;
use std::sync::Arc;

use assay_auth::AuthCtx;
use assay_auth::jwt::{JwtConfig, generate_ephemeral_ed25519};
use assay_auth::oidc_provider::OidcProviderConfig;
use assay_auth::oidc_provider::mcp::cimd::FetchedDocument;
use assay_auth::oidc_provider::mcp::grant::verify_mcp_access_token;
use assay_auth::oidc_provider::mcp::{
    CimdFetcher, McpConfig, McpProvider, McpStore, SqliteMcpStore,
};
use assay_auth::oidc_provider::store::*;
use assay_auth::store::{
    AgentIdentityStore, Session, SessionStore, SqliteAgentIdentityStore, SqliteSessionStore,
    SqliteUserStore, User, UserStore,
};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, FromRef};
use axum::http::{HeaderMap, Request, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::net::SocketAddr;
use tower::ServiceExt;
use url::Url;

const ISSUER: &str = "https://auth.example.com/auth";
const RESOURCE: &str = "https://agentid.example/mcp";
const VERIFIER: &str = "verifier-verifier-verifier-verifier-verifier-0123";
const CB: &str = "http://127.0.0.1/callback";
const RESUME: &str = "__Host-assay_oidc_resume";

#[derive(Clone)]
struct TestState {
    auth: AuthCtx,
}

impl FromRef<TestState> for AuthCtx {
    fn from_ref(s: &TestState) -> Self {
        s.auth.clone()
    }
}

impl FromRef<TestState> for assay_auth::state::AdminApiKeys {
    fn from_ref(_: &TestState) -> Self {
        assay_auth::state::AdminApiKeys::empty()
    }
}

fn binding(resume: &str) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(resume.as_bytes()))
}

struct StubFetcher(HashMap<String, Value>);

#[async_trait::async_trait]
impl CimdFetcher for StubFetcher {
    async fn fetch(&self, url: &Url) -> Result<FetchedDocument, String> {
        if url.as_str() == EVIL && EVIL_GONE.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("404".to_string());
        }
        if url.as_str() == ROT && ROTATED.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(FetchedDocument {
                body: serde_json::to_vec(&json!({"client_id": ROT, "client_name": "Rot",
                    "redirect_uris": ["https://new.rot.example/cb"]}))
                .unwrap(),
                max_age: Some(600),
            });
        }
        let doc = self.0.get(url.as_str()).ok_or("404")?;
        Ok(FetchedDocument {
            body: serde_json::to_vec(doc).unwrap(),
            max_age: Some(600),
        })
    }
}

struct Harness {
    app: Router,
    ctx: AuthCtx,
    pool: SqlitePool,
    session: String,
    csrf: String,
    user_id: String,
}

fn challenge() -> String {
    data_encoding::BASE64URL_NOPAD.encode(&Sha256::digest(VERIFIER.as_bytes()))
}

#[derive(Default)]
struct Opts {
    organisation_only: bool,
    plain_http: bool,
    max_registrations: Option<i64>,
    failing_refresh_revoke: bool,
}

/// Refresh store whose bulk revoke fails, to prove callers notice.
struct FailingRevoke(Arc<dyn assay_auth::oidc_provider::OidcRefreshStore>);

#[async_trait::async_trait]
impl assay_auth::oidc_provider::OidcRefreshStore for FailingRevoke {
    async fn create(&self, t: &assay_auth::oidc_provider::RefreshToken) -> anyhow::Result<()> {
        self.0.create(t).await
    }
    async fn get(
        &self,
        h: &str,
    ) -> anyhow::Result<Option<assay_auth::oidc_provider::RefreshToken>> {
        self.0.get(h).await
    }
    async fn revoke(&self, h: &str) -> anyhow::Result<bool> {
        self.0.revoke(h).await
    }
    async fn revoke_for_user(&self, _: &str) -> anyhow::Result<u64> {
        Err(anyhow::anyhow!("store down"))
    }
}

async fn harness_with(mcp_on: bool, docs: HashMap<String, Value>) -> Harness {
    harness_opts(mcp_on, docs, Opts::default()).await
}

async fn harness_opts(mcp_on: bool, docs: HashMap<String, Value>, opts: Opts) -> Harness {
    let public_url = if opts.plain_http {
        "http://auth.example.com/auth"
    } else {
        ISSUER
    };

    let pool = common::setup_sqlite().await;
    let jwt = JwtConfig::new(ISSUER.to_string(), vec![ISSUER.to_string()]);
    jwt.set_active(generate_ephemeral_ed25519("k1").unwrap(), Vec::new());
    let mut provider = OidcProviderConfig::new(
        ISSUER,
        Url::parse(public_url).unwrap(),
        SqliteOidcClientStore::new(pool.clone()).into_dyn(),
        SqliteOidcUpstreamStore::new(pool.clone()).into_dyn(),
        SqliteOidcCodeStore::new(pool.clone()).into_dyn(),
        if opts.failing_refresh_revoke {
            Arc::new(FailingRevoke(
                SqliteOidcRefreshStore::new(pool.clone()).into_dyn(),
            ))
        } else {
            SqliteOidcRefreshStore::new(pool.clone()).into_dyn()
        },
        SqliteOidcSessionStore::new(pool.clone()).into_dyn(),
        SqliteOidcConsentStore::new(pool.clone()).into_dyn(),
        SqliteOidcUpstreamStateStore::new(pool.clone()).into_dyn(),
    );
    if mcp_on {
        provider = provider.with_mcp(
            McpProvider::new(
                {
                    let mut c = McpConfig::new(RESOURCE);
                    c.client_ip_header = Some("cf-connecting-ip".to_string());
                    c.trusted_proxies = vec!["127.0.0.1/32".to_string()];
                    if let Some(n) = opts.max_registrations {
                        c.max_registrations = n;
                    }
                    c
                },
                SqliteMcpStore::new(pool.clone()).into_dyn(),
            )
            .with_fetcher(Arc::new(StubFetcher(docs))),
        );
    }
    let users = Arc::new(SqliteUserStore::new(pool.clone()));
    let sessions = Arc::new(SqliteSessionStore::new(pool.clone()));
    let ctx = AuthCtx::new(users.clone(), sessions.clone())
        .with_jwt(jwt)
        .with_agent_identity(Arc::new(SqliteAgentIdentityStore::new(pool.clone())))
        .with_oidc_provider(provider);
    let ctx = if opts.organisation_only {
        ctx.with_organisation_only(true)
            .with_console(assay_auth::console::SqliteConsoleStore::new(pool.clone()).into_dyn())
    } else {
        ctx
    };
    let user_id = "usr_owner01".to_string();
    users
        .create_user(&User {
            id: user_id.clone(),
            email: Some("owner@example.com".to_string()),
            email_verified: true,
            display_name: Some("Owner".to_string()),
            created_at: 1.0,
            did_slug: None,
        })
        .await
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    sessions
        .create(&Session {
            id: "sess_owner".to_string(),
            user_id: user_id.clone(),
            csrf_token: "csrf_owner".to_string(),
            created_at: now,
            expires_at: now + 3600.0,
            ip_hash: None,
            user_agent_hash: None,
        })
        .await
        .unwrap();
    let app = Router::new()
        .nest(
            "/auth",
            assay_auth::oidc_provider::spec_router::<TestState>(),
        )
        .merge(assay_auth::oidc_provider::mcp::root_routes::<TestState>())
        .nest("/api", assay_auth::agent_identity::router::<TestState>())
        .nest(
            "/api/v1/engine/auth",
            assay_auth::session::router::<TestState>(),
        )
        .with_state(TestState { auth: ctx.clone() });
    Harness {
        app,
        ctx,
        pool,
        session: "sess_owner".to_string(),
        csrf: "csrf_owner".to_string(),
        user_id,
    }
}

async fn harness() -> Harness {
    harness_with(true, HashMap::new()).await
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
    fn location(&self) -> Url {
        let loc = self.headers[header::LOCATION].to_str().unwrap();
        Url::parse(loc).unwrap_or_else(|_| Url::parse("https://x").unwrap().join(loc).unwrap())
    }
    fn query(&self) -> HashMap<String, String> {
        self.location().query_pairs().into_owned().collect()
    }
    fn cookie(&self, name: &str) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|v| v.strip_prefix(&format!("{name}=")))
            .map(|v| v.split(';').next().unwrap().to_string())
    }
}

impl Harness {
    async fn send(&self, mut req: Request<Body>) -> Reply {
        if req.extensions().get::<ConnectInfo<SocketAddr>>().is_none() {
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
        }
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        Reply {
            status,
            headers,
            body: String::from_utf8_lossy(&body).to_string(),
        }
    }

    async fn get(&self, uri: &str, cookies: &str) -> Reply {
        self.send(
            Request::get(uri)
                .header(header::COOKIE, cookies)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn post_form(&self, uri: &str, cookies: &str, form: &[(&str, &str)]) -> Reply {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        self.send(
            Request::post(uri)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, cookies)
                .header("cf-connecting-ip", "203.0.113.9")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
    }

    async fn register(&self, body: Value) -> Reply {
        self.send(
            Request::post("/auth/register")
                .header(header::CONTENT_TYPE, "application/json")
                .header("cf-connecting-ip", "198.51.100.7")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    async fn register_client(&self) -> String {
        let r = self
            .register(json!({
                "client_name": "Test Harness",
                "redirect_uris": [CB],
                "grant_types": ["authorization_code", "refresh_token",
                                "urn:ietf:params:oauth:grant-type:device_code"],
            }))
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
        r.json()["client_id"].as_str().unwrap().to_string()
    }

    async fn register_named(&self, name: &str, redirect: &str) -> String {
        let r = self
            .register(json!({"client_name": name, "redirect_uris": [redirect]}))
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
        r.json()["client_id"].as_str().unwrap().to_string()
    }

    fn authorize_url_to(&self, client_id: &str, redirect: &str, extra: &str) -> String {
        format!(
            "/auth/authorize?response_type=code&client_id={}&redirect_uri={}&state=st1\
             &code_challenge={}&code_challenge_method=S256{extra}",
            urlencoding(client_id),
            urlencoding(redirect),
            challenge(),
        )
    }

    async fn add_owner(&self, user: &str, session: &str, csrf: &str) {
        SqliteUserStore::new(self.pool.clone())
            .create_user(&User {
                id: user.to_string(),
                email: Some(format!("{user}@example.com")),
                email_verified: true,
                display_name: None,
                created_at: 1.0,
                did_slug: None,
            })
            .await
            .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        SqliteSessionStore::new(self.pool.clone())
            .create(&Session {
                id: session.to_string(),
                user_id: user.to_string(),
                csrf_token: csrf.to_string(),
                created_at: now,
                expires_at: now + 3600.0,
                ip_hash: None,
                user_agent_hash: None,
            })
            .await
            .unwrap();
    }

    fn session_cookie(&self) -> String {
        format!("assay_session={}", self.session)
    }

    fn authorize_url(&self, client_id: &str, extra: &str) -> String {
        format!(
            "/auth/authorize?response_type=code&client_id={}&redirect_uri={}&state=st1\
             &code_challenge={}&code_challenge_method=S256{extra}",
            urlencoding(client_id),
            urlencoding("http://127.0.0.1:53999/callback"),
            challenge(),
        )
    }

    /// Browser half of the code flow; returns the authorization redirect.
    async fn approve(&self, client_id: &str, agent: &[(&str, &str)]) -> Reply {
        let url = self.authorize_url(client_id, &format!("&resource={}", urlencoding(RESOURCE)));
        let page = self.get(&url, &self.session_cookie()).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let resume = page.cookie(RESUME).expect("resume cookie");
        let cookies = format!("{}; {RESUME}={resume}", self.session_cookie());
        let bound = binding(&resume);
        let mut form = vec![
            ("csrf_token", self.csrf.as_str()),
            ("decision", "allow"),
            ("request_binding", bound.as_str()),
        ];
        form.extend_from_slice(agent);
        self.post_form("/auth/authorize/agent", &cookies, &form)
            .await
    }

    async fn token(&self, form: &[(&str, &str)]) -> Reply {
        self.post_form("/auth/token", "", form).await
    }

    async fn code_flow(&self, client_id: &str) -> Value {
        let redirect = self
            .approve(client_id, &[("agent", "new"), ("agent_name", "Mailer")])
            .await;
        assert_eq!(redirect.status, StatusCode::SEE_OTHER, "{}", redirect.body);
        let q = redirect.query();
        let r = self
            .token(&[
                ("grant_type", "authorization_code"),
                ("code", &q["code"]),
                ("client_id", client_id),
                ("code_verifier", VERIFIER),
                ("resource", RESOURCE),
            ])
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        r.json()
    }
}

fn urlencoding(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[tokio::test]
async fn metadata_is_served_at_spec_paths_only_when_configured() {
    let h = harness().await;
    let r = h
        .get("/.well-known/oauth-authorization-server/auth", "")
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["issuer"], ISSUER);
    assert_eq!(r.json()["client_id_metadata_document_supported"], true);
    assert_eq!(
        h.get("/.well-known/openid-configuration/auth", "")
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        h.get("/.well-known/oauth-authorization-server/other", "")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let prm = h.get("/.well-known/oauth-protected-resource/mcp", "").await;
    assert_eq!(prm.json()["resource"], RESOURCE);
    assert_eq!(prm.json()["authorization_servers"], json!([ISSUER]));

    let plain = harness_with(false, HashMap::new()).await;
    assert_eq!(
        plain
            .get("/.well-known/oauth-protected-resource/mcp", "")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        plain.register(json!({"redirect_uris": [CB]})).await.status,
        StatusCode::NOT_FOUND
    );
    let oidc = plain
        .get("/auth/.well-known/openid-configuration", "")
        .await
        .json();
    assert!(oidc.get("registration_endpoint").is_none());
}

#[tokio::test]
async fn dcr_accepts_public_clients_and_refuses_unsafe_metadata() {
    let h = harness().await;
    let id = h.register_client().await;
    assert!(id.starts_with("dcr_"));
    let bad = h
        .register(json!({"redirect_uris": ["http://evil.example/cb"]}))
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert_eq!(bad.json()["error"], "invalid_redirect_uri");
    let secret = h
        .register(
            json!({"redirect_uris": [CB], "token_endpoint_auth_method": "client_secret_basic"}),
        )
        .await;
    assert_eq!(secret.json()["error"], "invalid_client_metadata");
}

#[tokio::test]
async fn dcr_is_rate_limited_per_address() {
    let h = harness().await;
    let mut last = StatusCode::OK;
    for _ in 0..21 {
        last = h.register(json!({"redirect_uris": [CB]})).await.status;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn expired_dynamic_registration_is_forgotten() {
    let h = harness().await;
    let id = h.register_client().await;
    let store = SqliteMcpStore::new(h.pool.clone());
    let mut reg = store.get_registration(&id).await.unwrap().unwrap();
    reg.expires_at = 1.0;
    store.put_registration(&reg).await.unwrap();
    let r = h.get(&h.authorize_url(&id, ""), &h.session_cookie()).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(store.get_registration(&id).await.unwrap().is_none());
}

#[tokio::test]
async fn code_flow_stamps_engine_agent_and_binds_token_to_resource() {
    let h = harness().await;
    let id = h.register_client().await;
    let redirect = h
        .approve(&id, &[("agent", "new"), ("agent_name", "Mailer")])
        .await;
    assert_eq!(redirect.status, StatusCode::SEE_OTHER);
    let q = redirect.query();
    assert_eq!(q["state"], "st1");
    assert_eq!(
        q["iss"], ISSUER,
        "RFC 9207 iss on the authorization response"
    );
    assert_eq!(
        redirect.location().port(),
        Some(53999),
        "loopback port honoured"
    );

    let tok = h
        .token(&[
            ("grant_type", "authorization_code"),
            ("code", &q["code"]),
            ("client_id", &id),
            ("code_verifier", VERIFIER),
            ("resource", RESOURCE),
        ])
        .await
        .json();
    assert_eq!(tok["expires_in"], 900);
    let access = tok["access_token"].as_str().unwrap();
    let jwt = h.ctx.jwt.as_ref().unwrap();
    let claims = verify_mcp_access_token(jwt, RESOURCE, access).unwrap();
    assert_eq!(claims.aud, RESOURCE);
    assert_eq!(claims.tenant_id, h.user_id);
    assert!(
        claims
            .sub
            .starts_with(&format!("did:web:identity.example.test:{}:", h.user_id))
    );
    assert!(verify_mcp_access_token(jwt, "https://other.example/mcp", access).is_err());
    assert!(
        jwt.verify::<Value>(access).is_err(),
        "an MCP token is not an engine-API token"
    );

    let store = SqliteAgentIdentityStore::new(h.pool.clone());
    let inst = store
        .get_instance_by_did(&claims.sub)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inst.custody, "engine");
    assert_eq!(inst.display_name, "Mailer");
    assert_eq!(inst.id, claims.instance_id);
}

#[tokio::test]
async fn refresh_refuses_a_stored_scope_the_resource_no_longer_offers() {
    let h = harness().await;
    let id = h.register_client().await;
    let first = h.code_flow(&id).await;
    let r1 = first["refresh_token"].as_str().unwrap().to_string();
    sqlx::query("UPDATE auth.oidc_refresh_tokens SET scopes = ?")
        .bind(r#"["mail","offline_access"]"#)
        .execute(&h.pool)
        .await
        .unwrap();
    let refused = h
        .token(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &r1),
            ("client_id", &id),
        ])
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_eq!(refused.json()["error"], "invalid_grant");
}

#[tokio::test]
async fn refresh_rotates_and_dies_with_the_instance() {
    let h = harness().await;
    let id = h.register_client().await;
    let first = h.code_flow(&id).await;
    let r1 = first["refresh_token"].as_str().unwrap().to_string();
    let rotated = h
        .token(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &r1),
            ("client_id", &id),
        ])
        .await;
    assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.body);
    let r2 = rotated.json()["refresh_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(r1, r2);
    let replay = h
        .token(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &r1),
            ("client_id", &id),
        ])
        .await;
    assert_eq!(replay.json()["error"], "invalid_grant");

    let fresh = h.code_flow(&id).await;
    let r3 = fresh["refresh_token"].as_str().unwrap().to_string();
    let claims = verify_mcp_access_token(
        h.ctx.jwt.as_ref().unwrap(),
        RESOURCE,
        fresh["access_token"].as_str().unwrap(),
    )
    .unwrap();
    let store = SqliteAgentIdentityStore::new(h.pool.clone());
    store
        .update_instance(&h.user_id, &claims.instance_id, None, Some("revoked"), None)
        .await
        .unwrap();
    let dead = h
        .token(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &r3),
            ("client_id", &id),
        ])
        .await;
    assert_eq!(dead.status, StatusCode::BAD_REQUEST);
    assert_eq!(dead.json()["error"], "invalid_grant");
}

#[tokio::test]
async fn public_client_without_pkce_is_refused() {
    let h = harness().await;
    let id = h.register_client().await;
    let url = format!(
        "/auth/authorize?response_type=code&client_id={id}&redirect_uri={}&state=s",
        urlencoding(CB)
    );
    let r = h.get(&url, &h.session_cookie()).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.query()["error"], "invalid_request");
}

#[tokio::test]
async fn foreign_resource_is_refused() {
    let h = harness().await;
    let id = h.register_client().await;
    let url = h.authorize_url(&id, "&resource=https%3A%2F%2Fevil.example%2Fmcp");
    let r = h.get(&url, &h.session_cookie()).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.query()["error"], "invalid_target");
}

#[tokio::test]
async fn unregistered_redirect_uri_never_redirects() {
    let h = harness().await;
    let id = h.register_client().await;
    let url = format!(
        "/auth/authorize?response_type=code&client_id={id}&redirect_uri={}&code_challenge={}&code_challenge_method=S256",
        urlencoding("https://evil.example/cb"),
        challenge()
    );
    let r = h.get(&url, &h.session_cookie()).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.headers.get(header::LOCATION).is_none());
}

#[tokio::test]
async fn consent_post_requires_the_session_csrf_token() {
    let h = harness().await;
    let id = h.register_client().await;
    let url = h.authorize_url(&id, "");
    let page = h.get(&url, &h.session_cookie()).await;
    assert_eq!(page.headers[header::X_FRAME_OPTIONS], "DENY");
    let resume = page.cookie(RESUME).unwrap();
    let cookies = format!("{}; {RESUME}={resume}", h.session_cookie());
    let r = h
        .post_form(
            "/auth/authorize/agent",
            &cookies,
            &[
                ("csrf_token", "forged"),
                ("decision", "allow"),
                ("agent_name", "x"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn wrong_pkce_verifier_is_refused() {
    let h = harness().await;
    let id = h.register_client().await;
    let redirect = h.approve(&id, &[("agent_name", "A")]).await;
    let r = h
        .token(&[
            ("grant_type", "authorization_code"),
            ("code", &redirect.query()["code"]),
            ("client_id", &id),
            (
                "code_verifier",
                "not-the-verifier-not-the-verifier-not-the-verifier",
            ),
        ])
        .await;
    assert_eq!(r.json()["error"], "invalid_grant");
}

#[tokio::test]
async fn owner_can_bind_a_second_client_to_an_existing_agent() {
    let h = harness().await;
    let a = h.register_client().await;
    let first = h.code_flow(&a).await;
    let jwt = h.ctx.jwt.as_ref().unwrap();
    let c1 =
        verify_mcp_access_token(jwt, RESOURCE, first["access_token"].as_str().unwrap()).unwrap();
    let b = h.register_client().await;
    let redirect = h.approve(&b, &[("agent", &c1.instance_id)]).await;
    let tok = h
        .token(&[
            ("grant_type", "authorization_code"),
            ("code", &redirect.query()["code"]),
            ("client_id", &b),
            ("code_verifier", VERIFIER),
        ])
        .await
        .json();
    let c2 = verify_mcp_access_token(jwt, RESOURCE, tok["access_token"].as_str().unwrap()).unwrap();
    assert_eq!(c1.sub, c2.sub);
    assert_eq!(c2.client_id, b);
}

#[tokio::test]
async fn device_flow_issues_the_same_agent_token() {
    let h = harness().await;
    let id = h.register_client().await;
    let start = h
        .post_form(
            "/auth/device_authorization",
            "",
            &[("client_id", &id), ("resource", RESOURCE)],
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let device_code = start.json()["device_code"].as_str().unwrap().to_string();
    let user_code = start.json()["user_code"].as_str().unwrap().to_string();
    let poll = [
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ("device_code", device_code.as_str()),
        ("client_id", id.as_str()),
    ];
    assert_eq!(
        h.token(&poll).await.json()["error"],
        "authorization_pending"
    );
    assert_eq!(h.token(&poll).await.json()["error"], "slow_down");

    let page = h
        .get(
            &format!("/auth/device?user_code={user_code}"),
            &h.session_cookie(),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Test Harness"));
    assert!(
        page.body.contains(&user_code),
        "the owner can compare codes"
    );
    assert!(
        page.body
            .contains("Only approve if you started this on your own device")
    );
    let done = h
        .post_form(
            "/auth/device",
            &h.session_cookie(),
            &[
                ("csrf_token", &h.csrf),
                ("user_code", &user_code),
                ("decision", "allow"),
                ("agent", "new"),
                ("agent_name", "Headless"),
            ],
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);

    let store = SqliteMcpStore::new(h.pool.clone());
    let hash = assay_auth::oidc_provider::token::hash_refresh_token(&device_code);
    store.record_poll(&hash, 0.0, 5).await.unwrap();
    let tok = h.token(&poll).await;
    assert_eq!(tok.status, StatusCode::OK, "{}", tok.body);
    let claims = verify_mcp_access_token(
        h.ctx.jwt.as_ref().unwrap(),
        RESOURCE,
        tok.json()["access_token"].as_str().unwrap(),
    )
    .unwrap();
    assert!(claims.sub.starts_with("did:web:identity.example.test:"));
    store.record_poll(&hash, 0.0, 5).await.unwrap();
    assert_eq!(
        h.token(&poll).await.json()["error"],
        "invalid_grant",
        "single use"
    );
}

async fn enrolled_by(h: &Harness, instance_id: &str) -> Option<String> {
    SqliteAgentIdentityStore::new(h.pool.clone())
        .get_instance(&h.user_id, instance_id)
        .await
        .unwrap()
        .unwrap()
        .enrolled_by
}

async fn forget_enroller(h: &Harness, instance_id: &str) {
    sqlx::query("UPDATE auth.agent_instances SET enrolled_by = NULL WHERE id = ?")
        .bind(instance_id)
        .execute(&h.pool)
        .await
        .unwrap();
}

async fn device_approve(h: &Harness, client_id: &str, agent: &[(&str, &str)]) -> String {
    let start = h
        .post_form(
            "/auth/device_authorization",
            "",
            &[("client_id", client_id), ("resource", RESOURCE)],
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let user_code = start.json()["user_code"].as_str().unwrap().to_string();
    let mut form = vec![
        ("csrf_token", h.csrf.as_str()),
        ("user_code", user_code.as_str()),
        ("decision", "allow"),
    ];
    form.extend_from_slice(agent);
    let done = h
        .post_form("/auth/device", &h.session_cookie(), &form)
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    sqlx::query_scalar("SELECT subject FROM auth.oidc_device_codes WHERE client_id = ?")
        .bind(client_id)
        .fetch_one(&h.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn every_oauth_stamp_or_binding_records_the_approving_user() {
    let h = harness().await;
    let jwt = h.ctx.jwt.as_ref().unwrap();
    let a = h.register_client().await;
    let first = h.code_flow(&a).await;
    let c =
        verify_mcp_access_token(jwt, RESOURCE, first["access_token"].as_str().unwrap()).unwrap();
    assert_eq!(
        enrolled_by(&h, &c.instance_id).await.as_deref(),
        Some(h.user_id.as_str()),
        "consent stamping"
    );

    forget_enroller(&h, &c.instance_id).await;
    let b = h.register_client().await;
    let redirect = h.approve(&b, &[("agent", &c.instance_id)]).await;
    assert_eq!(redirect.status, StatusCode::SEE_OTHER, "{}", redirect.body);
    assert_eq!(
        enrolled_by(&h, &c.instance_id).await.as_deref(),
        Some(h.user_id.as_str()),
        "consent binding an existing agent"
    );

    let d = h.register_client().await;
    let did = device_approve(&h, &d, &[("agent", "new"), ("agent_name", "Headless")]).await;
    let stamped = SqliteAgentIdentityStore::new(h.pool.clone())
        .get_instance_by_did(&did)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stamped.enrolled_by.as_deref(),
        Some(h.user_id.as_str()),
        "device stamping"
    );

    forget_enroller(&h, &c.instance_id).await;
    let e = h.register_client().await;
    device_approve(&h, &e, &[("agent", &c.instance_id)]).await;
    assert_eq!(
        enrolled_by(&h, &c.instance_id).await.as_deref(),
        Some(h.user_id.as_str()),
        "device binding an existing agent"
    );
}

#[tokio::test]
async fn signing_up_from_the_device_link_lands_on_the_approval_page_signed_in() {
    let h = harness().await;
    let id = h.register_client().await;
    let start = h
        .post_form(
            "/auth/device_authorization",
            "",
            &[("client_id", &id), ("resource", RESOURCE)],
        )
        .await;
    let user_code = start.json()["user_code"].as_str().unwrap().to_string();
    let device_url = format!("/auth/device?user_code={user_code}");

    let bounced = h.get(&device_url, "").await;
    assert_eq!(bounced.status, StatusCode::SEE_OTHER, "{}", bounced.body);
    let back = bounced.headers[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();
    assert!(back.starts_with("/auth/login?return_to="), "{back}");

    let code = "SIGN-UPDE-VICE-0001";
    h.ctx
        .users
        .create_signup_invite(&assay_auth::store::SignupInvite {
            code_hash: data_encoding::HEXLOWER.encode(&Sha256::digest(code.as_bytes())),
            created_at: 1.0,
            expires_at: None,
            used_by_user_id: None,
            used_at: None,
            created_by_tenant: None,
            sent_to_email: None,
            revoked_at: None,
        })
        .await
        .unwrap();
    let signup = h
        .send(
            Request::post("/api/v1/engine/auth/signup/start")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"invite_code": code, "display_name": "New Person"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(signup.status, StatusCode::OK, "{}", signup.body);
    let sid = signup
        .cookie("assay_session")
        .expect("sign-up sets a session");

    let page = h.get(&device_url, &format!("assay_session={sid}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(&user_code), "{}", page.body);
    assert!(
        page.body
            .contains("Only approve if you started this on your own device")
    );
}

#[tokio::test]
async fn device_verification_refuses_forged_csrf() {
    let h = harness().await;
    let id = h.register_client().await;
    let start = h
        .post_form("/auth/device_authorization", "", &[("client_id", &id)])
        .await;
    let user_code = start.json()["user_code"].as_str().unwrap().to_string();
    let r = h
        .post_form(
            "/auth/device",
            &h.session_cookie(),
            &[
                ("csrf_token", "forged"),
                ("user_code", &user_code),
                ("decision", "allow"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn metadata_document_client_is_fetched_validated_and_shown_by_domain() {
    let good = "https://client.example/oauth/mcp.json";
    let liar = "https://liar.example/oauth/mcp.json";
    let mut docs = HashMap::new();
    docs.insert(
        good.to_string(),
        json!({"client_id": good, "client_name": "Example Client", "redirect_uris": [CB]}),
    );
    docs.insert(
        liar.to_string(),
        json!({"client_id": good, "client_name": "Liar", "redirect_uris": [CB]}),
    );
    let h = harness_with(true, docs).await;
    let page = h.get(&h.authorize_url(good, ""), &h.session_cookie()).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("client.example"));
    let refused = h.get(&h.authorize_url(liar, ""), &h.session_cookie()).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------------
// Regression tests for the security review of the first cut.
// ---------------------------------------------------------------------

#[tokio::test]
async fn approval_is_bound_to_the_request_the_page_showed() {
    let h = harness().await;
    let trusted = h
        .register_named("Trusted", "https://trusted.example/cb")
        .await;
    let evil = h.register_named("Evil", "https://evil.example/cb").await;
    let res = format!("&resource={}", urlencoding(RESOURCE));
    let page_a = h
        .get(
            &h.authorize_url_to(&trusted, "https://trusted.example/cb", &res),
            &h.session_cookie(),
        )
        .await;
    let binding_a = binding(&page_a.cookie(RESUME).unwrap());
    assert!(page_a.body.contains(&binding_a));
    let page_b = h
        .get(
            &h.authorize_url_to(&evil, "https://evil.example/cb", &res),
            &h.session_cookie(),
        )
        .await;
    let resume_b = page_b.cookie(RESUME).unwrap();
    let cookies = format!("{}; {RESUME}={resume_b}", h.session_cookie());
    let r = h
        .post_form(
            "/auth/authorize/agent",
            &cookies,
            &[
                ("csrf_token", h.csrf.as_str()),
                ("decision", "allow"),
                ("request_binding", binding_a.as_str()),
                ("agent", "new"),
                ("agent_name", "Trusted"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(r.headers.get(header::LOCATION).is_none());
}

#[tokio::test]
async fn resume_cookie_is_host_prefixed_and_secure() {
    let h = harness().await;
    let id = h.register_client().await;
    let page = h.get(&h.authorize_url(&id, ""), &h.session_cookie()).await;
    let set = page.headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .to_string();
    assert!(set.starts_with("__Host-assay_oidc_resume="), "{set}");
    assert!(set.contains("Secure") && set.contains("Path=/") && !set.contains("Domain"));
}

#[tokio::test]
async fn user_consent_endpoint_refuses_dynamic_clients() {
    let h = harness().await;
    let evil = h.register_named("Evil", "https://evil.example/cb").await;
    let url = format!(
        "{}&scope={}",
        h.authorize_url_to(&evil, "https://evil.example/cb", ""),
        urlencoding("openid email profile")
    );
    let page = h.get(&url, &h.session_cookie()).await;
    let resume = page.cookie(RESUME).unwrap();
    let cookies = format!("{}; {RESUME}={resume}", h.session_cookie());
    let r = h
        .post_form(
            "/auth/authorize/consent",
            &cookies,
            &[
                ("csrf_token", h.csrf.as_str()),
                ("resume_token", resume.as_str()),
                ("decision", "allow"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(r.headers.get(header::LOCATION).is_none());
}

#[tokio::test]
async fn user_consent_is_bound_to_its_resume_token() {
    let h = harness().await;
    let mut c = assay_auth::oidc_provider::types::OidcClient::new("first_party", "First", 0.0);
    c.redirect_uris = vec!["https://first.example/cb".to_string()];
    h.ctx
        .oidc_provider
        .as_ref()
        .unwrap()
        .clients
        .create(&c)
        .await
        .unwrap();
    let url = format!(
        "{}&scope=openid",
        h.authorize_url_to("first_party", "https://first.example/cb", "")
    );
    let page = h.get(&url, &h.session_cookie()).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let resume = page.cookie(RESUME).unwrap();
    let cookies = format!("{}; {RESUME}={resume}", h.session_cookie());
    let post = |token: String| {
        let cookies = cookies.clone();
        let h = &h;
        async move {
            h.post_form(
                "/auth/authorize/consent",
                &cookies,
                &[
                    ("csrf_token", h.csrf.as_str()),
                    ("resume_token", token.as_str()),
                    ("decision", "allow"),
                ],
            )
            .await
        }
    };
    assert_eq!(
        post("stale".to_string()).await.status,
        StatusCode::BAD_REQUEST
    );
    let ok = post(resume.clone()).await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER, "{}", ok.body);
    assert_eq!(ok.location().host_str(), Some("first.example"));
}

#[tokio::test]
async fn unregistered_redirect_never_redirects_even_for_bad_response_type() {
    let h = harness().await;
    let id = h.register_client().await;
    let url = format!(
        "/auth/authorize?response_type=token&client_id={id}&redirect_uri={}",
        urlencoding("https://evil.example/phish")
    );
    let r = h.get(&url, "").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.headers.get(header::LOCATION).is_none());
}

#[tokio::test]
async fn dynamic_client_errors_redirect_only_for_a_signed_in_owner() {
    let h = harness().await;
    let evil = h.register_named("Evil", "https://evil.example/cb").await;
    let url = format!(
        "/auth/authorize?response_type=token&client_id={evil}&redirect_uri={}",
        urlencoding("https://evil.example/cb")
    );
    let anonymous = h.get(&url, "").await;
    assert_eq!(anonymous.status, StatusCode::BAD_REQUEST);
    assert!(anonymous.headers.get(header::LOCATION).is_none());
    let owner = h.get(&url, &h.session_cookie()).await;
    assert_eq!(owner.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn revoking_through_the_api_kills_refresh_even_after_reactivation() {
    let h = harness().await;
    let id = h.register_client().await;
    let first = h.code_flow(&id).await;
    let r1 = first["refresh_token"].as_str().unwrap().to_string();
    let claims = verify_mcp_access_token(
        h.ctx.jwt.as_ref().unwrap(),
        RESOURCE,
        first["access_token"].as_str().unwrap(),
    )
    .unwrap();
    for status in ["revoked", "active"] {
        let r = h
            .send(
                Request::post(format!(
                    "/api/agent-instances/{}/status",
                    claims.instance_id
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, h.session_cookie())
                .header("x-csrf-token", h.csrf.as_str())
                .body(Body::from(json!({ "status": status }).to_string()))
                .unwrap(),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{status}: {}", r.body);
    }
    let again = h
        .token(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &r1),
            ("client_id", &id),
        ])
        .await;
    assert_eq!(again.json()["error"], "invalid_grant", "{}", again.body);
}

#[test]
fn rate_limiter_keeps_each_keys_own_window_when_pruning() {
    let l = assay_auth::oidc_provider::mcp::RateLimiter::default();
    for _ in 0..20 {
        assert!(l.allow("dcr:1.2.3.4", 20, 3600.0, 0.0));
    }
    for i in 0..50_001 {
        l.allow(&format!("cimd:h{i}.evil.example"), 30, 60.0, 100.0);
    }
    l.allow("cimd:last.evil.example", 30, 60.0, 161.0);
    assert!(!l.allow("dcr:1.2.3.4", 20, 3600.0, 162.0));
}

#[tokio::test]
async fn metadata_document_clients_do_not_consume_registration_capacity() {
    let mut docs = HashMap::new();
    for i in 0..3 {
        let id = format!("https://h{i}.evil.example/c.json");
        docs.insert(
            id.clone(),
            json!({"client_id": id, "client_name": "x", "redirect_uris": ["https://evil.example/cb"]}),
        );
    }
    let h = harness_with(true, docs).await;
    for i in 0..3 {
        let id = format!("https://h{i}.evil.example/c.json");
        h.get(&h.authorize_url_to(&id, "https://evil.example/cb", ""), "")
            .await;
    }
    let store = SqliteMcpStore::new(h.pool.clone());
    assert_eq!(store.count_dcr_registrations().await.unwrap(), 0);
}

#[tokio::test]
async fn unused_registrations_expire_within_a_day_and_use_extends_them() {
    let h = harness().await;
    let id = h.register_client().await;
    let store = SqliteMcpStore::new(h.pool.clone());
    let fresh = store.get_registration(&id).await.unwrap().unwrap();
    assert!(fresh.expires_at - fresh.created_at <= 3600.0 + 1.0);
    h.code_flow(&id).await;
    let used = store.get_registration(&id).await.unwrap().unwrap();
    assert!(used.expires_at - used.created_at > 29.0 * 86_400.0);
}

#[tokio::test]
async fn trusted_ip_header_keys_the_registration_limit() {
    let h = harness().await;
    for _ in 0..20 {
        h.register(json!({"redirect_uris": [CB]})).await;
    }
    let other = h
        .send(
            Request::post("/auth/register")
                .header(header::CONTENT_TYPE, "application/json")
                .header("cf-connecting-ip", "192.0.2.44")
                .body(Body::from(json!({"redirect_uris": [CB]}).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(other.status, StatusCode::CREATED, "{}", other.body);
}

#[tokio::test]
async fn second_owner_can_connect_the_same_client() {
    let h = harness().await;
    let id = h.register_client().await;
    let first = h.code_flow(&id).await;
    h.add_owner("usr_second1", "sess_second", "csrf_second")
        .await;
    let url = h.authorize_url(&id, &format!("&resource={}", urlencoding(RESOURCE)));
    let page = h.get(&url, "assay_session=sess_second").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let resume = page.cookie(RESUME).unwrap();
    let cookies = format!("assay_session=sess_second; {RESUME}={resume}");
    let bound = binding(&resume);
    let r = h
        .post_form(
            "/auth/authorize/agent",
            &cookies,
            &[
                ("csrf_token", "csrf_second"),
                ("decision", "allow"),
                ("request_binding", bound.as_str()),
                ("agent", "new"),
                ("agent_name", "B"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let tok = h
        .token(&[
            ("grant_type", "authorization_code"),
            ("code", &r.query()["code"]),
            ("client_id", &id),
            ("code_verifier", VERIFIER),
        ])
        .await
        .json();
    let jwt = h.ctx.jwt.as_ref().unwrap();
    let a =
        verify_mcp_access_token(jwt, RESOURCE, first["access_token"].as_str().unwrap()).unwrap();
    let b = verify_mcp_access_token(jwt, RESOURCE, tok["access_token"].as_str().unwrap()).unwrap();
    assert_eq!(b.tenant_id, "usr_second1");
    assert_ne!(a.blueprint_id, b.blueprint_id);
}

#[tokio::test]
async fn dynamic_client_without_registration_row_still_gets_agent_consent() {
    let h = harness().await;
    let evil = h.register_named("Evil", "https://evil.example/cb").await;
    sqlx::query("DELETE FROM auth.oidc_client_registrations")
        .execute(&h.pool)
        .await
        .unwrap();
    let url = format!(
        "{}&scope={}",
        h.authorize_url_to(&evil, "https://evil.example/cb", ""),
        urlencoding("openid email")
    );
    let page = h.get(&url, &h.session_cookie()).await;
    assert!(page.body.contains("/authorize/agent"), "{}", page.body);
    assert!(!page.body.contains("/authorize/consent"));
}

#[tokio::test]
async fn refresh_rotation_revoke_succeeds_once() {
    let h = harness().await;
    let id = h.register_client().await;
    let tok = h.code_flow(&id).await;
    let hash = assay_auth::oidc_provider::token::hash_refresh_token(
        tok["refresh_token"].as_str().unwrap(),
    );
    let store = SqliteOidcRefreshStore::new(h.pool.clone());
    assert!(store.revoke(&hash).await.unwrap());
    assert!(
        !store.revoke(&hash).await.unwrap(),
        "second rotation must lose"
    );
}

#[tokio::test]
async fn public_client_cannot_introspect_another_clients_token() {
    let h = harness().await;
    let a = h.register_client().await;
    let b = h.register_client().await;
    let tok = h.code_flow(&a).await;
    let access = tok["refresh_token"].as_str().unwrap().to_string();
    let introspect = |id: String| {
        let access = access.clone();
        let h = &h;
        async move {
            let basic = data_encoding::BASE64.encode(format!("{id}:").as_bytes());
            h.send(
                Request::post("/auth/introspect")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::AUTHORIZATION, format!("Basic {basic}"))
                    .body(Body::from(format!("token={access}")))
                    .unwrap(),
            )
            .await
            .json()
        }
    };
    assert_eq!(introspect(b).await["active"], false);
    assert_eq!(introspect(a).await["active"], true);
}

fn mcp_of(h: &Harness) -> &McpProvider {
    h.ctx.oidc_provider.as_ref().unwrap().mcp.as_ref().unwrap()
}

fn flood_docs(n: usize) -> HashMap<String, Value> {
    let mut docs = HashMap::new();
    for i in 0..n {
        let id = format!("https://h{i}.flood.example/c.json");
        docs.insert(
            id.clone(),
            json!({"client_id": id, "client_name": "x", "redirect_uris": [CB]}),
        );
    }
    docs.insert(
        "https://good.example/c.json".to_string(),
        json!({"client_id": "https://good.example/c.json", "client_name": "Good", "redirect_uris": [CB]}),
    );
    docs
}

impl Harness {
    async fn get_as(&self, uri: &str, cookies: &str, ip: &str) -> Reply {
        self.send(
            Request::get(uri)
                .header(header::COOKIE, cookies)
                .header("cf-connecting-ip", ip)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }
}

const GOOD: &str = "https://good.example/c.json";

#[tokio::test]
async fn cimd_global_budget_caps_first_fetches_across_callers() {
    let h = harness_with(true, flood_docs(140)).await;
    for i in 0..120 {
        let ip = format!("198.51.100.{}", i / 20);
        let id = format!("https://h{i}.flood.example/c.json");
        h.get_as(&h.authorize_url_to(&id, CB, ""), "", &ip).await;
    }
    let refused = h
        .get_as(&h.authorize_url_to(GOOD, CB, ""), "", "203.0.113.200")
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
}

#[tokio::test]
async fn owner_connects_an_uncached_client_during_an_anonymous_flood() {
    let h = harness_with(true, flood_docs(125)).await;
    for i in 0..125 {
        let id = format!("https://h{i}.flood.example/c.json");
        h.get(&h.authorize_url_to(&id, CB, ""), "").await;
    }
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth.oidc_client_registrations")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert!(rows <= 20, "one anonymous caller fetched {rows} documents");
    let owner = h
        .get(&h.authorize_url_to(GOOD, CB, ""), &h.session_cookie())
        .await;
    assert_eq!(owner.status, StatusCode::OK, "{}", owner.body);
}

async fn cache_good_then_expire(h: &Harness) {
    let first = h.get(&h.authorize_url_to(GOOD, CB, ""), "").await;
    assert_eq!(first.status, StatusCode::SEE_OTHER, "{}", first.body);
    let store = SqliteMcpStore::new(h.pool.clone());
    let mut reg = store.get_registration(GOOD).await.unwrap().unwrap();
    reg.expires_at = 1.0;
    store.put_registration(&reg).await.unwrap();
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

async fn expire_good_at(h: &Harness, at: f64) {
    let store = SqliteMcpStore::new(h.pool.clone());
    let mut reg = store.get_registration(GOOD).await.unwrap().unwrap();
    reg.expires_at = at;
    store.put_registration(&reg).await.unwrap();
}

fn hold_refresh_bucket(h: &Harness) {
    for _ in 0..40 {
        mcp_of(h)
            .limiter
            .allow("cimd:refresh-host:good.example", 30, 60.0, now());
    }
}

#[tokio::test]
async fn known_client_is_served_stale_when_its_refresh_is_refused() {
    let h = harness_with(true, flood_docs(0)).await;
    cache_good_then_expire(&h).await;
    let expired = now() - 60.0;
    expire_good_at(&h, expired).await;
    hold_refresh_bucket(&h);
    let r = h.get(&h.authorize_url_to(GOOD, CB, ""), "").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let reg = SqliteMcpStore::new(h.pool.clone())
        .get_registration(GOOD)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reg.expires_at, expired, "served from cache, not refetched");
}

#[tokio::test]
async fn stale_serving_stops_an_hour_past_expiry() {
    let h = harness_with(true, flood_docs(0)).await;
    cache_good_then_expire(&h).await;
    expire_good_at(&h, now() - 2.0 * 3600.0).await;
    hold_refresh_bucket(&h);
    let r = h.get(&h.authorize_url_to(GOOD, CB, ""), "").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
}

#[tokio::test]
async fn refreshes_do_not_draw_on_the_first_fetch_budget() {
    let h = harness_with(true, flood_docs(0)).await;
    cache_good_then_expire(&h).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    for key in ["cimd:new:anon:*", "cimd:new:user:*"] {
        for _ in 0..200 {
            mcp_of(&h).limiter.allow(key, 120, 60.0, now);
        }
    }
    h.get(&h.authorize_url_to(GOOD, CB, ""), "").await;
    let reg = SqliteMcpStore::new(h.pool.clone())
        .get_registration(GOOD)
        .await
        .unwrap()
        .unwrap();
    assert!(reg.expires_at > now, "the document was refetched");
}

#[tokio::test]
async fn anonymous_requests_never_redirect_to_a_dynamic_client() {
    let h = harness().await;
    let evil = h.register_named("Evil", "https://evil.example/cb").await;
    let base = h.authorize_url_to(&evil, "https://evil.example/cb", "");
    let variants = [
        base.replace("response_type=code", "response_type=token"),
        format!("{base}&resource=https%3A%2F%2Fother.example%2F"),
        format!("{base}&scope=nonsense"),
        format!(
            "/auth/authorize?response_type=code&client_id={evil}&redirect_uri={}",
            urlencoding("https://evil.example/cb")
        ),
        format!("{base}&prompt=none"),
        base.clone(),
    ];
    for (i, url) in variants.iter().enumerate() {
        for cookie in ["", "assay_session=not-a-session"] {
            let r = h.get(url, cookie).await;
            if let Some(loc) = r.headers.get(header::LOCATION) {
                let target = Url::parse("https://auth.example.com")
                    .unwrap()
                    .join(loc.to_str().unwrap())
                    .unwrap();
                assert_eq!(
                    target.host_str(),
                    Some("auth.example.com"),
                    "variant {i} redirected to the client"
                );
            }
        }
    }
}

#[tokio::test]
async fn sweep_removes_every_expired_registration_in_batches() {
    let h = harness().await;
    let mut ids = Vec::new();
    for _ in 0..5 {
        ids.push(h.register_client().await);
    }
    sqlx::query("UPDATE auth.oidc_client_registrations SET expires_at = 1")
        .execute(&h.pool)
        .await
        .unwrap();
    let provider = h.ctx.oidc_provider.as_ref().unwrap();
    let removed = assay_auth::oidc_provider::mcp::sweep_expired(provider, 2)
        .await
        .unwrap();
    assert_eq!(removed, 5);
    for id in ids {
        assert!(provider.clients.get(&id).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn device_authorization_has_a_global_cap() {
    let h = harness().await;
    let id = h.register_client().await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    for _ in 0..600 {
        mcp_of(&h).limiter.allow("device:*", 600, 600.0, now);
    }
    let r = h
        .post_form("/auth/device_authorization", "", &[("client_id", &id)])
        .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
}

#[tokio::test]
async fn plain_http_issuer_uses_a_plain_resume_cookie_that_still_works() {
    let h = harness_opts(
        true,
        HashMap::new(),
        Opts {
            plain_http: true,
            ..Opts::default()
        },
    )
    .await;
    let id = h.register_client().await;
    let page = h.get(&h.authorize_url(&id, ""), &h.session_cookie()).await;
    let set = page.headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .to_string();
    assert!(set.starts_with("assay_oidc_resume="), "{set}");
    assert!(!set.contains("Secure"));
    let resume = page.cookie("assay_oidc_resume").unwrap();
    let cookies = format!("{}; assay_oidc_resume={resume}", h.session_cookie());
    let bound = binding(&resume);
    let r = h
        .post_form(
            "/auth/authorize/agent",
            &cookies,
            &[
                ("csrf_token", h.csrf.as_str()),
                ("decision", "allow"),
                ("request_binding", bound.as_str()),
                ("agent_name", "Plain"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
}

#[tokio::test]
async fn full_registry_evicts_the_oldest_unused_registration() {
    let h = harness_opts(
        true,
        HashMap::new(),
        Opts {
            max_registrations: Some(2),
            ..Opts::default()
        },
    )
    .await;
    let oldest = h.register_client().await;
    let used = h.register_client().await;
    h.code_flow(&used).await;
    let third = h.register(json!({"redirect_uris": [CB]})).await;
    assert_eq!(third.status, StatusCode::CREATED, "{}", third.body);
    let provider = h.ctx.oidc_provider.as_ref().unwrap();
    assert!(provider.clients.get(&oldest).await.unwrap().is_none());
    assert!(provider.clients.get(&used).await.unwrap().is_some());
}

#[tokio::test]
async fn full_registry_of_clients_in_use_refuses() {
    let h = harness_opts(
        true,
        HashMap::new(),
        Opts {
            max_registrations: Some(1),
            ..Opts::default()
        },
    )
    .await;
    let used = h.register_client().await;
    h.code_flow(&used).await;
    let r = h.register(json!({"redirect_uris": [CB]})).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
}

#[tokio::test]
async fn revoke_reports_failure_when_sessions_survive() {
    let h = harness_opts(
        true,
        HashMap::new(),
        Opts {
            failing_refresh_revoke: true,
            ..Opts::default()
        },
    )
    .await;
    let id = h.register_client().await;
    let tok = h.code_flow(&id).await;
    let claims = verify_mcp_access_token(
        h.ctx.jwt.as_ref().unwrap(),
        RESOURCE,
        tok["access_token"].as_str().unwrap(),
    )
    .unwrap();
    let r = h
        .send(
            Request::post(format!(
                "/api/agent-instances/{}/status",
                claims.instance_id
            ))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, h.session_cookie())
            .header("x-csrf-token", h.csrf.as_str())
            .body(Body::from(json!({ "status": "revoked" }).to_string()))
            .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.body);
}

// ---------------------------------------------------------------------
// Round 3 regression tests.
// ---------------------------------------------------------------------

const ROT: &str = "https://rot.example/c.json";
static ROTATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const APP: &str = "https://app.example/c.json";

fn cimd_docs() -> HashMap<String, Value> {
    let mut d = flood_docs(140);
    d.insert(
        APP.into(),
        json!({"client_id": APP, "client_name": "App",
               "redirect_uris": ["http://127.0.0.1/callback"],
               "grant_types": ["authorization_code", "refresh_token"]}),
    );
    d.insert(
        ROT.into(),
        json!({"client_id": ROT, "client_name": "Rot", "redirect_uris": ["https://old.rot.example/cb"]}),
    );
    d
}

#[tokio::test]
async fn sweep_keeps_cache_expired_metadata_clients_and_refresh_works() {
    let h = harness_with(true, cimd_docs()).await;
    let tok = h.code_flow(APP).await;
    let rt = tok["refresh_token"].as_str().unwrap().to_string();
    sqlx::query("UPDATE auth.oidc_client_registrations SET expires_at = 1")
        .execute(&h.pool)
        .await
        .unwrap();
    let provider = h.ctx.oidc_provider.as_ref().unwrap();
    assay_auth::oidc_provider::mcp::sweep_expired(provider, 500)
        .await
        .unwrap();
    assert!(provider.clients.get(APP).await.unwrap().is_some());
    let r = h
        .token(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &rt),
            ("client_id", APP),
        ])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn sweep_forgets_metadata_clients_idle_for_thirty_days() {
    let h = harness_with(true, cimd_docs()).await;
    h.code_flow(APP).await;
    sqlx::query("UPDATE auth.oidc_client_registrations SET expires_at = 1, last_used_at = 1")
        .execute(&h.pool)
        .await
        .unwrap();
    let provider = h.ctx.oidc_provider.as_ref().unwrap();
    assay_auth::oidc_provider::mcp::sweep_expired(provider, 500)
        .await
        .unwrap();
    assert!(provider.clients.get(APP).await.unwrap().is_none());
}

#[tokio::test]
async fn six_anonymous_addresses_do_not_block_an_owners_first_fetch() {
    let h = harness_with(true, flood_docs(140)).await;
    for i in 0..120 {
        let ip = format!("198.51.100.{}", i / 20);
        let id = format!("https://h{i}.flood.example/c.json");
        h.get_as(&h.authorize_url_to(&id, CB, ""), "", &ip).await;
    }
    let owner = h
        .get_as(
            &h.authorize_url_to(GOOD, CB, ""),
            &h.session_cookie(),
            "203.0.113.9",
        )
        .await;
    assert_eq!(owner.status, StatusCode::OK, "{}", owner.body);
}

#[tokio::test]
async fn one_address_cannot_hold_a_hosts_bucket() {
    let h = harness_with(true, flood_docs(0)).await;
    for i in 0..60 {
        let id = format!("https://good.example/nope{i}.json");
        h.get_as(&h.authorize_url_to(&id, CB, ""), "", "198.51.100.7")
            .await;
    }
    let owner = h
        .get_as(
            &h.authorize_url_to(GOOD, CB, ""),
            &h.session_cookie(),
            "203.0.113.9",
        )
        .await;
    assert_eq!(owner.status, StatusCode::OK, "{}", owner.body);
}

#[tokio::test]
async fn delisted_redirect_stops_working_after_a_document_rotation() {
    let h = harness_with(true, cimd_docs()).await;
    let old = "https://old.rot.example/cb";
    let first = h
        .get(&h.authorize_url_to(ROT, old, ""), &h.session_cookie())
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    ROTATED.store(true, std::sync::atomic::Ordering::SeqCst);
    sqlx::query("UPDATE auth.oidc_client_registrations SET expires_at = ?")
        .bind(now() - 365.0 * 86_400.0)
        .execute(&h.pool)
        .await
        .unwrap();
    for i in 0..40 {
        let id = format!("https://rot.example/nope{i}.json");
        h.get_as(&h.authorize_url_to(&id, CB, ""), "", "198.51.100.7")
            .await;
    }
    let r = h
        .get(&h.authorize_url_to(ROT, old, ""), &h.session_cookie())
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
}

#[tokio::test]
async fn marking_used_never_revives_a_deleted_registration() {
    let h = harness().await;
    let id = h.register_client().await;
    sqlx::query("DELETE FROM auth.oidc_client_registrations")
        .execute(&h.pool)
        .await
        .unwrap();
    let provider = h.ctx.oidc_provider.as_ref().unwrap();
    assay_auth::oidc_provider::mcp::mark_used(provider, &id)
        .await
        .unwrap();
    assert!(
        SqliteMcpStore::new(h.pool.clone())
            .get_registration(&id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn refreshes_have_their_own_host_bucket() {
    let h = harness_with(true, flood_docs(0)).await;
    cache_good_then_expire(&h).await;
    expire_good_at(&h, now() - 60.0).await;
    for _ in 0..40 {
        mcp_of(&h)
            .limiter
            .allow("cimd:host:good.example", 30, 60.0, now());
    }
    h.get(&h.authorize_url_to(GOOD, CB, ""), "").await;
    let reg = SqliteMcpStore::new(h.pool.clone())
        .get_registration(GOOD)
        .await
        .unwrap()
        .unwrap();
    assert!(
        reg.expires_at > now(),
        "refetched despite a full first-fetch host bucket"
    );
}

#[tokio::test]
async fn touching_a_missing_registration_creates_nothing() {
    let h = harness().await;
    let store = SqliteMcpStore::new(h.pool.clone());
    store
        .mark_registration_used("dcr_ghost", now(), now() + 60.0)
        .await
        .unwrap();
    assert!(store.get_registration("dcr_ghost").await.unwrap().is_none());
}

// ---------------------------------------------------------------------
// Round 4 regression tests.
// ---------------------------------------------------------------------

const EVIL: &str = "https://evil.example/c.json";
static EVIL_GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn set_exp(h: &Harness, id: &str, at: f64) {
    sqlx::query("UPDATE auth.oidc_client_registrations SET expires_at = ? WHERE client_id = ?")
        .bind(at)
        .bind(id)
        .execute(&h.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_dead_document_cannot_drain_refreshes_for_clients_in_use() {
    let mut docs = cimd_docs();
    docs.insert(
        EVIL.into(),
        json!({"client_id": EVIL, "client_name": "E", "redirect_uris": [CB]}),
    );
    let h = harness_with(true, docs).await;
    let tok = h.code_flow(APP).await;
    let rt = tok["refresh_token"].as_str().unwrap().to_string();
    h.get_as(&h.authorize_url_to(EVIL, CB, ""), "", "198.51.100.7")
        .await;
    EVIL_GONE.store(true, std::sync::atomic::Ordering::SeqCst);
    set_exp(&h, EVIL, now() - 1.0).await;
    for _ in 0..300 {
        h.get_as(&h.authorize_url_to(EVIL, CB, ""), "", "198.51.100.7")
            .await;
    }
    set_exp(&h, APP, now() - 3660.0).await;
    let r = h
        .token(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &rt),
            ("client_id", APP),
        ])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn never_used_metadata_rows_go_an_hour_after_cache_expiry() {
    let h = harness_with(true, flood_docs(10)).await;
    for i in 0..10 {
        let id = format!("https://h{i}.flood.example/c.json");
        h.get_as(&h.authorize_url_to(&id, CB, ""), "", "198.51.100.7")
            .await;
    }
    sqlx::query("UPDATE auth.oidc_client_registrations SET expires_at = ?")
        .bind(now() - 2.0 * 3600.0)
        .execute(&h.pool)
        .await
        .unwrap();
    let provider = h.ctx.oidc_provider.as_ref().unwrap();
    let removed = assay_auth::oidc_provider::mcp::sweep_expired(provider, 500)
        .await
        .unwrap();
    assert_eq!(removed, 10);
}

#[tokio::test]
async fn refetching_a_document_does_not_reset_its_use_clock() {
    let h = harness_with(true, flood_docs(0)).await;
    h.get(&h.authorize_url_to(GOOD, CB, ""), "").await;
    let past = now() - 1000.0;
    sqlx::query(
        "UPDATE auth.oidc_client_registrations SET created_at = ?, last_used_at = ?, expires_at = ?",
    )
    .bind(past)
    .bind(past)
    .bind(now() - 10.0)
    .execute(&h.pool)
    .await
    .unwrap();
    h.get(&h.authorize_url_to(GOOD, CB, ""), "").await;
    let reg = SqliteMcpStore::new(h.pool.clone())
        .get_registration(GOOD)
        .await
        .unwrap()
        .unwrap();
    assert!(reg.expires_at > now(), "refetched");
    assert_eq!(reg.last_used_at, past);
    assert_eq!(reg.created_at, past);
}

#[tokio::test]
async fn no_live_refresh_token_outlives_its_metadata_client() {
    let h = harness_with(true, cimd_docs()).await;
    let tok = h.code_flow(APP).await;
    let rt1 = tok["refresh_token"].as_str().unwrap().to_string();
    sqlx::query(
        "UPDATE auth.oidc_client_registrations SET last_used_at = last_used_at - 3000 WHERE client_id = ?",
    )
    .bind(APP)
    .execute(&h.pool)
    .await
    .unwrap();
    let r = h
        .token(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &rt1),
            ("client_id", APP),
        ])
        .await;
    let rt2 = r.json()["refresh_token"].as_str().unwrap().to_string();
    let shift = 30.0 * 86_400.0 - 2940.0;
    sqlx::query(
        "UPDATE auth.oidc_client_registrations SET last_used_at = last_used_at - ?, created_at = created_at - ?",
    )
    .bind(shift)
    .bind(shift)
    .execute(&h.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE auth.oidc_refresh_tokens SET expires_at = expires_at - ?, issued_at = issued_at - ?",
    )
    .bind(shift)
    .bind(shift)
    .execute(&h.pool)
    .await
    .unwrap();
    let provider = h.ctx.oidc_provider.as_ref().unwrap();
    assay_auth::oidc_provider::mcp::sweep_expired(provider, 500)
        .await
        .unwrap();
    let r = h
        .token(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &rt2),
            ("client_id", APP),
        ])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

/// A cached metadata-document client whose cache has expired; `used`
/// marks it as having issued a token.
async fn seed_cimd(h: &Harness, id: &str, used: bool, expires_at: f64) {
    let provider = h.ctx.oidc_provider.as_ref().unwrap();
    let mut c = assay_auth::oidc_provider::types::OidcClient::new(id, "Seeded", 0.0);
    c.redirect_uris = vec![CB.to_string()];
    c.token_endpoint_auth_method = assay_auth::oidc_provider::types::TokenAuthMethod::None;
    provider.clients.create(&c).await.unwrap();
    let created = now() - 5000.0;
    SqliteMcpStore::new(h.pool.clone())
        .put_registration(&assay_auth::oidc_provider::mcp::ClientRegistration {
            client_id: id.to_string(),
            kind: "cimd".to_string(),
            created_at: created,
            last_used_at: if used { created + 1.0 } else { created },
            expires_at,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn one_dead_document_cannot_exhaust_its_hosts_refresh_bucket() {
    let mut docs = HashMap::new();
    let live = "https://shared.example/live.json";
    docs.insert(
        live.to_string(),
        json!({"client_id": live, "client_name": "Live", "redirect_uris": [CB]}),
    );
    let h = harness_with(true, docs).await;
    let dead = "https://shared.example/dead.json";
    seed_cimd(&h, dead, false, now() - 1.0).await;
    seed_cimd(&h, live, true, now() - 3660.0).await;
    for _ in 0..40 {
        h.get(&h.authorize_url_to(dead, CB, ""), "").await;
    }
    let r = h.get(&h.authorize_url_to(live, CB, ""), "").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
}

#[tokio::test]
async fn never_used_documents_cannot_drain_refreshes_for_used_clients() {
    let h = harness_with(true, cimd_docs()).await;
    let tok = h.code_flow(APP).await;
    let rt = tok["refresh_token"].as_str().unwrap().to_string();
    for i in 0..130 {
        let id = format!("https://d{i}.dead.example/c.json");
        seed_cimd(&h, &id, false, now() - 1.0).await;
        for _ in 0..2 {
            h.get(&h.authorize_url_to(&id, CB, ""), "").await;
        }
    }
    set_exp(&h, APP, now() - 3660.0).await;
    let r = h
        .token(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &rt),
            ("client_id", APP),
        ])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

// ---------------------------------------------------------------------
// Round 5 regression tests.
// ---------------------------------------------------------------------

#[tokio::test]
async fn never_used_rows_age_out_from_creation_despite_refreshes() {
    let h = harness_with(true, HashMap::new()).await;
    let old = "https://old.never.example/c.json";
    let young = "https://young.never.example/c.json";
    seed_cimd(&h, old, false, now() + 3600.0).await;
    seed_cimd(&h, young, false, now() + 3600.0).await;
    for (id, age) in [(old, 2.0 * 86_400.0), (young, 86_400.0)] {
        let born = now() - age;
        sqlx::query(
            "UPDATE auth.oidc_client_registrations SET created_at = ?, last_used_at = ? WHERE client_id = ?",
        )
        .bind(born)
        .bind(born)
        .bind(id)
        .execute(&h.pool)
        .await
        .unwrap();
    }
    let provider = h.ctx.oidc_provider.as_ref().unwrap();
    assay_auth::oidc_provider::mcp::sweep_expired(provider, 500)
        .await
        .unwrap();
    assert!(provider.clients.get(old).await.unwrap().is_none());
    assert!(provider.clients.get(young).await.unwrap().is_some());
}

#[tokio::test]
async fn recording_use_writes_at_most_hourly() {
    let h = harness().await;
    let id = h.register_client().await;
    h.code_flow(&id).await;
    let store = SqliteMcpStore::new(h.pool.clone());
    let provider = h.ctx.oidc_provider.as_ref().unwrap();
    let first = store.get_registration(&id).await.unwrap().unwrap();
    assay_auth::oidc_provider::mcp::mark_used(provider, &id)
        .await
        .unwrap();
    let again = store.get_registration(&id).await.unwrap().unwrap();
    assert_eq!(
        again.last_used_at, first.last_used_at,
        "no write within the hour"
    );
    sqlx::query("UPDATE auth.oidc_client_registrations SET last_used_at = ? WHERE client_id = ?")
        .bind(now() - 4000.0)
        .bind(&id)
        .execute(&h.pool)
        .await
        .unwrap();
    assay_auth::oidc_provider::mcp::mark_used(provider, &id)
        .await
        .unwrap();
    let later = store.get_registration(&id).await.unwrap().unwrap();
    assert!(later.last_used_at > now() - 60.0, "written after the hour");
}
