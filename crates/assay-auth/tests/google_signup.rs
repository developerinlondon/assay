//! Google sign-up with an invite code, against a stub OIDC provider that
//! stands in for Google's discovery, token and userinfo endpoints: the
//! callback creates the account and redeems the code, the account has no Org
//! name yet, `PUT /me/org` names it, and the new Org holds Peg.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-oidc-provider",
    feature = "auth-zanzibar"
))]

mod common;
#[path = "console/harness.rs"]
mod harness;
#[path = "lifecycle/lab.rs"]
mod lab;

use std::collections::{BTreeMap, HashMap};

use assay_auth::oidc::{OidcRegistry, UpstreamProvider};
use assay_auth::signup::SignupService;
use assay_auth::zanzibar::{CheckResult, Consistency, ObjectRef, SubjectRef};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use ed25519_dalek::SigningKey;
use ed25519_dalek::pkcs8::EncodePrivateKey;
use harness::*;
use lab::{Auth, Lab, OWNER};
use serde_json::{Value, json};
use tower::ServiceExt;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CLIENT_ID: &str = "upstream-client";

struct Idp {
    server: MockServer,
    key: SigningKey,
}

impl Idp {
    async fn start() -> Self {
        Idp {
            server: MockServer::start().await,
            key: SigningKey::from_bytes(&[7u8; 32]),
        }
    }

    fn issuer(&self) -> String {
        self.server.uri()
    }

    async fn mount(&self, nonce: &str, claims: Value) {
        let issuer = self.issuer();
        let x = data_encoding::BASE64URL_NOPAD.encode(self.key.verifying_key().as_bytes());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut body = json!({
            "iss": issuer, "aud": CLIENT_ID, "iat": now, "exp": now + 300, "nonce": nonce,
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
        let routes: [(&str, &str, Value); 4] = [
            (
                "GET",
                "/.well-known/openid-configuration",
                json!({
                    "issuer": issuer, "authorization_endpoint": format!("{issuer}/authorize"),
                    "token_endpoint": format!("{issuer}/token"),
                    "userinfo_endpoint": format!("{issuer}/userinfo"),
                    "jwks_uri": format!("{issuer}/jwks"),
                    "response_types_supported": ["code"], "subject_types_supported": ["public"],
                    "id_token_signing_alg_values_supported": ["EdDSA"],
                    "scopes_supported": ["openid", "email", "profile"],
                    "token_endpoint_auth_methods_supported": ["client_secret_basic"],
                    "code_challenge_methods_supported": ["S256"],
                }),
            ),
            (
                "GET",
                "/jwks",
                json!({ "keys": [{"kty": "OKP", "crv": "Ed25519", "alg": "EdDSA",
                                  "use": "sig", "kid": "k1", "x": x}] }),
            ),
            (
                "POST",
                "/token",
                json!({ "access_token": "at", "token_type": "Bearer", "expires_in": 3599,
                        "scope": "openid email profile", "id_token": id_token }),
            ),
            ("GET", "/userinfo", claims.clone()),
        ];
        for (m, p, b) in routes {
            Mock::given(method(m))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200).set_body_json(b))
                .mount(&self.server)
                .await;
        }
    }
}

struct Reply {
    status: StatusCode,
    location: Option<String>,
    cookies: Vec<String>,
}

async fn get(lab: &Lab, uri: &str, cookie: Option<&str>) -> Reply {
    let mut req = Request::get(uri);
    if let Some(c) = cookie {
        req = req.header(header::COOKIE, c);
    }
    let resp = lab
        .app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_string());
    let cookies = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string())
        .collect();
    let _ = to_bytes(resp.into_body(), 1 << 20).await;
    Reply {
        status,
        location,
        cookies,
    }
}

