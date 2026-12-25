use crate::{answering, refused, run, sent};

#[tokio::test]
async fn clickup_link_and_editor_tokens_are_removed_at_every_depth() {
    let task = serde_json::json!({
        "name": "t", "sharing": { "public": true, "token": "dummy-secret" },
        "subtasks": [{ "sharing": { "token": "dummy-secret" } }],
    });
    let reply = serde_json::json!({
        "name": "t", "sharing": { "token": "dummy-secret" }, "tasks": [task],
        "goals": [{ "editor_token": "dummy-secret" }],
        "folders": [{ "goals": [{ "editor_token": "dummy-secret" }] }],
        "goal": { "editor_token": "dummy-secret" },
    });
    let server = answering(reply).await;
    run(
        &server,
        r#"local c = require("assay.clickup").client({ token = "dummy", base_url = BASE })
        for _, reply in ipairs({ c.tasks:page("L"), c.tasks:list("L"), c.tasks:get("T"),
            c.tasks:create("L", {}), c.goals:list("1"), c.goals:get("g") }) do
            local text = json.encode(reply)
            if text:find("dummy-secret", 1, true) then error(text) end
        end"#,
    )
    .await;
}

const DATADOG: &str = r#"local c = require("assay.datadog").client({ api_key = "dummy",
    base_url = BASE, max_retries = 2, retry_delay_s = 0 })"#;

#[tokio::test]
async fn datadog_repeats_a_failed_read_but_not_a_failed_write() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::any())
        .respond_with(wiremock::ResponseTemplate::new(500))
        .mount(&server)
        .await;
    run(
        &server,
        &format!(
            r#"{DATADOG}
            assert.eq(pcall(c.projects.create, c.projects, "n"), false)"#
        ),
    )
    .await;
    assert_eq!(sent(&server).await.len(), 1);
    run(
        &server,
        &format!(
            r#"{DATADOG}
            assert.eq(pcall(c.projects.list, c.projects), false)
            assert.eq(pcall(c.search_spans, c, {{}}), false)"#
        ),
    )
    .await;
    assert_eq!(sent(&server).await.len(), 7);
}

#[tokio::test]
async fn datadog_span_filters_are_a_fixed_list() {
    refused(
        DATADOG,
        "unknown option",
        &[r#"c:search_spans({ filter = { anything = 1 } })"#],
    )
    .await;
}

const PLANE: &str = r#"local c = require("assay.plane").client({ api_key = "dummy",
    workspace = "ws", base_url = BASE })"#;

#[tokio::test]
async fn plane_comment_text_is_escaped() {
    let server = answering(serde_json::json!({})).await;
    run(
        &server,
        &format!(r#"{PLANE} c.comments:create("P", "I", "<img src=x> & \"q\"")"#),
    )
    .await;
    let requests = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(
        body["comment_html"],
        "<p>&lt;img src=x&gt; &amp; &quot;q&quot;</p>"
    );
}

#[tokio::test]
async fn plane_external_comments_need_the_explicit_option() {
    refused(
        PLANE,
        "external",
        &[
            r#"c.comments:create("P", "I", { comment_html = "x", access = "EXTERNAL" })"#,
            r#"c.comments:create("P", "I", { comment_html = "x", access = "external" })"#,
        ],
    )
    .await;
    let server = answering(serde_json::json!({})).await;
    run(
        &server,
        &format!(
            r#"{PLANE} c.comments:create("P", "I", {{ comment_html = "x", access = "EXTERNAL" }},
                {{ external = true }})"#
        ),
    )
    .await;
    assert_eq!(sent(&server).await.len(), 1);
}
