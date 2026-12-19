//! The mail module is opt-in: absent unless `auto_enable_modules` (or the
//! `engine.modules` row) turns it on, and once on it answers only to
//! principals, never to the admin api-key.

use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const ADMIN_KEY: &str = "mail-module-test-key";

struct Engine {
    child: Child,
    port: u16,
    _tmp: tempfile::TempDir,
}

impl Engine {
    fn spawn(auto_enable: &str) -> Self {
        Self::spawn_with(auto_enable, "")
    }

    /// `auth_extra` lines go into the `[auth]` table.
    fn spawn_with(auto_enable: &str, auth_extra: &str) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("engine.toml");
        std::fs::write(
            &cfg_path,
            format!(
                r#"
{auto_enable}

[server]
bind_addr = "127.0.0.1:{port}"

[backend]
type = "sqlite"
path = "{db}"

[auth]
admin_api_keys = ["{ADMIN_KEY}"]
{auth_extra}

[vault.sealing]
allow_plaintext_kek = true

[logging]
level = "error"
format = "pretty"
"#,
                db = tmp.path().join("engine.db").display()
            ),
        )
        .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_assay-engine"))
            .args(["serve", "--config"])
            .arg(&cfg_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn engine");
        Self {
            child,
            port,
            _tmp: tmp,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    async fn wait_ready(&self, client: &reqwest::Client) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(r) = client
                .get(self.url("/api/v1/engine/core/active-modules"))
                .send()
                .await
                && r.status().is_success()
            {
                return;
            }
            assert!(Instant::now() < deadline, "engine did not become ready");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn active_modules(&self, client: &reqwest::Client) -> Vec<String> {
        let body: serde_json::Value = client
            .get(self.url("/api/v1/engine/core/active-modules"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        body["modules"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|m| m.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mail_is_off_by_default() {
    let engine = Engine::spawn("");
    let client = reqwest::Client::new();
    engine.wait_ready(&client).await;
    assert!(
        !engine
            .active_modules(&client)
            .await
            .contains(&"mail".to_string())
    );
    let r = client
        .get(engine.url("/api/v1/engine/messages/inbox"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        404,
        "an engine that did not opt in serves no mail routes"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn enabled_mail_authenticates_principals_not_the_admin_key() {
    let engine = Engine::spawn(r#"auto_enable_modules = ["mail"]"#);
    let client = reqwest::Client::new();
    engine.wait_ready(&client).await;
    assert!(
        engine
            .active_modules(&client)
            .await
            .contains(&"mail".to_string())
    );

    let anonymous = client
        .get(engine.url("/api/v1/engine/messages/inbox"))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);

    let admin = client
        .get(engine.url("/api/v1/engine/messages/inbox"))
        .bearer_auth(ADMIN_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(
        admin.status(),
        403,
        "the admin key is not a principal and cannot read anyone's mail"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mcp_endpoint_challenges_with_the_resource_metadata_url() {
    let engine = Engine::spawn(
        r#"auto_enable_modules = ["mail"]

[auth.oidc_provider]
enabled = true

[auth.oidc_provider.mcp]
resource = "https://neutronid.ai/mcp"
"#,
    );
    let client = reqwest::Client::new();
    engine.wait_ready(&client).await;

    let anonymous = client
        .post(engine.url("/mcp"))
        .json(&serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    assert_eq!(
        anonymous.headers()["www-authenticate"],
        "Bearer scope=\"messages\", resource_metadata=\"https://neutronid.ai/.well-known/oauth-protected-resource/mcp\""
    );

    let metadata: serde_json::Value = client
        .get(engine.url("/.well-known/oauth-protected-resource/mcp"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(metadata["resource"], "https://neutronid.ai/mcp");
}

/// The whole router (dashboard, mail, MCP, vault, bitwarden) with the OIDC
/// spec endpoints at the host root: an overlapping route panics at boot, so
/// reaching readiness is the assertion.
#[tokio::test(flavor = "multi_thread")]
async fn the_engine_boots_with_the_oidc_spec_at_the_root_mount() {
    let engine = Engine::spawn_with(
        r#"auto_enable_modules = ["mail"]

[auth.oidc_provider]
enabled = true

[auth.oidc_provider.mcp]
resource = "https://neutronid.ai/mcp"
"#,
        r#"public_url = "https://auth.example.com"
oidc_mount = """#,
    );
    let client = reqwest::Client::new();
    engine.wait_ready(&client).await;

    let discovery: serde_json::Value = client
        .get(engine.url("/.well-known/openid-configuration"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(discovery["issuer"], "https://auth.example.com");
    assert_eq!(
        discovery["token_endpoint"],
        "https://auth.example.com/token"
    );
    let old = client
        .get(engine.url("/auth/.well-known/openid-configuration"))
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 404, "the /auth mount must be gone");
    let mcp = client
        .post(engine.url("/mcp"))
        .json(&serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send()
        .await
        .unwrap();
    assert_eq!(mcp.status(), 401, "MCP still routed beside the root mount");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mcp_endpoint_is_absent_until_the_resource_is_configured() {
    let engine = Engine::spawn(r#"auto_enable_modules = ["mail"]"#);
    let client = reqwest::Client::new();
    engine.wait_ready(&client).await;
    let r = client
        .post(engine.url("/mcp"))
        .json(&serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
}

async fn preflight(
    client: &reqwest::Client,
    url: &str,
    origin: &str,
    method: &str,
    headers: &str,
) -> reqwest::Response {
    client
        .request(reqwest::Method::OPTIONS, url)
        .header("origin", origin)
        .header("access-control-request-method", method)
        .header("access-control-request-headers", headers)
        .send()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_console_origin_may_call_auth_and_messages_and_no_other_origin_may() {
    let engine = Engine::spawn_with(
        r#"auto_enable_modules = ["mail"]"#,
        r#"cors_allowed_origins = ["https://neutronid.ai"]"#,
    );
    let client = reqwest::Client::new();
    engine.wait_ready(&client).await;
    let allow = |r: &reqwest::Response, h: &str| {
        r.headers()
            .get(h)
            .map(|v| v.to_str().unwrap().to_ascii_lowercase())
            .unwrap_or_default()
    };

    let auth = preflight(
        &client,
        &engine.url("/api/v1/engine/auth/groups/g1"),
        "https://neutronid.ai",
        "PATCH",
        "content-type,x-agentid-tenant",
    )
    .await;
    assert!(auth.status().is_success(), "{}", auth.status());
    assert_eq!(
        allow(&auth, "access-control-allow-origin"),
        "https://neutronid.ai"
    );
    assert_eq!(allow(&auth, "access-control-allow-credentials"), "true");
    assert!(allow(&auth, "access-control-allow-methods").contains("patch"));
    assert!(allow(&auth, "access-control-allow-headers").contains("x-agentid-tenant"));

    let messages = preflight(
        &client,
        &engine.url("/api/v1/engine/messages/owner/unread"),
        "https://neutronid.ai",
        "GET",
        "x-agentid-tenant",
    )
    .await;
    assert!(messages.status().is_success(), "{}", messages.status());
    assert_eq!(
        allow(&messages, "access-control-allow-origin"),
        "https://neutronid.ai"
    );

    for url in [
        "/api/v1/engine/auth/whoami",
        "/api/v1/engine/messages/inbox",
    ] {
        let evil = preflight(&client, &engine.url(url), "https://evil.example", "GET", "").await;
        assert!(
            evil.headers().get("access-control-allow-origin").is_none(),
            "{url}"
        );
    }

    let get = client
        .get(engine.url("/api/v1/engine/messages/inbox"))
        .header("origin", "https://neutronid.ai")
        .send()
        .await
        .unwrap();
    assert_eq!(
        allow(&get, "access-control-allow-origin"),
        "https://neutronid.ai"
    );
    assert_eq!(allow(&get, "access-control-allow-credentials"), "true");
}
