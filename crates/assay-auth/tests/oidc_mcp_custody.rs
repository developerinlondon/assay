//! Binding an existing agent to an MCP client through OAuth consent. An
//! agent that holds its own key moves to engine custody only when its
//! owner confirms, and the move kills every key it held.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-oidc-provider",
    feature = "auth-jwt",
    feature = "auth-session"
))]

mod common;
#[path = "lifecycle/lab.rs"]
mod lab;

use std::net::SocketAddr;
use std::sync::Arc;

use assay_auth::AuthCtx;
use assay_auth::jwt::{JwtConfig, generate_ephemeral_ed25519};
use assay_auth::oidc_provider::OidcProviderConfig;
use assay_auth::oidc_provider::mcp::grant::verify_mcp_access_token;
use assay_auth::oidc_provider::mcp::{McpConfig, McpProvider, SqliteMcpStore};
use assay_auth::oidc_provider::store::*;
use assay_auth::store::{SqliteAgentIdentityStore, SqliteSessionStore, SqliteUserStore};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, FromRef};
use axum::http::{Request, StatusCode, header};
use lab::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const ISSUER: &str = "https://auth.example.com/auth";
const RESOURCE: &str = "https://agentid.example/mcp";
const VERIFIER: &str = "verifier-verifier-verifier-verifier-verifier-0123";
const CB: &str = "http://127.0.0.1:53999/callback";
const RESUME: &str = "__Host-assay_oidc_resume";

#[derive(Clone)]
struct State {
    auth: AuthCtx,
}

impl FromRef<State> for AuthCtx {
    fn from_ref(s: &State) -> Self {
        s.auth.clone()
    }
}

impl FromRef<State> for assay_auth::state::AdminApiKeys {
    fn from_ref(_: &State) -> Self {
        assay_auth::state::AdminApiKeys::from_keys([ADMIN_KEY])
    }
}

async fn mcp_lab() -> Lab {
    mcp_lab_with(false).await
}

/// With a console store, so tenant roles and suspension apply.
async fn mcp_lab_console() -> Lab {
    let mut l = mcp_lab_with(false).await;
    l.ctx = l
        .ctx
        .clone()
        .with_console(assay_auth::console::SqliteConsoleStore::new(l.pool.clone()).into_dyn());
    l.app = Router::new()
        .nest("/auth", assay_auth::oidc_provider::spec_router::<State>())
        .nest("/api", assay_auth::agent_identity::router::<State>())
        .with_state(State {
            auth: l.ctx.clone(),
        });
    l
}

/// Refresh store whose writes fail, so token issuance fails after the
/// code was accepted.
struct BrokenRefresh(Arc<dyn assay_auth::oidc_provider::OidcRefreshStore>);

