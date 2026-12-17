//! AgentID client: blueprints, stamped instances, signed cards, machine
//! tokens, and subscriptions against assay-auth's identity surface.
//! Backs the `agentid` Lua builtin and the `assay agentid` CLI. Private
//! keys never leave the machine: keygen and signing happen here.

use data_encoding::BASE64URL_NOPAD;
use ed25519_dalek::{Signer, SigningKey};
use rand::RngExt;
use serde_json::{Value, json};

/// Engine-internal mount of the identity router (assay-engine `server.rs`).
pub const IDENTITY_PREFIX: &str = "/api/v1/engine/auth";
/// Statement signed per machine-token exchange; see assay-auth
/// `parse_statement` (prefix + newline + did + newline + exp).
pub const TOKEN_STATEMENT_PREFIX: &str = "agentid-token-exchange/v1";
/// Statement signed per agent-card publication; see assay-auth
/// `parse_card_statement` (prefix + newline + did + newline + compact
/// card JSON + newline + exp).
pub const CARD_STATEMENT_PREFIX: &str = "agentid-card/v1";
/// Statements are accepted for five minutes server-side; sign with two
/// minutes of validity so a slow round trip cannot expire mid-flight.
pub const STATEMENT_TTL_SECS: i64 = 120;

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// An Ed25519 instance keypair. `private_key` is the 32-byte seed,
/// base64url(no-pad) — the same bytes assay-auth verifies signatures
/// against the registered public half.
#[derive(Debug, Clone)]
pub struct KeyPair {
    pub private_key: String,
    pub public_key: String,
}

pub fn keygen() -> KeyPair {
    let seed: [u8; 32] = rand::rng().random();
    keypair_from_seed(&seed)
}

pub fn keypair_from_seed(seed: &[u8; 32]) -> KeyPair {
    let signing = SigningKey::from_bytes(seed);
    KeyPair {
        private_key: BASE64URL_NOPAD.encode(seed),
        public_key: BASE64URL_NOPAD.encode(&signing.verifying_key().to_bytes()),
    }
}

fn signing_key(private_key_b64url: &str) -> Result<SigningKey, String> {
    let bytes = BASE64URL_NOPAD
        .decode(private_key_b64url.trim().as_bytes())
        .map_err(|e| format!("agentid: private_key is not base64url(no-pad): {e}"))?;
    let seed: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
        format!(
            "agentid: private_key must decode to 32 bytes, got {}",
            bytes.len()
        )
    })?;
    Ok(SigningKey::from_bytes(&seed))
}

/// The base64url(no-pad) public key that belongs to `private_key_b64url`.
pub fn public_key_of(private_key_b64url: &str) -> Result<String, String> {
    let signing = signing_key(private_key_b64url)?;
    Ok(BASE64URL_NOPAD.encode(signing.verifying_key().as_bytes()))
}

/// Sign `statement` with the instance private key; returns the
/// base64url(no-pad) Ed25519 signature the server verifies.
pub fn sign_statement(private_key_b64url: &str, statement: &str) -> Result<String, String> {
    let signing = signing_key(private_key_b64url)?;
    Ok(BASE64URL_NOPAD.encode(&signing.sign(statement.as_bytes()).to_bytes()))
}

pub fn token_statement(did: &str, exp: i64) -> String {
    format!("{TOKEN_STATEMENT_PREFIX}\n{did}\n{exp}")
}

pub fn card_statement(did: &str, card_json: &str, exp: i64) -> String {
    format!("{CARD_STATEMENT_PREFIX}\n{did}\n{card_json}\n{exp}")
}

/// HTTP client for one engine. `base_url` is the engine origin (identity
/// endpoints live under [`IDENTITY_PREFIX`]); `publisher_url` serves the
/// public DID/card documents and defaults to the same origin.
#[derive(Clone)]
pub struct AgentIdClient {
    http: reqwest::Client,
    base_url: String,
    publisher_url: String,
    bearer: Option<String>,
    session_cookie: Option<String>,
}

