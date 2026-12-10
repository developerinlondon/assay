//! assay.agents against stub webhook and stub Vault/OpenBao servers.
//! Pins env and Vault bearer resolution, secret-free catalog listings,
//! coded failures for unknown agents, and the file-reply round trip.

#[path = "../common/mod.rs"]
mod common;

use common::run_lua;
use serde_json::json;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn set_env(k: &str, v: &str) {
    // SAFETY: each test owns a distinct variable name.
    unsafe { std::env::set_var(k, v) }
}

#[tokio::test]
async fn env_token_ask_posts_bearer_and_body() {
    set_env("AGENTS_TEST_TOKEN_A", "test-token-a");
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .and(header("authorization", "Bearer test-token-a"))
        .and(body_string_contains("\"request\":\"do the thing\""))
        .and(body_string_contains("\"agent\":\"tester\""))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;

    let uri = mock.uri();
    run_lua(&format!(
        r#"
local agents = require("assay.agents")
local res, err = agents.ask({{
  id = "stubhook",
  transport = "webhook",
  url = "{uri}/hook",
  auth = {{ type = "bearer", token_env = "AGENTS_TEST_TOKEN_A" }},
  reply = {{ mode = "sync" }},
}}, {{ agent = "tester", request = "do the thing", why = "stub test" }})
assert.not_nil(res)
assert.eq(res.status, 200)
assert.eq(res.reply, "ok")
"#
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn vault_refs_resolve_url_and_token() {
    set_env("AGENTS_TEST_VAULT_TOKEN", "vault-token-value");
    let mock = MockServer::start().await;
    let uri = mock.uri();
    Mock::given(method("GET"))
        .and(path("/v1/secrets/data/platform/grokbot/lab-requests"))
        .and(header("x-vault-token", "vault-token-value"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "data": {
                "url": format!("{uri}/hook"),
                "bearer_token": "tok-from-vault"
            }}
        })))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .and(header("authorization", "Bearer tok-from-vault"))
        .and(body_string_contains(
            "\"reply_path\":\"/tmp/replies/tester-stub.md\"",
        ))
        .respond_with(ResponseTemplate::new(202))
        .mount(&mock)
        .await;

    run_lua(&format!(
        r#"
local agents = require("assay.agents")
local vault = {{ addr = "{uri}", token_env = "AGENTS_TEST_VAULT_TOKEN",
  mount = "secrets", path = "platform/grokbot/lab-requests" }}
local entry = {{
  id = "grokbot",
  description = "Browser-capable head agent (stub)",
  can_do = {{ "browser tasks" }},
  transport = "webhook",
  url_from = {{ vault = vault, field = "url" }},
  auth = {{ type = "bearer", token_from = {{ vault = vault, field = "bearer_token" }} }},
  reply = {{ mode = "file", dir = "/tmp/replies" }},
  cost = "per_request",
}}
local res, err = agents.ask(entry, {{ agent = "tester", request = "check the console",
  why = "stub vault test", reply_path = "/tmp/replies/tester-stub.md" }})
assert.not_nil(res)
assert.eq(res.status, 202)
assert.eq(res.reply_path, "/tmp/replies/tester-stub.md")
-- Listing stays secret-free even though the raw entry holds references.
local cat = agents.catalog.load({{ entries = {{ entry }} }})
local list = agents.catalog.list(cat)
assert.eq(#list, 1)
assert.eq(list[1].id, "grokbot")
assert.eq(list[1].url_from, nil)
assert.eq(list[1].auth, nil)
assert.eq(list[1].reply_mode, "file")
assert.eq(list[1].cost, "per_request")
"#
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn unknown_agent_and_missing_request_fail_by_code() {
    run_lua(
        r#"
local agents = require("assay.agents")
local cat = agents.catalog.load({ entries = {} })
local res, err = agents.ask("nope", { request = "anything" }, cat)
assert.eq(res, nil)
assert.eq(err.code, "unknown_agent")
local res2, err2 = agents.ask("nope", {}, cat)
assert.eq(res2, nil)
assert.eq(err2.code, "missing_request")
local entry, err3 = agents.catalog.get(cat, "nope")
assert.eq(entry, nil)
assert.eq(err3.code, "unknown_agent")
"#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn file_reply_round_trips() {
    set_env("AGENTS_TEST_TOKEN_B", "test-token-b");
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&mock)
        .await;
    let uri = mock.uri();
    let dir = std::env::temp_dir().join("assay-agents-test");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("tester-reply.md");
    let path_s = path.to_string_lossy().replace('\\', "/");

    run_lua(&format!(
        r#"
local agents = require("assay.agents")
local path = "{path_s}"
local fh = io.open(path, "w")
assert.not_nil(fh)
fh:write("reply body here")
fh:close()
local res, err = agents.ask({{
  id = "filebot",
  transport = "webhook",
  url = "{uri}/hook",
  auth = {{ type = "bearer", token_env = "AGENTS_TEST_TOKEN_B" }},
  reply = {{ mode = "file", dir = "{dir}" }},
}}, {{ agent = "tester", request = "ping", reply_path = path, wait = 5 }})
assert.not_nil(res)
assert.eq(res.reply, "reply body here")
assert.eq(agents.reply({{ path = path }}), "reply body here")
local gone, rerr = agents.reply({{ path = path .. ".missing" }})
assert.eq(gone, nil)
assert.eq(rerr.code, "reply_not_found")
"#,
        dir = dir.to_string_lossy().replace('\\', "/"),
    ))
    .await
    .unwrap();
    let _ = std::fs::remove_file(&path);
}
