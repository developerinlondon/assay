//! Error text carries no credential.

use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::run_lua;
use crate::{run, sent};

async fn failing(status: u16, body: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(status).set_body_string(body))
        .mount(&server)
        .await;
    server
}

/// Runs `calls` against `body`; each must fail, say `code`, and repeat nothing secret.
async fn error_is_clean(status: u16, body: &str, setup: &str, code: &str, calls: &[&str]) {
    let server = failing(status, body).await;
    for call in calls {
        let script = format!(
            r#"local BASE = '{}'
            {setup}
            local ok, err = pcall(function() {call} end)
            if ok then error("did not fail") end
            local text = tostring(err)
            if text:find("dummy-secret", 1, true) then error("leaked: " .. text) end
            if not text:find("{code}", 1, true) then error("no code: " .. text) end"#,
            server.uri()
        );
        if let Err(error) = run_lua(&script).await {
            panic!("{call}: {error}");
        }
    }
}

const XML: &str = "<Error><Code>InvalidToken</Code>\
    <Message>The token dummy-secret-token is malformed</Message>\
    <Token-0>dummy-secret-token</Token-0></Error>";

const KEYS: &str = r#"region = "us-east-1", access_key = "dummy-secret-id",
    secret_key = "dummy-secret-key", session_token = "dummy-secret-token""#;

#[tokio::test]
async fn aws_errors_report_only_code_and_message() {
    let s3 = format!(r#"local c = require("assay.aws.s3").client({{ endpoint = BASE, {KEYS} }})"#);
    error_is_clean(
        400,
        XML,
        &s3,
        "InvalidToken",
        &[
            "c:list_buckets()",
            r#"c:list_objects("b")"#,
            r#"c:head_object("b", "k")"#,
        ],
    )
    .await;
    let ec2 =
        format!(r#"local c = require("assay.aws.ec2").client({{ endpoint = BASE, {KEYS} }})"#);
    error_is_clean(400, XML, &ec2, "InvalidToken", &["c:describe_instances()"]).await;
    let plain = format!(r#"local c = require("assay.s3").client({{ endpoint = BASE, {KEYS} }})"#);
    error_is_clean(
        400,
        XML,
        &plain,
        "InvalidToken",
        &[r#"c.objects:get("b", "k")"#, "c.buckets:list()"],
    )
    .await;
    let sts = format!(
        r#"local sts = require("assay.aws.sts")
        local creds = {{ {KEYS} }}"#
    );
    error_is_clean(
        400,
        XML,
        &sts,
        "InvalidToken",
        &[r#"sts.assume_role("arn:x", { credentials = creds, sts_endpoint = BASE })"#],
    )
    .await;
}

#[tokio::test]
async fn vendor_error_bodies_lose_the_secret_fields() {
    let gitlab = r#"{"message":"nope","runners_token":"dummy-secret"}"#;
    let github = r#"{"message":"nope","repo":{"temp_clone_token":"dummy-secret"}}"#;
    let clickup =
        r#"{"message":"nope","sharing":{"token":"dummy-secret"},"editor_token":"dummy-secret"}"#;
    error_is_clean(
        403,
        gitlab,
        r#"local c = require("assay.gitlab").client(BASE, { token = "k" })"#,
        "nope",
        &[
            "c.projects:get(1)",
            r#"c.issues:create("g/p", {})"#,
            r#"c.issues:update("g/p", 1, {})"#,
            r#"c.releases:delete("g/p", "v1")"#,
            r#"c.files:delete("g/p", "a", {})"#,
            r#"c.files:raw("g/p", "a")"#,
        ],
    )
    .await;
    error_is_clean(
        403,
        github,
        r#"local gh = require("assay.github")
        local c = gh.client({ token = "k", base_url = BASE })"#,
        "nope",
        &[
            r#"c.repos:get("o/r")"#,
            r#"c.issues:create("o/r", "t", "b")"#,
            r#"c.pulls:merge("o/r", 1)"#,
            r#"gh.latest_release("o", "r", { base_url = BASE })"#,
        ],
    )
    .await;
    error_is_clean(
        403,
        clickup,
        r#"local c = require("assay.clickup").client({ token = "k", base_url = BASE })"#,
        "nope",
        &[
            r#"c.tasks:get("T")"#,
            r#"c.tasks:create("L", {})"#,
            r#"c.tasks:delete("T")"#,
        ],
    )
    .await;
}

#[tokio::test]
async fn plane_allows_only_internal_access_without_the_option() {
    let server = failing(200, "{}").await;
    run(
        &server,
        r#"local c = require("assay.plane").client({ api_key = "k", workspace = "w", base_url = BASE })
        for _, access in ipairs({ " EXTERNAL ", "external\n", "other", 1 }) do
            assert.eq(pcall(c.comments.create, c.comments, "P", "I",
                { comment_html = "x", access = access }), false)
        end
        c.comments:create("P", "I", { comment_html = "x", access = "INTERNAL" })"#,
    )
    .await;
    assert_eq!(sent(&server).await.len(), 1);
}

#[tokio::test]
async fn table_query_values_are_written_as_arrays_or_refused() {
    let server = failing(200, "{}").await;
    run(
        &server,
        r#"local c = require("assay.gitlab").client(BASE, { token = "k" })
        assert.eq(pcall(c.merge_requests.list, c.merge_requests, "g/p",
            { ["not"] = { labels = "x" } }), false)
        assert.eq(pcall(c.jobs.list, c.jobs, "g/p", { scope = { { a = 1 } } }), false)
        c.jobs:list("g/p", { scope = { "failed", "success" } })
        local url = require("assay.url")
        assert.eq(pcall(url.encode_form, { a = { b = 1 } }), false)"#,
    )
    .await;
    assert_eq!(
        sent(&server).await,
        ["GET /api/v4/projects/g%2Fp/jobs?scope%5B%5D=failed&scope%5B%5D=success"]
    );
}