impl AgentIdClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        let base_url = trim_slash(base_url.into());
        Self {
            http: reqwest::Client::new(),
            publisher_url: base_url.clone(),
            base_url,
            bearer: None,
            session_cookie: None,
        }
    }

    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    pub fn with_publisher_url(mut self, url: impl Into<String>) -> Self {
        self.publisher_url = trim_slash(url.into());
        self
    }

    /// `Authorization: Bearer` — a user JWT for tenant calls, or a
    /// machine token when calling `entitlements` as the service itself.
    pub fn with_bearer(mut self, token: impl Into<String>) -> Self {
        self.bearer = Some(token.into());
        self
    }

    /// `assay_session` cookie value for browser-session calls.
    pub fn with_session_cookie(mut self, sid: impl Into<String>) -> Self {
        self.session_cookie = Some(sid.into());
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn publisher_url(&self) -> &str {
        &self.publisher_url
    }

    fn identity_url(&self, path: &str) -> String {
        format!("{}{IDENTITY_PREFIX}{path}", self.base_url)
    }

    fn authed(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(token) = &self.bearer {
            req = req.bearer_auth(token);
        }
        if let Some(sid) = &self.session_cookie {
            req = req.header(reqwest::header::COOKIE, format!("assay_session={sid}"));
        }
        req
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let mut req = self.authed(self.http.request(method, self.identity_url(path)));
        if let Some(body) = body {
            req = req.json(body);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("agentid: request to {path} failed: {e}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("agentid: reading {path} response: {e}"))?;
        if !status.is_success() {
            return Err(format!("agentid: {path} -> {status}: {text}"));
        }
        serde_json::from_str(&text)
            .map_err(|e| format!("agentid: {path} returned non-JSON ({e}): {text}"))
    }

    async fn publisher_text(&self, path: &str) -> Result<String, String> {
        let url = format!("{}{path}", self.publisher_url);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("agentid: GET {url} failed: {e}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("agentid: reading {url}: {e}"))?;
        if !status.is_success() {
            return Err(format!("agentid: {url} -> {status}: {text}"));
        }
        Ok(text)
    }
}

fn proof_body(did: &str, statement: String, private_key_b64url: &str) -> Result<Value, String> {
    let signature = sign_statement(private_key_b64url, &statement)?;
    Ok(json!({
        "did": did,
        "statement": statement,
        "signature": signature,
    }))
}

fn trim_slash(mut s: String) -> String {
    while s.ends_with('/') {
        s.pop();
    }
    s
}

impl AgentIdClient {
    /// POST /agent-blueprints — body is the server's CreateBlueprintBody
    /// (display_name, harness, transport required; skills/grants/policy
    /// optional).
    pub async fn create_blueprint(&self, body: &Value) -> Result<Value, String> {
        self.request(reqwest::Method::POST, "/agent-blueprints", Some(body))
            .await
    }

    pub async fn list_blueprints(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/agent-blueprints", None)
            .await
    }

    pub async fn get_blueprint(&self, id: &str) -> Result<Value, String> {
        self.request(
            reqwest::Method::GET,
            &format!("/agent-blueprints/{id}"),
            None,
        )
        .await
    }

    /// POST /agent-blueprints/{id}/instances — mints the instance DID.
    /// `public_key` is base64url(no-pad) Ed25519 from [`keygen`].
    pub async fn stamp_instance(
        &self,
        blueprint_id: &str,
        display_name: &str,
        public_key: &str,
    ) -> Result<Value, String> {
        let body = json!({
            "display_name": display_name,
            "public_key": public_key,
        });
        self.request(
            reqwest::Method::POST,
            &format!("/agent-blueprints/{blueprint_id}/instances"),
            Some(&body),
        )
        .await
    }

    pub async fn list_instances(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/agent-instances", None)
            .await
    }

    pub async fn get_instance(&self, id: &str) -> Result<Value, String> {
        self.request(
            reqwest::Method::GET,
            &format!("/agent-instances/{id}"),
            None,
        )
        .await
    }

    pub async fn rotate_key(&self, instance_id: &str, public_key: &str) -> Result<Value, String> {
        let body = json!({ "public_key": public_key });
        self.request(
            reqwest::Method::POST,
            &format!("/agent-instances/{instance_id}/rotate-key"),
            Some(&body),
        )
        .await
    }

    pub async fn set_status(&self, instance_id: &str, status: &str) -> Result<Value, String> {
        let body = json!({ "status": status });
        self.request(
            reqwest::Method::POST,
            &format!("/agent-instances/{instance_id}/status"),
            Some(&body),
        )
        .await
    }

    pub async fn recovery_bundle(&self, instance_id: &str) -> Result<Value, String> {
        self.request(
            reqwest::Method::GET,
            &format!("/agent-instances/{instance_id}/recovery-bundle"),
            None,
        )
        .await
    }

    /// POST /services/{tenant}/{slug}/install — subscribes the caller
    /// tenant to a stamped service instance.
    pub async fn install_service(
        &self,
        service_tenant: &str,
        service_slug: &str,
        plan: Option<&str>,
        limits: Option<Value>,
        billing_ref: Option<&str>,
    ) -> Result<Value, String> {
        let mut body = json!({});
        if let Some(plan) = plan {
            body["plan"] = json!(plan);
        }
        if let Some(limits) = limits {
            body["limits"] = limits;
        }
        if let Some(billing_ref) = billing_ref {
            body["billing_ref"] = json!(billing_ref);
        }
        self.request(
            reqwest::Method::POST,
            &format!("/services/{service_tenant}/{service_slug}/install"),
            Some(&body),
        )
        .await
    }

    /// GET /services/{tenant}/{slug}/entitlements — active subscribers.
    /// Authenticate as the service (machine token bearer) or as the
    /// service's tenant session.
    pub async fn entitlements(
        &self,
        service_tenant: &str,
        service_slug: &str,
        subscriber_tenant: Option<&str>,
    ) -> Result<Value, String> {
        let mut path = format!("/services/{service_tenant}/{service_slug}/entitlements");
        if let Some(sub) = subscriber_tenant {
            path.push_str(&format!("?subscriber_tenant={sub}"));
        }
        self.request(reqwest::Method::GET, &path, None).await
    }

    pub async fn subscriptions(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/subscriptions", None)
            .await
    }

    pub async fn revoke_subscription(&self, id: &str) -> Result<Value, String> {
        self.request(
            reqwest::Method::POST,
            &format!("/subscriptions/{id}/revoke"),
            None,
        )
        .await
    }

    /// POST /agent-token — sign the exchange statement with the instance
    /// key and trade it for a short-lived machine JWT bound to the DID.
    pub async fn exchange_token(
        &self,
        did: &str,
        private_key_b64url: &str,
    ) -> Result<Value, String> {
        let statement = token_statement(did, now_secs() + STATEMENT_TTL_SECS);
        let body = proof_body(did, statement, private_key_b64url)?;
        self.request(reqwest::Method::POST, "/agent-token", Some(&body))
            .await
    }

    /// GET /{tenant}/{slug}/did.json from the publisher surface.
    pub async fn fetch_did(&self, tenant: &str, slug: &str) -> Result<String, String> {
        self.publisher_text(&format!("/{tenant}/{slug}/did.json"))
            .await
    }

    /// GET /{tenant}/{slug}/agent-card.json — exact response bytes. Card
    /// signatures cover these bytes, so callers must not re-serialize.
    pub async fn fetch_card(&self, tenant: &str, slug: &str) -> Result<String, String> {
        self.publisher_text(&format!("/{tenant}/{slug}/agent-card.json"))
            .await
    }

    /// Fetch the live card, sign it with the instance key, and post the
    /// signature so the publisher serves the signed card. Returns the
    /// signed card document the server echoes back.
    pub async fn sign_card(
        &self,
        did: &str,
        private_key_b64url: &str,
        tenant: &str,
        slug: &str,
    ) -> Result<Value, String> {
        let card_json = self.fetch_card(tenant, slug).await?;
        let card_json = card_json.trim_end().to_string();
        let statement = card_statement(did, &card_json, now_secs() + STATEMENT_TTL_SECS);
        let body = proof_body(did, statement, private_key_b64url)?;
        self.request(reqwest::Method::POST, "/agent-card-signature", Some(&body))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn fixed_keypair() -> KeyPair {
        keypair_from_seed(&[7u8; 32])
    }

    fn verify(public_key_b64: &str, statement: &str, signature_b64: &str) -> bool {
        let pub_bytes = BASE64URL_NOPAD.decode(public_key_b64.as_bytes()).unwrap();
        let sig_bytes = BASE64URL_NOPAD.decode(signature_b64.as_bytes()).unwrap();
        let Ok(sig) = Signature::from_slice(&sig_bytes) else {
            return false;
        };
        VerifyingKey::from_bytes(pub_bytes.as_slice().try_into().unwrap())
            .map(|vk| vk.verify(statement.as_bytes(), &sig).is_ok())
            .unwrap_or(false)
    }

    #[test]
    fn statement_formats_match_server_contract() {
        assert_eq!(
            token_statement("did:web:agentid.rs:usr_x:abc", 42),
            "agentid-token-exchange/v1\ndid:web:agentid.rs:usr_x:abc\n42"
        );
        assert_eq!(
            card_statement("did:x", "{\"a\":1}", 43),
            "agentid-card/v1\ndid:x\n{\"a\":1}\n43"
        );
    }

    #[test]
    fn keygen_signs_verifiable_statements() {
        let kp = fixed_keypair();
        assert_eq!(kp.public_key.len(), 43);
        let statement = token_statement("did:web:agentid.rs:usr_x:abc", now_secs() + 60);
        let sig = sign_statement(&kp.private_key, &statement).unwrap();
        assert!(verify(&kp.public_key, &statement, &sig));
        assert!(!verify(
            &kp.public_key,
            &format!("{statement}tampered"),
            &sig
        ));
    }

    #[tokio::test]
    async fn create_blueprint_posts_under_identity_prefix_with_bearer() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/engine/auth/agent-blueprints"))
            .and(header("authorization", "Bearer tok-1"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": "bpt_1" })))
            .mount(&server)
            .await;
        let client = AgentIdClient::new(server.uri()).with_bearer("tok-1");
        let out = client
            .create_blueprint(&json!({
                "display_name": "Coder",
                "harness": "claude-code",
                "transport": "mcp",
            }))
            .await
            .unwrap();
        assert_eq!(out["id"], "bpt_1");
    }

    #[tokio::test]
    async fn exchange_token_sends_verifiable_proof() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/engine/auth/agent-token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "access_token": "jwt-1", "token_type": "Bearer" })),
            )
            .mount(&server)
            .await;
        let kp = fixed_keypair();
        let did = "did:web:agentid.rs:usr_x:abc";
        let client = AgentIdClient::new(server.uri());
        let out = client.exchange_token(did, &kp.private_key).await.unwrap();
        assert_eq!(out["access_token"], "jwt-1");
        let received = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&received[0].body).unwrap();
        assert_eq!(body["did"], did);
        let lines: Vec<&str> = body["statement"].as_str().unwrap().split('\n').collect();
        assert_eq!(lines[0], TOKEN_STATEMENT_PREFIX);
        assert_eq!(lines[1], did);
        assert!(verify(
            &kp.public_key,
            body["statement"].as_str().unwrap(),
            body["signature"].as_str().unwrap(),
        ));
    }

    #[tokio::test]
    async fn sign_card_signs_exact_fetched_bytes() {
        let server = MockServer::start().await;
        let card = json!({ "name": "Paul", "did": "did:web:agentid.rs:usr_x:abc" }).to_string();
        Mock::given(method("GET"))
            .and(path("/usr_x/abc/agent-card.json"))
            .respond_with(ResponseTemplate::new(200).set_body_string(card.clone()))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/engine/auth/agent-card-signature"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
            .mount(&server)
            .await;
        let kp = fixed_keypair();
        let did = "did:web:agentid.rs:usr_x:abc";
        let client = AgentIdClient::new(server.uri());
        client
            .sign_card(did, &kp.private_key, "usr_x", "abc")
            .await
            .unwrap();
        let received = server.received_requests().await.unwrap();
        let post = received
            .iter()
            .find(|r| r.method == wiremock::http::Method::POST)
            .unwrap();
        let body: Value = serde_json::from_slice(&post.body).unwrap();
        let lines: Vec<&str> = body["statement"].as_str().unwrap().split('\n').collect();
        assert_eq!(lines[0], CARD_STATEMENT_PREFIX);
        assert_eq!(lines[2], card.as_str());
        assert!(verify(
            &kp.public_key,
            body["statement"].as_str().unwrap(),
            body["signature"].as_str().unwrap(),
        ));
    }
}
