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
    // Isolate from any lab-installed catalog on this machine: the load below
    // merges opts.entries with the on-disk config and card files.
    set_env("ASSAY_AGENTS_FILE", "/nonexistent-assay-agents/agents.lua");
    set_env("ASSAY_AGENTS_DIR", "/nonexistent-assay-agents/agents.d");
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

#[tokio::test]
async fn a2a_cards_load_from_dir_and_advertise_only_refuses_ask() {
    set_env("AGENTS_TEST_TOKEN_C", "card-token");
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .and(header("authorization", "Bearer card-token"))
        .respond_with(ResponseTemplate::new(200).set_body_string("card-ok"))
        .mount(&mock)
        .await;
    let uri = mock.uri();
    let dir = std::env::temp_dir().join("assay-agents-cards-test");
    std::fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.to_string_lossy().replace('\\', "/");

    let script = r#"
local dir = "__DIR__"
local fh = io.open(dir .. "/grokbot.lua", "w")
assert.not_nil(fh)
fh:write([[
return {
  name = "grokbot",
  version = "1.2.0",
  description = "Browser-capable head agent (card stub)",
  skills = { { id = "browser", name = "Browser tasks", tags = { "web" } } },
  transport = "webhook",
  url = "__URI__/hook",
  auth = { type = "bearer", token_env = "AGENTS_TEST_TOKEN_C" },
  reply = { mode = "sync" },
  cost = "per_request",
}
]])
fh:close()
local fh2 = io.open(dir .. "/muse.lua", "w")
assert.not_nil(fh2)
fh2:write([[
return {
  name = "muse",
  version = "0.3.0",
  description = "Lab coding agent (advertise-only)",
  skills = { "coding", "review" },
}
]])
fh2:close()

local agents = require("assay.agents")
local cat, err = agents.catalog.load({ dir = dir })
if not cat then error(tostring(err)) end

local muse = agents.catalog.describe(cat, "muse")
assert.eq(muse.dispatchable, false)
assert.eq(muse.version, "0.3.0")
assert.eq(muse.skills[1].id, "coding")

local grok = agents.catalog.describe(cat, "grokbot")
assert.eq(grok.dispatchable, true)
assert.eq(grok.version, "1.2.0")
assert.eq(grok.skills[1].id, "browser")

local card = agents.catalog.card(cat, "grokbot")
assert.eq(card.name, "grokbot")
assert.eq(card.version, "1.2.0")
assert.eq(card.skills[1].id, "browser")
assert.eq(card.supportedInterfaces[1].type, "webhook")
assert.eq(card.auth, nil)

local res, aerr = agents.ask("muse", { request = "hi" }, cat)
assert.eq(res, nil)
assert.eq(aerr.code, "not_dispatchable")

local asked, kerr = agents.ask("grokbot", { agent = "tester", request = "card ask" }, cat)
if not asked then error(tostring(kerr)) end
assert.eq(asked.status, 200)
assert.eq(asked.reply, "card-ok")
"#
    .replace("__DIR__", &dir_s)
    .replace("__URI__", &uri);

    run_lua(&script).await.unwrap();
    let _ = std::fs::remove_file(dir.join("grokbot.lua"));
    let _ = std::fs::remove_file(dir.join("muse.lua"));
}

#[tokio::test]
async fn command_transport_runs_and_replies() {
    let dir = std::env::temp_dir().join("assay-agents-command-test");
    std::fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.to_string_lossy().replace('\\', "/");

    let script = r#"
local dir = "__DIR__"
local agents = require("assay.agents")

-- Sync: the command prints the request file; the reply is its stdout.
local res, err = agents.ask({
  id = "echoagent",
  transport = "command",
  command = "cat {request_file}",
  request_dir = dir,
  reply = { mode = "sync" },
}, { agent = "tester", request = "run the command path", why = "command test" })
if not res then error(tostring(err)) end
assert.eq(res.status, 0)
assert.not_nil(res.reply:find("run the command path", 1, true))
assert.not_nil(res.reply:find('"agent":"tester"', 1, true))

-- File mode: the command copies the request file to the reply path.
local reply_path = dir .. "/tester-echoagent.md"
local res2, err2 = agents.ask({
  id = "echoagent",
  transport = "command",
  command = "cp {request_file} {reply_path}",
  request_dir = dir,
  reply = { mode = "file", dir = dir },
}, { agent = "tester", request = "file please", reply_path = reply_path, wait = 5 })
if not res2 then error(tostring(err2)) end
assert.eq(res2.reply_path, reply_path)
assert.not_nil(res2.reply:find("file please", 1, true))

-- A nonzero exit is a coded failure, not a crash.
local res3, err3 = agents.ask({
  id = "echoagent",
  transport = "command",
  command = "echo boom 1>&2; exit 7",
  request_dir = dir,
  reply = { mode = "sync" },
}, { agent = "tester", request = "fail please" })
assert.eq(res3, nil)
assert.eq(err3.code, "command_error")
assert.eq(err3.status, 7)

-- The catalog lists command entries as dispatchable, without the command.
local cat = agents.catalog.load({ entries = { {
  id = "echoagent",
  transport = "command",
  command = "cat {request_file}",
  reply = { mode = "sync" },
} } })
local described = agents.catalog.describe(cat, "echoagent")
assert.eq(described.dispatchable, true)
assert.eq(described.transport, "command")
assert.eq(described.command, nil)
"#
    .replace("__DIR__", &dir_s);

    run_lua(&script).await.unwrap();
    let _ = std::fs::remove_file(dir.join("tester-echoagent.md"));
}
