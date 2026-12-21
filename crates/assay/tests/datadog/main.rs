#[path = "../common/mod.rs"]
mod common;

use common::run_lua;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const V1: &str = "/api/v2/llm-obs/v1";

fn script(uri: &str, body: &str) -> String {
    format!(
        r#"
        local datadog = require("assay.datadog")
        local c = datadog.client({{ api_key = "k", app_key = "a", base_url = "{uri}", retry_delay_s = 0 }})
        {body}
    "#
    )
}

#[tokio::test]
async fn test_require_datadog_and_client_sections() {
    run_lua(
        r#"
        local datadog = require("assay.datadog")
        assert.not_nil(datadog.client)
        local c = datadog.client({ api_key = "k", app_key = "a", site = "example.com" })
        assert.not_nil(c.projects)
        assert.not_nil(c.datasets)
        assert.not_nil(c.experiments)
        assert.not_nil(c.search_spans)
        assert.eq(c.site, "example.com")
        assert.eq(c.base_url, "https://api.example.com")
        assert.eq(c.authenticated, true)
    "#,
    )
    .await
    .unwrap();
}

// The only test that touches DD_* env vars; every other test passes its
// options explicitly, so parallel runs cannot cross-contaminate.
#[tokio::test]
async fn test_datadog_client_env_defaults() {
    // SAFETY: DD_SITE/DD_API_KEY/DD_APP_KEY are set only by this test.
    unsafe {
        std::env::set_var("DD_SITE", "us3.datadoghq.com");
        std::env::set_var("DD_API_KEY", "env-key");
        std::env::set_var("DD_APP_KEY", "env-app");
    }
    let result = run_lua(
        r#"
        local datadog = require("assay.datadog")
        local c = datadog.client({})
        assert.eq(c.site, "us3.datadoghq.com")
        assert.eq(c.base_url, "https://api.us3.datadoghq.com")
        assert.eq(c.authenticated, true)
    "#,
    )
    .await;
    unsafe {
        std::env::remove_var("DD_SITE");
        std::env::remove_var("DD_API_KEY");
        std::env::remove_var("DD_APP_KEY");
    }
    result.unwrap();
}

#[tokio::test]
async fn test_datadog_sends_both_key_headers() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{V1}/projects")))
        .and(header("DD-API-KEY", "k"))
        .and(header("DD-APPLICATION-KEY", "a"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": [{"id": "p1"}]})),
        )
        .mount(&server)
        .await;

    let body = r#"assert.eq(#c.projects:list(), 1)"#;
    run_lua(&script(&server.uri(), body)).await.unwrap();
}

#[tokio::test]
async fn test_datadog_project_find_or_create() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{V1}/projects")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{V1}/projects")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": {"id": "p9", "attributes": {"name": "nightly"}}
        })))
        .mount(&server)
        .await;

    let body = r#"
        local p = c.projects:find_or_create("nightly", "desc")
        assert.eq(p.id, "p9")
        assert.eq(p.attributes.name, "nightly")
    "#;
    run_lua(&script(&server.uri(), body)).await.unwrap();
}

#[tokio::test]
async fn test_datadog_project_find_or_create_returns_existing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{V1}/projects")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "p1", "attributes": {"name": "nightly"}}]
        })))
        .mount(&server)
        .await;
    // No create mock: a create call would 404 and fail the run, so returning
    // p1 proves find_or_create did not create.
    let body = r#"
        assert.eq(c.projects:find_or_create("nightly").id, "p1")
    "#;
    run_lua(&script(&server.uri(), body)).await.unwrap();
}

#[tokio::test]
async fn test_datadog_datasets_create_list_versions_append() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("{V1}/p1/datasets")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": {"id": "d1", "attributes": {"name": "golden"}}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{V1}/p1/datasets")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "d1"}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{V1}/p1/datasets/d1/versions")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "v1", "attributes": {"version_number": 3}}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{V1}/p1/datasets/d1/records")))
        .and(body_string_contains("\"expected_output\":\"hello\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "r1", "input": "hi"}]
        })))
        .mount(&server)
        .await;

    let body = r#"
        local d = c.datasets:create("p1", "golden", { description = "smoke set" })
        assert.eq(d.id, "d1")
        assert.eq(#c.datasets:list("p1"), 1)
        assert.eq(c.datasets:versions("p1", "d1")[1].attributes.version_number, 3)
        local appended = c.datasets:append_records("p1", "d1", {
          { input = "hi", expected_output = "hello", metadata = { suite = "smoke" } },
        })
        assert.eq(appended[1].id, "r1")
    "#;
    run_lua(&script(&server.uri(), body)).await.unwrap();
}

