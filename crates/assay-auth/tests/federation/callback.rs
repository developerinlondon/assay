//! End-to-end federated sign-in through the HTTP handlers: `/start`
//! against a mock upstream IdP, then `/callback` with the query shape a
//! real upstream sends back (`iss`, `scope`, `authuser`, `prompt`).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use assay_auth::AuthCtx;
use assay_auth::oidc::{OidcRegistry, UpstreamProvider};
use assay_auth::oidc_provider::OidcProviderConfig;
use assay_auth::oidc_provider::store::*;
use assay_auth::store::{SqliteSessionStore, SqliteUserStore};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::FromRef;
use axum::http::{HeaderMap, Request, StatusCode, header};
use ed25519_dalek::SigningKey;
use ed25519_dalek::pkcs8::EncodePrivateKey;
use tower::ServiceExt;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PUBLIC_URL: &str = "https://auth.example.com/auth";
const CLIENT_ID: &str = "upstream-client";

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

pub(super) struct Idp {
    server: MockServer,
    key: SigningKey,
}

impl Idp {
    pub(super) async fn start() -> Self {
        let idp = Idp {
            server: MockServer::start().await,
            key: SigningKey::from_bytes(&[7u8; 32]),
        };
        idp.mount_metadata().await;
        idp
    }

    async fn mount_metadata(&self) {
        let issuer = self.issuer();
        let x = data_encoding::BASE64URL_NOPAD.encode(self.key.verifying_key().as_bytes());
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": issuer,
                "authorization_endpoint": format!("{issuer}/authorize"),
                "token_endpoint": format!("{issuer}/token"),
                "userinfo_endpoint": format!("{issuer}/userinfo"),
                "jwks_uri": format!("{issuer}/jwks"),
                "response_types_supported": ["code"],
                "subject_types_supported": ["public"],
                "id_token_signing_alg_values_supported": ["EdDSA"],
                "scopes_supported": ["openid", "email", "profile"],
                "token_endpoint_auth_methods_supported": ["client_secret_basic"],
                "code_challenge_methods_supported": ["S256"],
            })))
            .mount(&self.server)
            .await;
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "keys": [{"kty": "OKP", "crv": "Ed25519", "alg": "EdDSA", "use": "sig",
                          "kid": "k1", "x": x}]
            })))
            .mount(&self.server)
            .await;
    }

    /// Forget earlier answers and answer the next code exchange with `claims`.
    pub(super) async fn reissue(&self, nonce: &str, claims: serde_json::Value) {
        self.server.reset().await;
        self.mount_metadata().await;
        self.issue_split(nonce, claims.clone(), claims).await;
    }

    pub(super) fn issuer(&self) -> String {
        self.server.uri()
    }

    /// Answer the code exchange with an id_token carrying `nonce` and
    /// `claims`, and serve the same claims from userinfo.
    /// The id_token carries `claims`; the userinfo endpoint answers `userinfo`.
    async fn issue_split(
        &self,
        nonce: &str,
        claims: serde_json::Value,
        userinfo: serde_json::Value,
    ) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut body = serde_json::json!({
            "iss": self.issuer(), "aud": CLIENT_ID, "iat": now, "exp": now + 300,
            "nonce": nonce,
        });
        for (k, v) in claims.as_object().unwrap() {
            body[k] = v.clone();
        }
        let pem = self
            .key
            .to_pkcs8_pem(ed25519_dalek::pkcs8::spki::der::pem::LineEnding::LF)
            .unwrap();
        let mut hdr = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
        hdr.kid = Some("k1".into());
        let id_token = jsonwebtoken::encode(
            &hdr,
            &body,
            &jsonwebtoken::EncodingKey::from_ed_pem(pem.as_bytes()).unwrap(),
        )
        .unwrap();
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at", "token_type": "Bearer", "expires_in": 3599,
                "scope": "openid email profile", "id_token": id_token,
            })))
            .mount(&self.server)
            .await;
        Mock::given(method("GET"))
            .and(path("/userinfo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(userinfo))
            .mount(&self.server)
            .await;
    }
}

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: String,
}