#[async_trait::async_trait]
impl assay_auth::oidc_provider::OidcRefreshStore for BrokenRefresh {
    async fn create(&self, _: &assay_auth::oidc_provider::RefreshToken) -> anyhow::Result<()> {
        Err(anyhow::anyhow!("store down"))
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
    async fn revoke_for_user(&self, u: &str) -> anyhow::Result<u64> {
        self.0.revoke_for_user(u).await
    }
}

async fn mcp_lab_with(broken_refresh: bool) -> Lab {
    let pool = common::setup_sqlite().await;
    let refresh = SqliteOidcRefreshStore::new(pool.clone()).into_dyn();
    let refresh: Arc<dyn assay_auth::oidc_provider::OidcRefreshStore> = if broken_refresh {
        Arc::new(BrokenRefresh(refresh))
    } else {
        refresh
    };
    let jwt = JwtConfig::new(ISSUER.to_string(), vec!["engine".to_string()]);
    jwt.set_active(generate_ephemeral_ed25519("k1").unwrap(), Vec::new());
    let provider = OidcProviderConfig::new(
        ISSUER,
        url::Url::parse(ISSUER).unwrap(),
        SqliteOidcClientStore::new(pool.clone()).into_dyn(),
        SqliteOidcUpstreamStore::new(pool.clone()).into_dyn(),
        SqliteOidcCodeStore::new(pool.clone()).into_dyn(),
        refresh,
        SqliteOidcSessionStore::new(pool.clone()).into_dyn(),
        SqliteOidcConsentStore::new(pool.clone()).into_dyn(),
        SqliteOidcUpstreamStateStore::new(pool.clone()).into_dyn(),
    )
    .with_mcp(McpProvider::new(
        McpConfig::new(RESOURCE),
        SqliteMcpStore::new(pool.clone()).into_dyn(),
    ));
    let users = Arc::new(SqliteUserStore::new(pool.clone()));
    let sessions = Arc::new(SqliteSessionStore::new(pool.clone()));
    add_user(users.as_ref(), sessions.as_ref(), OWNER).await;
    add_user(users.as_ref(), sessions.as_ref(), STRANGER).await;
    let ctx = AuthCtx::new(users, sessions)
        .with_jwt(jwt)
        .with_agent_identity(Arc::new(SqliteAgentIdentityStore::new(pool.clone())))
        .with_oidc_provider(provider);
    let app = Router::new()
        .nest("/auth", assay_auth::oidc_provider::spec_router::<State>())
        .nest("/api", assay_auth::agent_identity::router::<State>())
        .with_state(State { auth: ctx.clone() });
    Lab {
        app,
        ctx,
        pool,
        #[cfg(feature = "backend-postgres")]
        pg: None,
    }
}

struct Page {
    status: StatusCode,
    location: Option<url::Url>,
    resume: Option<String>,
    body: String,
}

async fn send(l: &Lab, mut req: Request<Body>) -> Page {
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let resp = l.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .and_then(|v| url::Url::parse(v.to_str().ok()?).ok());
    let resume = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| v.strip_prefix(&format!("{RESUME}=")))
        .map(|v| v.split(';').next().unwrap().to_string());
    let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    Page {
        status,
        location,
        resume,
        body: String::from_utf8_lossy(&body).to_string(),
    }
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn register(l: &Lab) -> String {
    let body = json!({
        "client_name": "Example App",
        "redirect_uris": [CB],
        "grant_types": ["authorization_code", "refresh_token",
                        "urn:ietf:params:oauth:grant-type:device_code"],
    });
    let r = send(
        l,
        Request::post("/auth/register")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    serde_json::from_str::<Value>(&r.body).unwrap()["client_id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// The consent page `owner` sees for `client`, and its resume cookie.
async fn consent_page(l: &Lab, owner: &str, client: &str) -> Page {
    let challenge = data_encoding::BASE64URL_NOPAD.encode(&Sha256::digest(VERIFIER.as_bytes()));
    let url = format!(
        "/auth/authorize?response_type=code&client_id={}&redirect_uri={}&state=st1\
         &code_challenge={challenge}&code_challenge_method=S256&resource={}",
        enc(client),
        enc(CB),
        enc(RESOURCE),
    );
    let page = send(
        l,
        Request::get(url)
            .header(header::COOKIE, format!("assay_session=sess_{owner}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page
}

/// Render the consent page for `owner`, then approve it with `agent`.
async fn approve(l: &Lab, owner: &str, client: &str, agent: &[(&str, &str)]) -> Page {
    let resume = consent_page(l, owner, client)
        .await
        .resume
        .expect("resume cookie");
    let binding = data_encoding::HEXLOWER.encode(&Sha256::digest(resume.as_bytes()));
    let csrf = format!("csrf_{owner}");
    let mut form = vec![
        ("csrf_token", csrf.as_str()),
        ("decision", "allow"),
        ("request_binding", binding.as_str()),
    ];
    form.extend_from_slice(agent);
    let cookie = format!("assay_session=sess_{owner}; {RESUME}={resume}");
    send(l, form_post("/auth/authorize/agent", &cookie, &form)).await
}

fn form_post(uri: &str, cookie: &str, form: &[(&str, &str)]) -> Request<Body> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    Request::post(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, cookie)
        .body(Body::from(body))
        .unwrap()
}

async fn token_for_code(l: &Lab, client: &str, code: &str) -> Page {
    send(
        l,
        form_post(
            "/auth/token",
            "",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", client),
                ("code_verifier", VERIFIER),
                ("resource", RESOURCE),
            ],
        ),
    )
    .await
}

fn code_of(redirect: &Page) -> String {
    redirect
        .location
        .as_ref()
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .to_string()
}

/// Redeem the authorization code; returns the MCP token's subject DID.
async fn redeem(l: &Lab, client: &str, redirect: &Page) -> String {
    assert_eq!(redirect.status, StatusCode::SEE_OTHER, "{}", redirect.body);
    let code = code_of(redirect);
    let r = token_for_code(l, client, &code).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let token: Value = serde_json::from_str(&r.body).unwrap();
    verify_mcp_access_token(
        l.ctx.jwt.as_ref().unwrap(),
        RESOURCE,
        token["access_token"].as_str().unwrap(),
    )
    .unwrap()
    .sub
}

async fn record(l: &Lab, id: &str) -> Value {
    l.call(
        "GET",
        &format!("/api/agent-instances/{id}"),
        Auth::Session(OWNER),
        None,
    )
    .await
    .body
}

/// A machine token without the `agent_key` claim, as issued before keys
/// were tracked.
fn keyless_token(l: &Lab, rec: &Value, iat: i64) -> String {
    let jwt = l.ctx.jwt.as_ref().unwrap();
    jwt.issue(&json!({
        "sub": rec["did"], "iss": jwt.issuer(), "aud": jwt.audience()[0],
        "tenant_id": rec["tenant_id"], "instance_id": rec["id"],
        "blueprint_id": rec["blueprint_id"], "grants": ["mail:send"],
        "iat": iat, "exp": iat + 600,
    }))
    .unwrap()
}

async fn blueprint_grants(l: &Lab, id: &str) -> Value {
    l.call(
        "GET",
        &format!("/api/agent-blueprints/{id}"),
        Auth::Session(OWNER),
        None,
    )
    .await
    .body["grants"]
        .clone()
}

/// The record without the fields a custody transfer is meant to change.
fn identity_part(mut rec: Value) -> Value {
    let obj = rec.as_object_mut().unwrap();
    for k in [
        "keys",
        "custody",
        "public_key",
        "card_signature",
        "card_statement",
    ] {
        obj.remove(k);
    }
    rec
}

#[tokio::test]
async fn confirmed_transfer_revokes_every_old_key_and_keeps_the_identity() {
    let l = mcp_lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let before = record(&l, &a.id).await;
    let bp_id = before["blueprint_id"].as_str().unwrap().to_string();
    let grants_before = blueprint_grants(&l, &bp_id).await;
    let old_token = l.token(&a.did, &a.key).await;
    assert_eq!(l.gate(&a, &old_token).await, StatusCode::OK);
    let keyless = keyless_token(&l, &before, now() - 5);
    assert_eq!(l.gate(&a, &keyless).await, StatusCode::OK);

    let client = register(&l).await;
    let page = consent_page(&l, OWNER, &client).await;
    assert!(page.body.contains(&a.id), "key-held agent is offered");
    assert!(page.body.contains("Own keys"));
    assert!(page.body.contains(r#"name="confirm_transfer""#));

    let other = l.agent(OWNER, "Other", 2).await;
    let redirect = approve(
        &l,
        OWNER,
        &client,
        &[
            ("agent", &a.id),
            ("confirm_transfer", &other.id),
            ("confirm_transfer", &a.id),
        ],
    )
    .await;
    assert_eq!(
        redirect.status,
        StatusCode::SEE_OTHER,
        "two ticked boxes still confirm the chosen agent: {}",
        redirect.body
    );
    assert_eq!(
        record(&l, &a.id).await["custody"],
        "client",
        "approval alone moves nothing; an unredeemed code changes nothing"
    );
    assert_eq!(l.gate(&a, &old_token).await, StatusCode::OK);
    assert_eq!(redeem(&l, &client, &redirect).await, a.did);

    for (token, what) in [(&old_token, "old-key"), (&keyless, "keyless")] {
        let gate = l.gate(&a, token).await;
        assert!(
            gate == StatusCode::UNAUTHORIZED || gate == StatusCode::FORBIDDEN,
            "a {what} token minted before the transfer must stop working, got {gate}"
        );
    }
    assert_eq!(
        l.exchange(&a.did, &a.key).await.status,
        StatusCode::FORBIDDEN,
        "the old key can no longer mint tokens"
    );
    let after = record(&l, &a.id).await;
    assert_eq!(after["custody"], "engine");
    assert!(active_key_ids(&after).is_empty());
    let revoked = after["keys"][0]["revoked_at"].as_f64().unwrap().floor() as i64;
    let same_second = keyless_token(&l, &before, revoked);
    assert_eq!(
        l.gate(&a, &same_second).await,
        StatusCode::UNAUTHORIZED,
        "a keyless token from the revocation's own second dies too"
    );
    let rotate = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/rotate-key", a.id),
            Auth::Session(OWNER),
            Some(json!({ "public_key": public(&other.key) })),
        )
        .await;
    assert_eq!(
        rotate.status,
        StatusCode::FORBIDDEN,
        "an engine-custodied agent takes no client key"
    );
    assert_eq!(identity_part(after), identity_part(before));
    assert_eq!(blueprint_grants(&l, &bp_id).await, grants_before);

    let events = l
        .call(
            "GET",
            &format!(
                "/api/agent-instances/{}/events?event=custody.transferred",
                a.id
            ),
            Auth::Session(OWNER),
            None,
        )
        .await
        .body;
    assert_eq!(events.as_array().unwrap().len(), 1);
    let e = &events[0];
    assert_eq!(e["actor"], OWNER);
    assert_eq!(e["detail"]["old_custody"], "client");
    assert_eq!(e["detail"]["new_custody"], "engine");
    assert_eq!(e["detail"]["client_id"], json!(client));
}

#[tokio::test]
async fn a_completed_transfer_makes_the_approving_owner_accountable() {
    let l = mcp_lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    sqlx::query("UPDATE auth.agent_instances SET enrolled_by = NULL WHERE id = ?")
        .bind(&a.id)
        .execute(&l.pool)
        .await
        .unwrap();
    let enrolled_by = || async {
        l.ctx
            .agent_identity
            .as_ref()
            .unwrap()
            .get_instance(OWNER, &a.id)
            .await
            .unwrap()
            .unwrap()
            .enrolled_by
    };
    sqlx::query("UPDATE auth.users SET auth_epoch = 2 WHERE id = ?")
        .bind(OWNER)
        .execute(&l.pool)
        .await
        .unwrap();
    let client = register(&l).await;
    let redirect = approve(
        &l,
        OWNER,
        &client,
        &[("agent", &a.id), ("confirm_transfer", &a.id)],
    )
    .await;
    assert_eq!(enrolled_by().await, None, "approval alone changes nothing");
    assert_eq!(redeem(&l, &client, &redirect).await, a.did);
    assert_eq!(enrolled_by().await.as_deref(), Some(OWNER));
}

#[tokio::test]
async fn transfer_without_confirmation_is_refused_and_changes_nothing() {
    let l = mcp_lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let other = l.agent(OWNER, "Other", 2).await;
    let token = l.token(&a.did, &a.key).await;
    let client = register(&l).await;

    for extra in [None, Some(other.id.as_str()), Some("1")] {
        let mut form = vec![("agent", a.id.as_str())];
        if let Some(v) = extra {
            form.push(("confirm_transfer", v));
        }
        let r = approve(&l, OWNER, &client, &form).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{extra:?}");
        assert!(r.location.is_none(), "no code is issued");
        assert!(r.body.contains("Tick the box"), "{extra:?}");
    }
    assert_eq!(l.gate(&a, &token).await, StatusCode::OK);
    assert_eq!(record(&l, &a.id).await["custody"], "client");
}

#[tokio::test]
async fn another_owners_agent_is_neither_listed_nor_bindable() {
    let l = mcp_lab().await;
    let theirs = l.agent(STRANGER, "Theirs", 3).await;
    let token = l.token(&theirs.did, &theirs.key).await;
    let client = register(&l).await;

    let page = consent_page(&l, OWNER, &client).await;
    assert!(!page.body.contains(&theirs.id));
    assert!(!page.body.contains(&theirs.did));

    let r = approve(
        &l,
        OWNER,
        &client,
        &[("agent", &theirs.id), ("confirm_transfer", &theirs.id)],
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.location.is_none());
    assert_eq!(l.gate(&theirs, &token).await, StatusCode::OK);
}

#[tokio::test]
async fn a_service_agent_is_neither_listed_nor_bindable() {
    let l = mcp_lab().await;
    let svc = l.agent(OWNER, "Svc", 4).await;
    let set = l
        .call(
            "PATCH",
            &format!("/api/agent-instances/{}", svc.id),
            Auth::Session(OWNER),
            Some(json!({ "kind": "service" })),
        )
        .await;
    assert_eq!(set.status, StatusCode::OK, "{:?}", set.body);
    let token = l.token(&svc.did, &svc.key).await;
    let client = register(&l).await;

    let page = consent_page(&l, OWNER, &client).await;
    assert!(!page.body.contains(&svc.id));

    let r = approve(
        &l,
        OWNER,
        &client,
        &[("agent", &svc.id), ("confirm_transfer", &svc.id)],
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(record(&l, &svc.id).await["custody"], "client");
    assert_eq!(l.gate(&svc, &token).await, StatusCode::OK);
}

#[tokio::test]
async fn an_engine_custodied_agent_rebinds_without_a_transfer() {
    let l = mcp_lab().await;
    let first = register(&l).await;
    let stamped = approve(
        &l,
        OWNER,
        &first,
        &[("agent", "new"), ("agent_name", "Mailer")],
    )
    .await;
    let did = redeem(&l, &first, &stamped).await;
    let id = l
        .call("GET", "/api/agent-instances", Auth::Session(OWNER), None)
        .await
        .body
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["did"] == json!(did))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let second = register(&l).await;
    let page = consent_page(&l, OWNER, &second).await;
    assert!(page.body.contains("Managed"));
    let rebound = approve(&l, OWNER, &second, &[("agent", &id)]).await;
    assert_eq!(redeem(&l, &second, &rebound).await, did);
}

#[tokio::test]
async fn a_repeated_single_field_is_refused() {
    let l = mcp_lab().await;
    let client = register(&l).await;
    let r = approve(
        &l,
        OWNER,
        &client,
        &[("agent", "new"), ("agent", "new"), ("agent_name", "X")],
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.location.is_none());
}

#[tokio::test]
async fn a_code_for_a_key_held_agent_without_a_transfer_mints_nothing() {
    let l = mcp_lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let client = register(&l).await;
    let mut code = assay_auth::oidc_provider::authorize::build_code(
        &a.did,
        &serde_json::from_value(json!({
            "response_type": "code",
            "client_id": client,
            "redirect_uri": CB,
            "code_challenge": data_encoding::BASE64URL_NOPAD
                .encode(&Sha256::digest(VERIFIER.as_bytes())),
            "code_challenge_method": "S256",
        }))
        .unwrap(),
        vec!["messages".to_string()],
    );
    code.code = "oac_forged".to_string();
    let provider = l.ctx.oidc_provider.as_ref().unwrap();
    provider.codes.create(&code).await.unwrap();
    let r = token_for_code(&l, &client, "oac_forged").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_eq!(record(&l, &a.id).await["custody"], "client");
}

#[tokio::test]
async fn the_device_flow_never_moves_a_key_held_agent() {
    let l = mcp_lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let token = l.token(&a.did, &a.key).await;
    let client = register(&l).await;
    let start = send(
        &l,
        form_post(
            "/auth/device_authorization",
            "",
            &[("client_id", &client), ("resource", RESOURCE)],
        ),
    )
    .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let user_code = serde_json::from_str::<Value>(&start.body).unwrap()["user_code"]
        .as_str()
        .unwrap()
        .to_string();
    let cookie = format!("assay_session=sess_{OWNER}");
    let page = send(
        &l,
        Request::get(format!("/auth/device?user_code={user_code}"))
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body
            .contains("Connect from a browser to move this agent.")
    );
    assert!(page.body.contains(&format!(r#"value="{}" disabled"#, a.id)));
    assert!(!page.body.contains(r#"name="confirm_transfer""#));

    let csrf = format!("csrf_{OWNER}");
    let r = send(
        &l,
        form_post(
            "/auth/device",
            &cookie,
            &[
                ("csrf_token", &csrf),
                ("user_code", &user_code),
                ("decision", "allow"),
                ("agent", &a.id),
                ("confirm_transfer", &a.id),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("connect from a browser"));
    assert_eq!(record(&l, &a.id).await["custody"], "client");
    assert_eq!(l.gate(&a, &token).await, StatusCode::OK);
}

#[tokio::test]
async fn a_failed_issuance_after_the_transfer_says_what_happened() {
    let l = mcp_lab_with(true).await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let client = register(&l).await;
    let redirect = approve(
        &l,
        OWNER,
        &client,
        &[("agent", &a.id), ("confirm_transfer", &a.id)],
    )
    .await;
    let code = code_of(&redirect);
    let r = token_for_code(&l, &client, &code).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.body);
    assert!(
        r.body
            .contains("moved to engine custody but token issuance failed"),
        "{}",
        r.body
    );
    assert_eq!(record(&l, &a.id).await["custody"], "engine");
}

async fn founder_becomes(l: &Lab, role: &str) {
    for (user, r) in [(STRANGER, "owner"), (OWNER, role)] {
        for sql in [
            "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
             VALUES (?, ?, ?, 0, 0)
             ON CONFLICT (tenant_id, user_id) DO UPDATE SET role = excluded.role",
            "DELETE FROM auth.authz_grants WHERE org = ? AND principal = ? AND policy <> 'role:' || ?",
            "INSERT INTO auth.authz_grants (org, principal, policy, scope, source, granted_at)
             VALUES (?1, ?2, 'role:' || ?3, 'org/' || ?1, 'membership', 0) ON CONFLICT DO NOTHING",
        ] {
            sqlx::query(sql)
                .bind(OWNER)
                .bind(user)
                .bind(r)
                .execute(&l.pool)
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
async fn a_removed_founder_can_neither_see_nor_connect_its_old_agents() {
    let l = mcp_lab_console().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let client = register(&l).await;
    let r = approve(&l, OWNER, &client, &[("agent_name", "Engine")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let engine_id: String =
        sqlx::query_scalar("SELECT id FROM auth.agent_instances WHERE custody = 'engine'")
            .fetch_one(&l.pool)
            .await
            .unwrap();
    assert!(
        consent_page(&l, OWNER, &client)
            .await
            .body
            .contains(&engine_id)
    );
    founder_becomes(&l, "none").await;
    let page = consent_page(&l, OWNER, &client).await;
    assert!(!page.body.contains(&a.id), "no agent is offered");
    assert!(
        !page.body.contains(&engine_id),
        "not even an engine-custodied one"
    );
    let r = approve(&l, OWNER, &client, &[("agent_name", "New")]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    let r = approve(
        &l,
        OWNER,
        &client,
        &[("agent", &a.id), ("confirm_transfer", &a.id)],
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let custody: String =
        sqlx::query_scalar("SELECT custody FROM auth.agent_instances WHERE id = ?")
            .bind(&a.id)
            .fetch_one(&l.pool)
            .await
            .unwrap();
    assert_eq!(custody, "client");
}

#[tokio::test]
async fn an_admin_connects_new_agents_but_only_an_owner_moves_a_key_held_one() {
    let l = mcp_lab_console().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let client = register(&l).await;
    founder_becomes(&l, "admin").await;
    let page = consent_page(&l, OWNER, &client).await;
    assert!(
        !page.body.contains(&a.id),
        "an admin is not offered key-held agents"
    );
    let r = approve(
        &l,
        OWNER,
        &client,
        &[("agent", &a.id), ("confirm_transfer", &a.id)],
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(record(&l, &a.id).await["custody"], "client");
    let r = approve(&l, OWNER, &client, &[("agent_name", "Fresh")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
}

#[tokio::test]
async fn a_transfer_approved_by_an_owner_dies_if_the_owner_is_demoted_before_redemption() {
    let l = mcp_lab_console().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let client = register(&l).await;
    let redirect = approve(
        &l,
        OWNER,
        &client,
        &[("agent", &a.id), ("confirm_transfer", &a.id)],
    )
    .await;
    assert_eq!(redirect.status, StatusCode::SEE_OTHER, "{}", redirect.body);
    founder_becomes(&l, "admin").await;
    let r = token_for_code(&l, &client, &code_of(&redirect)).await;
    assert_ne!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        record(&l, &a.id).await["custody"],
        "client",
        "nothing moved"
    );
}

#[tokio::test]
async fn a_transfer_dies_if_the_approving_account_changes_hands_before_redemption() {
    let l = mcp_lab().await;
    let a = l.agent(OWNER, "Ada", 1).await;
    let client = register(&l).await;
    let redirect = approve(
        &l,
        OWNER,
        &client,
        &[("agent", &a.id), ("confirm_transfer", &a.id)],
    )
    .await;
    assert_eq!(redirect.status, StatusCode::SEE_OTHER, "{}", redirect.body);
    sqlx::query("UPDATE auth.users SET auth_epoch = auth_epoch + 1 WHERE id = ?")
        .bind(OWNER)
        .execute(&l.pool)
        .await
        .unwrap();
    let r = token_for_code(&l, &client, &code_of(&redirect)).await;
    assert_ne!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        record(&l, &a.id).await["custody"],
        "client",
        "nothing moved"
    );
}

#[tokio::test]
async fn a_suspended_tenant_approves_nothing() {
    let l = mcp_lab_console().await;
    let client = register(&l).await;
    sqlx::query(
        "INSERT INTO auth.tenant_state (tenant_id, status, delete_after, requested_by, updated_at)
         VALUES (?, 'pending_deletion', 9e12, ?, 0)",
    )
    .bind(OWNER)
    .bind(OWNER)
    .execute(&l.pool)
    .await
    .unwrap();
    let r = approve(&l, OWNER, &client, &[("agent_name", "New")]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
}

async fn device_user_code(l: &Lab, client: &str) -> String {
    let start = send(
        l,
        form_post(
            "/auth/device_authorization",
            "",
            &[("client_id", client), ("resource", RESOURCE)],
        ),
    )
    .await;
    serde_json::from_str::<Value>(&start.body).unwrap()["user_code"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn approve_device(l: &Lab, user_code: &str) -> Page {
    let cookie = format!("assay_session=sess_{OWNER}");
    let csrf = format!("csrf_{OWNER}");
    send(
        l,
        form_post(
            "/auth/device",
            &cookie,
            &[
                ("csrf_token", &csrf),
                ("user_code", user_code),
                ("decision", "allow"),
                ("agent_name", "Headless"),
            ],
        ),
    )
    .await
}

async fn stamped(l: &Lab) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM auth.agent_instances WHERE tenant_id = ?")
        .bind(OWNER)
        .fetch_one(&l.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_removed_founder_cannot_approve_a_device() {
    let l = mcp_lab_console().await;
    let client = register(&l).await;
    let user_code = device_user_code(&l, &client).await;
    founder_becomes(&l, "none").await;
    let r = approve_device(&l, &user_code).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(stamped(&l).await, 0, "no agent was stamped");
}

#[tokio::test]
async fn an_account_pending_deletion_approves_nothing() {
    let l = mcp_lab_console().await;
    let client = register(&l).await;
    let user_code = device_user_code(&l, &client).await;
    sqlx::query(
        "INSERT INTO auth.account_state (user_id, status, delete_after, erase, requested_at, updated_at)
         VALUES (?, 'pending_deletion', 9e12, FALSE, 0, 0)",
    )
    .bind(OWNER)
    .execute(&l.pool)
    .await
    .unwrap();
    let r = approve(&l, OWNER, &client, &[("agent_name", "New")]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "consent: {}", r.body);
    let r = approve_device(&l, &user_code).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "device: {}", r.body);
    assert_eq!(stamped(&l).await, 0, "no agent was stamped");
}

#[tokio::test]
async fn a_destructive_choice_is_never_preselected() {
    let l = mcp_lab().await;
    let a = l.agent(OWNER, "Storm", 1).await;
    let client = register(&l).await;
    let page = consent_page(&l, OWNER, &client).await;
    assert!(
        page.body
            .contains(r#"<input type="radio" name="agent" value="new" checked>"#)
    );
    assert!(
        page.body.contains(&format!(
            r#"<input type="radio" name="agent" value="{}">"#,
            a.id
        )),
        "the key-held agent is offered unchecked"
    );
    assert!(
        page.body.contains(r#"autocomplete="off""#),
        "browsers must not restore an old pick"
    );
    let unconfirmed = approve(&l, OWNER, &client, &[("agent", &a.id)]).await;
    assert_eq!(unconfirmed.status, StatusCode::BAD_REQUEST);
    assert!(
        unconfirmed.body.contains(&format!(
            r#"<input type="radio" name="agent" value="{}" checked>"#,
            a.id
        )),
        "the re-render keeps exactly what the owner chose"
    );
    assert!(!unconfirmed.body.contains(r#"value="new" checked"#));
}