#[tokio::test]
async fn test_datadog_experiment_create_requires_project() {
    run_lua(
        r#"
        local datadog = require("assay.datadog")
        local c = datadog.client({ api_key = "k", base_url = "http://127.0.0.1:1" })
        local ok = pcall(function() return c.experiments:create({ name = "x" }) end)
        assert.eq(ok, false)
        local ok2 = pcall(function() return c.experiments:create({ project_id = "p1" }) end)
        assert.eq(ok2, false)
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_datadog_experiment_create_and_push_results() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("{V1}/experiments")))
        .and(body_string_contains("\"project_id\":\"p1\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": {"id": "e1"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{V1}/experiments/e1/events")))
        .and(body_string_contains("\"label\":\"faithfulness\""))
        .and(body_string_contains("\"assessment\":\"pass\""))
        .and(body_string_contains("\"span_id\":\"s1\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": {"ok": true}
        })))
        .mount(&server)
        .await;

    let body = r#"
        local exp = c.experiments:create({
          project_id = "p1", dataset_id = "d1", name = "nightly",
          metadata = { suite = "smoke" },
        })
        assert.eq(exp.id, "e1")
        local pushed = c.experiments:push_results("e1", {
          {
            span_id = "s1", trace_id = "t1", name = "eval_task",
            project_id = "p1", dataset_id = "d1", duration_s = 1.5,
            input = "hi", output = "hello",
            metrics = {
              { label = "faithfulness", assessment = "pass", score_value = 0.9 },
            },
          },
        })
        assert.eq(pushed.ok, true)
    "#;
    run_lua(&script(&server.uri(), body)).await.unwrap();
}

#[tokio::test]
async fn test_datadog_search_spans_posts_filter() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("{V1}/spans/events/search")))
        .and(body_string_contains("\"trace_id\":\"t1\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": {"data": [{"trace_id": "t1"}]}
        })))
        .mount(&server)
        .await;

    let body = r#"
        local found = c:search_spans({ trace_id = "t1", limit = 5 })
        assert.not_nil(found)
        assert.eq(found.data[1].trace_id, "t1")
    "#;
    run_lua(&script(&server.uri(), body)).await.unwrap();
}

#[tokio::test]
async fn test_datadog_retries_429_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("{V1}/projects")))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "0")
                .set_body_string("slow down"),
        )
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{V1}/projects")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": {"id": "p1", "attributes": {"name": "nightly"}}
        })))
        .mount(&server)
        .await;

    let body = r#"
        local datadog = require("assay.datadog")
        local c = datadog.client({
          api_key = "k", base_url = "BASEURL", retry_delay_s = 0.01, max_retries = 3,
        })
        assert.eq(c.projects:create("nightly").id, "p1")
    "#;
    run_lua(&script(&server.uri(), body).replace("BASEURL", &server.uri()))
        .await
        .unwrap();
}

#[tokio::test]
async fn test_datadog_non_retryable_error_includes_status_and_body() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{V1}/projects")))
        .respond_with(ResponseTemplate::new(400).set_body_string("bad request here"))
        .mount(&server)
        .await;

    let body = r#"return c.projects:list()"#;
    let result = run_lua(&script(&server.uri(), body)).await;
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("HTTP 400"), "got: {err}");
    assert!(err.contains("bad request here"), "got: {err}");
}

#[tokio::test]
async fn test_datadog_retry_exhaustion_raises() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{V1}/projects")))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;

    let body = r#"
        local datadog = require("assay.datadog")
        local c = datadog.client({
          api_key = "k", base_url = "BASEURL", retry_delay_s = 0, max_retries = 1,
        })
        return c.projects:list()
    "#;
    let full = script(&server.uri(), body).replace("BASEURL", &server.uri());
    let result = run_lua(&full).await;
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("HTTP 500"), "got: {err}");
}