impl Reply {
    pub(super) fn location(&self) -> String {
        self.headers[header::LOCATION].to_str().unwrap().to_string()
    }

    pub(super) fn cookie(&self, name: &str) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|v| v.strip_prefix(&format!("{name}=")))
            .map(|v| v.split(';').next().unwrap().to_string())
            .filter(|v| !v.is_empty())
    }
}

/// The federation and session routes over one SQLite store, plus the
/// context and pool so a test can seed and inspect accounts.
pub(super) struct Harness {
    pub(super) app: Router,
    pub(super) ctx: AuthCtx,
    pub(super) pool: sqlx::SqlitePool,
}

struct NoMail;

#[async_trait::async_trait]
impl assay_auth::recovery::RecoveryMailer for NoMail {
    async fn send(&self, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

async fn app(idp: &Idp) -> Router {
    harness(idp).await.app
}

pub(super) async fn harness(idp: &Idp) -> Harness {
    harness_with(idp, true).await
}

/// `trust_email` is the upstream's flag: whether its verified email may link
/// to an existing account.
pub(super) async fn harness_with(idp: &Idp, trust_email: bool) -> Harness {
    harness_opts(idp, trust_email, true).await
}

/// `auto_provision = false` is the invite-only regime: upstream sign-in only
/// reaches accounts that already exist.
pub(super) async fn harness_opts(idp: &Idp, trust_email: bool, auto_provision: bool) -> Harness {
    harness_cfg(idp, trust_email, auto_provision, false).await
}

pub(super) async fn harness_cfg(
    idp: &Idp,
    trust_email: bool,
    auto_provision: bool,
    invite_required: bool,
) -> Harness {
    let pool = super::setup_sqlite().await;
    let provider = OidcProviderConfig::new(
        PUBLIC_URL,
        Url::parse(PUBLIC_URL).unwrap(),
        SqliteOidcClientStore::new(pool.clone()).into_dyn(),
        SqliteOidcUpstreamStore::new(pool.clone()).into_dyn(),
        SqliteOidcCodeStore::new(pool.clone()).into_dyn(),
        SqliteOidcRefreshStore::new(pool.clone()).into_dyn(),
        SqliteOidcSessionStore::new(pool.clone()).into_dyn(),
        SqliteOidcConsentStore::new(pool.clone()).into_dyn(),
        SqliteOidcUpstreamStateStore::new(pool.clone()).into_dyn(),
    )
    .with_auto_provision(auto_provision)
    .with_upstream_signup_invite_required(invite_required);
    let registry = OidcRegistry::new();
    registry
        .add(
            UpstreamProvider {
                slug: "google".into(),
                issuer: idp.issuer(),
                client_id: CLIENT_ID.into(),
                client_secret: "secret".into(),
                scopes: vec!["openid".into(), "email".into(), "profile".into()],
                auth_params: BTreeMap::new(),
                trust_email,
            },
            Url::parse(&format!("{PUBLIC_URL}/oidc/upstream/google/callback")).unwrap(),
        )
        .await
        .unwrap();
    let ctx = AuthCtx::new(
        Arc::new(SqliteUserStore::new(pool.clone())),
        Arc::new(SqliteSessionStore::new(pool.clone())),
    )
    .with_oidc(registry)
    .with_oidc_provider(provider)
    .with_console(assay_auth::console::SqliteConsoleStore::new(pool.clone()).into_dyn())
    .with_recovery(assay_auth::recovery::PasswordRecovery::new(
        Arc::new(assay_auth::recovery::SqliteRecoveryStore::new(pool.clone())),
        Arc::new(NoMail),
        Url::parse("https://auth.example.com/recover").unwrap(),
        std::time::Duration::from_secs(900),
        std::time::Duration::from_secs(60),
    ));
    let app = Router::new()
        .nest(
            "/auth",
            assay_auth::oidc_provider::spec_router::<TestState>(),
        )
        .nest("/api", assay_auth::session::router::<TestState>())
        .with_state(TestState { auth: ctx.clone() });
    Harness { app, ctx, pool }
}

pub(super) async fn get(app: &Router, uri: &str, cookie: Option<&str>) -> Reply {
    let mut req = Request::get(uri);
    if let Some(c) = cookie {
        req = req.header(header::COOKIE, c);
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    Reply {
        status,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    }
}

/// Run `/start` then `/callback` the way a browser does, with the
/// upstream returning `claims`. Returns the callback reply.
pub(super) async fn sign_in(
    app: &Router,
    idp: &Idp,
    return_to: &str,
    claims: serde_json::Value,
) -> Reply {
    sign_in_split(app, idp, return_to, claims.clone(), claims).await
}

/// Like [`sign_in`], with userinfo answering `userinfo` instead of `claims`.
pub(super) async fn sign_in_split(
    app: &Router,
    idp: &Idp,
    return_to: &str,
    claims: serde_json::Value,
    userinfo: serde_json::Value,
) -> Reply {
    let start = get(
        app,
        &format!(
            "/auth/oidc/upstream/google/start?return_to={}",
            url::form_urlencoded::byte_serialize(return_to.as_bytes()).collect::<String>()
        ),
        None,
    )
    .await;
    assert_eq!(start.status, StatusCode::SEE_OTHER, "start: {}", start.body);
    let authorize = Url::parse(&start.location()).unwrap();
    let q: HashMap<String, String> = authorize.query_pairs().into_owned().collect();
    let binding = start.cookie("assay_oidc_binding").expect("binding cookie");
    idp.server.reset().await;
    idp.mount_metadata().await;
    idp.issue_split(&q["nonce"], claims, userinfo).await;

    let callback = format!(
        "/auth/oidc/upstream/google/callback?state={}&iss={}&code=4%2F0Ab_code\
         &scope=email+profile+openid+https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fuserinfo.email\
         &authuser=0&prompt=none",
        q["state"],
        url::form_urlencoded::byte_serialize(idp.issuer().as_bytes()).collect::<String>()
    );
    get(
        app,
        &callback,
        Some(&format!("assay_oidc_binding={binding}")),
    )
    .await
}

pub(super) const RETURN_TO: &str = "/auth/oidc/authorize?client_id=app-1&response_type=code\
                         &redirect_uri=https%3A%2F%2Fapp.example.com%2Fcb&state=xyz";

fn google_claims() -> serde_json::Value {
    serde_json::json!({"sub": "1001", "email": "owner@example.com",
                       "email_verified": true, "name": "Owner"})
}

pub(super) fn assert_signed_in(reply: &Reply) {
    assert_eq!(
        reply.status,
        StatusCode::SEE_OTHER,
        "callback: {}",
        reply.body
    );
    assert_eq!(reply.location(), RETURN_TO);
    assert!(
        reply.cookie("assay_session").is_some(),
        "no session cookie: {:?}",
        reply.headers
    );
}

#[tokio::test]
async fn first_upstream_sign_in_provisions_and_redirects() {
    let idp = Idp::start().await;
    let app = app(&idp).await;
    assert_signed_in(&sign_in(&app, &idp, RETURN_TO, google_claims()).await);
}

/// A returning user resolves through the existing upstream link. That
/// lookup once selected fewer columns than the user row mapper reads,
/// which panicked and, under `panic = "abort"`, took the server down.
#[tokio::test]
async fn returning_upstream_user_signs_in_again() {
    let idp = Idp::start().await;
    let app = app(&idp).await;
    assert_signed_in(&sign_in(&app, &idp, RETURN_TO, google_claims()).await);
    assert_signed_in(&sign_in(&app, &idp, RETURN_TO, google_claims()).await);
}
