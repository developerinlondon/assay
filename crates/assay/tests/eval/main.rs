#[path = "../common/mod.rs"]
mod common;

use common::{run_lua, run_lua_local};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn test_require_eval_and_validate_normalises_turns() {
    run_lua(
        r#"
        local eval = require("assay.eval")
        assert.not_nil(eval.run)
        assert.not_nil(eval.load)
        assert.not_nil(eval.validate)
        assert.not_nil(eval.http_adapter)
        assert.not_nil(eval.a2a_adapter)
        assert.not_nil(eval.compare)
        local set = {
          name = "smoke",
          tasks = {
            { id = "t1", input = "hello" },
            { id = "t2", turns = { { role = "user", content = "hi" }, { role = "assistant", text = "hey" } } },
          },
        }
        local validated = eval.validate(set)
        assert.eq(validated.tasks[1].turns[1].role, "user")
        assert.eq(validated.tasks[1].turns[1].content, "hello")
        assert.eq(validated.tasks[2].turns[2].content, "hey")
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_eval_validate_rejects_bad_sets() {
    run_lua(
        r#"
        local eval = require("assay.eval")
        local function rejected(set, why)
          local ok, err = pcall(eval.validate, set)
          assert.eq(ok, false, why)
          assert.not_nil(err)
        end
        rejected({}, "no tasks")
        rejected({ tasks = {} }, "empty tasks")
        rejected({ tasks = { { input = "x" } } }, "missing id")
        rejected({ tasks = {
          { id = "a", input = "x" }, { id = "a", input = "y" },
        } }, "duplicate id")
        rejected({ tasks = { { id = "a", input = "x", bogus = 1 } } }, "unknown task field")
        rejected({ tasks = {
          { id = "a", input = "x", turns = { { role = "user", content = "y" } } },
        } }, "input and turns")
        rejected({ tasks = { { id = "a", input = "x", skip = "s", xfail = "f" } } }, "skip and xfail")
        rejected({ tasks = {
          { id = "a", input = "x", expect = { facts = { { kind = "wat" } } } },
        } }, "bad fact kind")
        rejected({ tasks = {
          { id = "a", input = "x", expect = { facts = { { kind = "numeric", value = 1, tolerance = -1 } } } },
        } }, "negative tolerance")
        rejected({ tasks = {
          { id = "a", input = "x", expect = { tools = { { name = "t", any_of = { "u" } } } } },
        } }, "tool name and any_of")
        rejected({ tasks = {
          { id = "a", input = "x", expect = { bogus = {} } },
        } }, "unknown expect field")
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_eval_load_yaml_file_and_run() {
    run_lua(
        r#"
        local eval = require("assay.eval")
        local dir = fs.tempdir()
        local path = dir .. "/set.yaml"
        fs.write(path, [[
name: from-yaml
tasks:
  - id: greeting
    input: "Say hello"
    tags: [smoke]
    expect:
      facts:
        - kind: contains
          text: hello
        - kind: numeric
          value: 42
          tolerance: 0.5
]])
        local set = eval.load(path)
        assert.eq(set.name, "from-yaml")
        local adapter = {}
        function adapter:run(task, ctx)
          return { text = "hello, the answer is 42" }
        end
        local results = eval.run(set, adapter)
        assert.eq(results.passed, 1)
        assert.eq(results.tasks[1].status, "pass")
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_eval_run_pass_fail_skip_xfail_stats_and_trace() {
    run_lua(
        r#"
        local eval = require("assay.eval")
        local calls = {}
        local seen_ctx = {}
        local adapter = {}
        function adapter:run(task, ctx)
          calls[task.id] = (calls[task.id] or 0) + 1
          seen_ctx[task.id] = ctx
          local total_s = task.id == "t1" and 0.1 or 0.3
          return {
            text = "hello 42",
            tool_calls = { { name = "web_search", args = { q = "x", limit = 3 } } },
            timings = { total_s = total_s },
            usage = { input_tokens = 10, output_tokens = 5, cost_usd = 0.01 },
          }
        end
        local results = eval.run({
          name = "suite",
          tasks = {
            {
              id = "t1", input = "hi", tags = { "smoke" },
              expect = {
                tools = { { name = "search", args_subset = { q = "x" } } },
                tool_equivalents = { search = { "web_search" } },
                facts = {
                  { kind = "contains", text = "hello" },
                  { kind = "numeric", value = 42, tolerance = 0.5 },
                  { kind = "regex", pattern = "^hello" },
                },
              },
            },
            {
              id = "t2", input = "hi", tags = { "smoke" },
              expect = { facts = { { kind = "contains", text = "bye" } } },
            },
            { id = "t3", input = "hi", skip = "not today" },
            {
              id = "t4", input = "hi", xfail = "known bug #1",
              expect = { facts = { { kind = "contains", text = "nope" } } },
            },
          },
        }, adapter)
        assert.eq(results.total, 4)
        assert.eq(results.passed, 1)
        assert.eq(results.failed, 1)
        assert.eq(results.skipped, 1)
        assert.eq(results.xfailed, 1)
        assert.eq(results.errored, 0)
        assert.eq(results.ok, false)
        assert.eq(results.pass_rate, 0.5)
        assert.eq(results.by_tag.smoke.passed, 1)
        assert.eq(results.by_tag.smoke.failed, 1)
        assert.eq(results.by_tag.smoke.pass_rate, 0.5)
        assert.eq(results.tasks[1].status, "pass")
        assert.eq(results.tasks[2].status, "fail")
        assert.eq(results.tasks[3].status, "skipped")
        assert.eq(results.tasks[3].reason, "not today")
        assert.eq(results.tasks[4].status, "xfail")
        assert.eq(calls.t3, nil)
        assert.eq(#results.tasks[1].trace_id, 32)
        assert.eq(results.tasks[1].traceparent:sub(1, 3), "00-")
        assert.eq(seen_ctx.t1.traceparent, results.tasks[1].traceparent)
        assert.eq(seen_ctx.t1.trace_id, results.tasks[1].trace_id)
        assert.gt(results.total_cost_usd, 0.029)
        assert.lt(results.total_cost_usd, 0.031)
        assert.eq(results.latency.median_s, 0.3)
        assert.eq(results.latency.p95_s, 0.3)
        local labels = {}
        for _, check_entry in ipairs(results.tasks[1].checks) do
          labels[check_entry.label] = true
        end
        assert.eq(labels["tool:search|web_search"], true)
        assert.eq(labels["fact:contains"], true)
        assert.eq(labels["fact:numeric"], true)
        assert.eq(labels["fact:regex"], true)
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_eval_code_check_callback() {
    run_lua(
        r#"
        local eval = require("assay.eval")
        local adapter = {}
        function adapter:run(task, ctx)
          return { text = task.id == "good" and "hi" or "hello" }
        end
        local results = eval.run({
          tasks = {
            {
              id = "good", input = "x",
              expect = { code = function(task, reply, c)
                c:eq(reply.text, "hi")
                c:contains(reply.text, "h")
              end },
            },
            {
              id = "bad", input = "x",
              expect = { code = function(task, reply, c)
                error("explode")
              end },
            },
          },
        }, adapter)
        assert.eq(results.tasks[1].status, "pass")
        assert.eq(results.tasks[2].status, "fail")
        local labels = {}
        for _, check_entry in ipairs(results.tasks[2].checks) do
          labels[check_entry.label] = true
        end
        assert.eq(labels.code, true)
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_eval_judge_function_and_refusals() {
    run_lua(
        r#"
        local eval = require("assay.eval")
        local adapter = { model = "target-1" }
        local calls = 0
        function adapter:run(task, ctx)
          calls = calls + 1
          return { text = "good work" }
        end
        local set = {
          tasks = {
            { id = "t1", input = "x", expect = { judge = true } },
          },
        }
        local results = eval.run(set, adapter, {
          judge = function(task, reply)
            return reply.text:find("good", 1, true) ~= nil, "looks good"
          end,
        })
        assert.eq(results.tasks[1].status, "pass")
        assert.eq(results.tasks[1].checks[1].label, "judge")

        local ok_missing, err_missing = pcall(eval.run, set, adapter)
        assert.eq(ok_missing, false)
        assert.not_nil(string.find(tostring(err_missing), "judge", 1, true))

        local before = calls
        local ok_same, err_same = pcall(eval.run, set, adapter, {
          judge = { kind = "openai", url = "http://127.0.0.1:1", model = "target-1" },
        })
        assert.eq(ok_same, false)
        assert.not_nil(string.find(tostring(err_same), "same as the target", 1, true))
        assert.eq(calls, before)
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_eval_infra_retries_and_error_classification() {
    run_lua(
        r#"
        local eval = require("assay.eval")
        local flaky_calls = 0
        local flaky = {}
        function flaky:run(task, ctx)
          flaky_calls = flaky_calls + 1
          if flaky_calls < 3 then error("HTTP 503 unavailable") end
          return { text = "ok" }
        end
        local set = { tasks = { { id = "t1", input = "x" } } }
        local recovered = eval.run(set, flaky, { retries = 2, retry_backoff_s = 0 })
        assert.eq(recovered.tasks[1].status, "pass")
        assert.eq(recovered.tasks[1].attempts, 3)

        local down = {}
        function down:run(task, ctx) error("HTTP 503 unavailable") end
        local exhausted = eval.run(set, down, { retries = 1, retry_backoff_s = 0 })
        assert.eq(exhausted.tasks[1].status, "error")
        assert.eq(exhausted.tasks[1].error_kind, "infra")
        assert.eq(exhausted.tasks[1].attempts, 2)
        assert.eq(exhausted.errored, 1)

        local buggy = {}
        function buggy:run(task, ctx) error("boom bug") end
        local adapter_error = eval.run(set, buggy, { retries = 2, retry_backoff_s = 0 })
        assert.eq(adapter_error.tasks[1].status, "error")
        assert.eq(adapter_error.tasks[1].error_kind, "adapter")
        assert.eq(adapter_error.tasks[1].attempts, 1)
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_eval_timeout_is_an_infra_error() {
    run_lua(
        r#"
        local eval = require("assay.eval")
        local slow = {}
        function slow:run(task, ctx)
          sleep(0.05)
          return { text = "late" }
        end
        local results = eval.run(
          { tasks = { { id = "t1", input = "x" } } }, slow, { timeout_s = 0.01 })
        assert.eq(results.tasks[1].status, "error")
        assert.eq(results.tasks[1].error_kind, "infra")
        assert.not_nil(string.find(results.tasks[1].error, "timeout", 1, true))
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_eval_concurrency_preserves_order() {
    run_lua_local(
        r#"
        local eval = require("assay.eval")
        local adapter = {}
        function adapter:run(task, ctx)
          sleep(0.02)
          return { text = "ok " .. task.id }
        end
        local tasks = {}
        for i = 1, 5 do
          tasks[i] = { id = "t" .. i, input = "x" }
        end
        local results = eval.run({ tasks = tasks }, adapter, { concurrency = 2 })
        assert.eq(results.passed, 5)
        for i = 1, 5 do
          assert.eq(results.tasks[i].id, "t" .. i)
        end
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_eval_min_pass_rate_behaviour() {
    run_lua(
        r#"
        local eval = require("assay.eval")
        local adapter = {}
        function adapter:run(task, ctx) return { text = "no" } end
        local set = { tasks = {
          { id = "t1", input = "x", expect = { facts = { { kind = "contains", text = "yes" } } } },
        } }
        local returned = eval.run(set, adapter, {
          min_pass_rate = 0.9, min_pass_rate_behavior = "return",
        })
        assert.eq(returned.pass_rate, 0)
        local ok, err = pcall(eval.run, set, adapter, { min_pass_rate = 0.9 })
        assert.eq(ok, false)
        assert.not_nil(string.find(tostring(err), "below min_pass_rate", 1, true))
    "#,
    )
    .await
    .unwrap();
}

fn script(uri: &str, body: &str) -> String {
    format!(
        "local eval = require(\"assay.eval\")\n{}",
        body.replace("__URI__", uri)
    )
}

async fn mock_json(server: &MockServer, route: &str, body: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path(route.to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

#[tokio::test]
async fn test_eval_http_adapter_openai_shape_and_traceparent() {
    let server = MockServer::start().await;
    mock_json(
        &server,
        "/chat",
        serde_json::json!({
            "model": "target-1",
            "choices": [{
                "message": {
                    "content": "hi there",
                    "tool_calls": [{
                        "function": {"name": "search", "arguments": "{\"q\": \"x\"}"}
                    }]
                }
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2}
        }),
    )
    .await;

    let body = r#"
        local seen_traceparent = nil
        local adapter = eval.http_adapter({
          url = "__URI__/chat", model = "target-1",
          request_mapper = function(task, ctx, request_body)
            seen_traceparent = ctx.traceparent
            return request_body
          end,
        })
        local results = eval.run({ tasks = {
          {
            id = "t1", input = "hello?",
            expect = {
              tools = { { name = "search", args_subset = { q = "x" } } },
              facts = { { kind = "contains", text = "hi" } },
            },
          },
        } }, adapter)
        assert.eq(results.tasks[1].status, "pass")
        assert.eq(results.tasks[1].reply.usage.input_tokens, 3)
        assert.eq(seen_traceparent, results.tasks[1].traceparent)
    "#;
    run_lua(&script(&server.uri(), body)).await.unwrap();
}

#[tokio::test]
async fn test_eval_http_adapter_503_is_infra_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat"))
        .respond_with(ResponseTemplate::new(503).set_body_string("down"))
        .mount(&server)
        .await;

    let body = r#"
        local adapter = eval.http_adapter({ url = "__URI__/chat" })
        local results = eval.run(
          { tasks = { { id = "t1", input = "x" } } },
          adapter, { retries = 1, retry_backoff_s = 0 })
        assert.eq(results.tasks[1].status, "error")
        assert.eq(results.tasks[1].error_kind, "infra")
        assert.eq(results.tasks[1].attempts, 2)
    "#;
    run_lua(&script(&server.uri(), body)).await.unwrap();
}

#[tokio::test]
async fn test_eval_a2a_adapter_extracts_artifact_text() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/a2a"))
        .and(body_string_contains("\"message/send\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {
                "kind": "task",
                "status": {"state": "completed"},
                "artifacts": [{"parts": [{"kind": "text", "text": "a2a hello"}]}]
            }
        })))
        .mount(&server)
        .await;

    let body = r#"
        local adapter = eval.a2a_adapter({ url = "__URI__/a2a" })
        local results = eval.run({ tasks = {
          {
            id = "t1", input = "hi",
            expect = { facts = { { kind = "contains", text = "a2a hello" } } },
          },
        } }, adapter)
        assert.eq(results.tasks[1].status, "pass")
        assert.eq(results.tasks[1].reply.meta.status, "completed")
    "#;
    run_lua(&script(&server.uri(), body)).await.unwrap();
}

#[tokio::test]
async fn test_eval_judge_openai_and_anthropic_endpoints() {
    let server = MockServer::start().await;
    mock_json(
        &server,
        "/v1/chat/completions",
        serde_json::json!({"choices": [{"message": {"content": "PASS because fine"}}]}),
    )
    .await;
    mock_json(
        &server,
        "/v1/messages",
        serde_json::json!({"content": [{"type": "text", "text": "FAIL nope"}]}),
    )
    .await;

    let body = r#"
        local adapter = { model = "target-1" }
        function adapter:run(task, ctx) return { text = "answer" } end
        local set = { tasks = {
          { id = "t1", input = "x", expect = { judge = true } },
        } }
        local openai_run = eval.run(set, adapter, {
          judge = { kind = "openai", url = "__URI__/v1", model = "judge-1" },
        })
        assert.eq(openai_run.tasks[1].status, "pass")
        local anthropic_run = eval.run(set, adapter, {
          judge = { kind = "anthropic", url = "__URI__", model = "judge-2" },
        })
        assert.eq(anthropic_run.tasks[1].status, "fail")
        assert.not_nil(string.find(anthropic_run.tasks[1].checks[1].msg, "FAIL", 1, true))
    "#;
    run_lua(&script(&server.uri(), body)).await.unwrap();
}

#[tokio::test]
async fn test_eval_reporters_json_markdown_junit() {
    run_lua(
        r#"
        local eval = require("assay.eval")
        local adapter = {}
        function adapter:run(task, ctx)
          return { text = task.id == "good" and "yes" or "no" }
        end
        local results = eval.run({
          name = "report-suite",
          tasks = {
            { id = "good", input = "x", expect = { facts = { { kind = "contains", text = "yes" } } } },
            { id = "bad<task>", input = "x", expect = { facts = { { kind = "contains", text = "yes" } } } },
          },
        }, adapter)
        local decoded = json.parse(eval.report_json(results))
        assert.eq(decoded.passed, 1)
        assert.eq(decoded.tasks[2].status, "fail")
        local markdown = eval.report_markdown(results)
        assert.not_nil(string.find(markdown, [[# Eval report: report-suite]], 1, true))
        assert.not_nil(string.find(markdown, "bad<task>", 1, true))
        local junit = eval.report_junit(results)
        assert.not_nil(string.find(junit, "<testsuite", 1, true))
        assert.not_nil(string.find(junit, "failures=\"1\"", 1, true))
        assert.not_nil(string.find(junit, "name=\"bad&lt;task&gt;\"", 1, true))
        assert.eq(eval.report(results, "JSON") ~= nil, true)
        local ok_bad = pcall(eval.report, results, "yaml")
        assert.eq(ok_bad, false)
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_eval_compare_baseline_vs_candidate() {
    run_lua(
        r#"
        local eval = require("assay.eval")
        local baseline = {
          pass_rate = 0.5, passed = 1, total = 3,
          tasks = {
            { id = "a", status = "pass", latency_s = 1.0 },
            { id = "b", status = "fail", latency_s = 2.0 },
            { id = "gone", status = "pass", latency_s = 1.0 },
          },
        }
        local candidate = {
          pass_rate = 0.5, passed = 1, total = 3,
          tasks = {
            { id = "a", status = "fail", latency_s = 1.5 },
            { id = "b", status = "pass", latency_s = 2.5 },
            { id = "new", status = "pass", latency_s = 0.5 },
          },
        }
        local diff = eval.compare(baseline, candidate)
        assert.eq(diff.tasks.a.change, "regression")
        assert.eq(diff.tasks.b.change, "improvement")
        assert.eq(diff.tasks.gone.change, "removed")
        assert.eq(diff.tasks.new.change, "added")
        assert.eq(diff.regressions[1], "a")
        assert.eq(diff.improvements[1], "b")
        assert.eq(diff.added[1], "new")
        assert.eq(diff.removed[1], "gone")
        assert.eq(diff.tasks.a.latency_delta_s, 0.5)
        assert.eq(diff.pass_rate_delta, 0)
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_eval_datadog_reporter_pushes_experiment() {
    let server = MockServer::start().await;
    mock_json(
        &server,
        "/api/v2/llm-obs/v1/experiments",
        serde_json::json!({"data": {"id": "e1"}}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/llm-obs/v1/experiments/e1/events"))
        .and(body_string_contains("\"label\":\"eval_pass\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": {"ok": true}
        })))
        .mount(&server)
        .await;

    let body = r#"
        local datadog = require("assay.datadog")
        local adapter = {}
        function adapter:run(task, ctx) return { text = "yes" } end
        local results = eval.run(
          { name = "nightly", tasks = {
            { id = "t1", input = "x", expect = { facts = { { kind = "contains", text = "yes" } } } },
          } },
          adapter,
          { datadog = {
            client = datadog.client({ api_key = "k", base_url = "__URI__", retry_delay_s = 0 }),
            project_id = "p1", dataset_id = "d1", experiment_name = "nightly-run",
          } })
        assert.eq(results.tasks[1].status, "pass")
        assert.eq(results.datadog_experiment.id, "e1")
    "#;
    run_lua(&script(&server.uri(), body)).await.unwrap();
}