fn cookie_of(r: &Reply, name: &str) -> Option<String> {
    r.cookies
        .iter()
        .find_map(|c| c.strip_prefix(&format!("{name}=")))
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

struct World {
    lab: Lab,
    idp: Idp,
    peg_did: String,
}

async fn world() -> World {
    let idp = Idp::start().await;
    let registry = OidcRegistry::new();
    let callback = "https://auth.example.com/auth/oidc/upstream/google/callback";
    // Discovery runs at registration, so the stub answers it first.
    idp.mount("n", json!({"sub": "x"})).await;
    registry
        .add(
            UpstreamProvider {
                slug: "google".into(),
                issuer: idp.issuer(),
                client_id: CLIENT_ID.into(),
                client_secret: "secret".into(),
                scopes: vec!["openid".into(), "email".into(), "profile".into()],
                auth_params: BTreeMap::new(),
                trust_email: false,
            },
            Url::parse(callback).unwrap(),
        )
        .await
        .unwrap();
    let lab = console_lab_configured(
        |s| s,
        move |mut ctx| {
            ctx.oidc_provider = ctx.oidc_provider.take().map(|p| {
                p.with_allowed_return_origins(vec!["https://agentid.example".to_string()])
                    .with_auto_provision(true)
                    .with_upstream_signup_invite_required(true)
            });
            ctx.with_oidc(registry).with_signup(
                None,
                "https://agentid.example/signup".to_string(),
                vec![SignupService {
                    tenant: OWNER.to_string(),
                    slug: "peg".to_string(),
                }],
            )
        },
    )
    .await;
    let peg = lab.agent(OWNER, "peg", 7).await;
    let made = lab
        .call(
            "PATCH",
            &format!("/api/agent-instances/{}", peg.id),
            Auth::Session(OWNER),
            Some(json!({ "kind": "service" })),
        )
        .await;
    assert_eq!(made.status, StatusCode::OK, "{:?}", made.body);
    sqlx::query("UPDATE auth.agent_instances SET slug = 'peg' WHERE id = ?")
        .bind(&peg.id)
        .execute(&lab.pool)
        .await
        .unwrap();
    World {
        lab,
        idp,
        peg_did: peg.did,
    }
}

/// `/start` then `/callback`, the way a browser does, with Google answering
/// `claims`. `invite` rides the start request the way the sign-up page sends it.
async fn google(w: &World, invite: Option<&str>, claims: Value) -> Reply {
    let mut uri = "/auth/oidc/upstream/google/start?return_to=https%3A%2F%2Fagentid.example%2Fauth%2Fsignup.html"
        .to_string();
    if let Some(code) = invite {
        uri.push_str(&format!("&invite_code={code}"));
    }
    let start = get(&w.lab, &uri, None).await;
    assert!(
        start.status.is_redirection(),
        "start refused: {:?}",
        start.status
    );
    let authorize = Url::parse(start.location.as_ref().unwrap()).unwrap();
    let q: HashMap<String, String> = authorize.query_pairs().into_owned().collect();
    w.idp.server.reset().await;
    w.idp.mount(&q["nonce"], claims).await;
    let cookies = [
        cookie_of(&start, "assay_oidc_binding").map(|v| format!("assay_oidc_binding={v}")),
        cookie_of(&start, "assay_signup_invite").map(|v| format!("assay_signup_invite={v}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("; ");
    let callback = format!(
        "/auth/oidc/upstream/google/callback?state={}&iss={}&code=c",
        q["state"],
        url::form_urlencoded::byte_serialize(w.idp.issuer().as_bytes()).collect::<String>()
    );
    get(&w.lab, &callback, Some(&cookies)).await
}

fn claims(sub: &str, email: &str, name: &str) -> Value {
    json!({ "sub": sub, "email": email, "email_verified": true, "name": name })
}

async fn mint(w: &World) -> String {
    let r = w
        .lab
        .call(
            "POST",
            "/api/signup-invites",
            Auth::Session(OWNER),
            Some(json!({})),
        )
        .await;
    r.body["code"].as_str().unwrap().to_string()
}

async fn whoami(w: &World, session: &str) -> Value {
    let r = w
        .lab
        .call("GET", "/api/whoami", Auth::Session(session), None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    r.body
}

#[tokio::test]
async fn google_sign_up_with_a_code_creates_an_unnamed_org_with_peg() {
    let w = world().await;
    let code = mint(&w).await;
    let r = google(&w, Some(&code), claims("g-1", "sam@example.com", "Sam")).await;
    assert!(r.status.is_redirection(), "callback: {:?}", r.status);
    assert_eq!(
        r.location.as_deref(),
        Some("https://agentid.example/auth/signup.html"),
        "lands back on the sign-up page, which asks for the Org name"
    );
    let session = cookie_of(&r, "assay_session").expect("signed in");
    let session = session
        .strip_prefix("sess_")
        .unwrap_or(&session)
        .to_string();

    let me = w
        .lab
        .call("GET", "/api/whoami", Auth::Session(&session), None)
        .await;
    assert_eq!(me.status, StatusCode::OK, "{:?}", me.body);
    assert_eq!(
        me.body["org_name"],
        Value::Null,
        "the console sends this to naming"
    );
    let user = me.body["user_id"].as_str().unwrap().to_string();

    let named = w
        .lab
        .call(
            "PUT",
            "/api/me/org",
            Auth::Session(&session),
            Some(json!({ "name": "Sam Harbour Co" })),
        )
        .await;
    assert_eq!(named.status, StatusCode::OK, "{:?}", named.body);
    assert_eq!(whoami(&w, &session).await["org_name"], "Sam Harbour Co");

    let subs = w
        .lab
        .ctx
        .agent_identity
        .as_ref()
        .unwrap()
        .list_subscriptions(&user)
        .await
        .unwrap();
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].service_did, w.peg_did);
    let allowed = w
        .lab
        .ctx
        .zanzibar
        .as_ref()
        .unwrap()
        .check(
            &ObjectRef::new("agentid_service", &w.peg_did),
            "consumer",
            &SubjectRef::direct("user", &user),
            Consistency::Minimum,
        )
        .await
        .unwrap();
    assert!(matches!(allowed, CheckResult::Allowed { .. }));

    let listed = w
        .lab
        .call("GET", "/api/signup-invites", Auth::Session(OWNER), None)
        .await;
    let row = &listed.body["invites"][0];
    assert_eq!(row["status"], "used");
    assert_eq!(row["used_by_org"], "Sam Harbour Co");
}

#[tokio::test]
async fn google_sign_up_without_a_valid_code_creates_nothing() {
    let w = world().await;
    let none = google(&w, None, claims("g-2", "a@example.com", "A")).await;
    assert!(none.location.is_some(), "status {:?}", none.status);
    assert!(
        none.location
            .as_ref()
            .unwrap()
            .contains("error=invite_required")
    );
    assert!(cookie_of(&none, "assay_session").is_none());

    let bad = google(
        &w,
        Some("INV-NOPE-NOPE-NOPE"),
        claims("g-3", "b@example.com", "B"),
    )
    .await;
    assert!(bad.location.unwrap().contains("error=invite_invalid"));

    let used = mint(&w).await;
    google(&w, Some(&used), claims("g-4", "c@example.com", "C")).await;
    let again = google(&w, Some(&used), claims("g-5", "d@example.com", "D")).await;
    assert!(again.location.unwrap().contains("error=invite_used"));
    assert!(
        w.lab
            .ctx
            .users
            .get_user_by_email("d@example.com")
            .await
            .unwrap()
            .is_none()
    );
}
