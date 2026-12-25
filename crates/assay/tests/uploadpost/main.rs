//! Upload-Post against a mock server: every call reaches the documented method,
//! path, query and JSON body with the key in the header, a publish leaves
//! exactly once, a partial failure is never reported as success, a poll is
//! bounded, and the key never surfaces in an error.

#[path = "../common/mod.rs"]
mod common;

use common::run_lua;
use serde_json::{Value, json};
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockBuilder, MockServer, ResponseTemplate};

const KEY: &str = "test-key-7f3a9c";

fn client(uri: &str, body: &str) -> String {
    format!(
        "local uploadpost = require(\"assay.uploadpost\")\n\
         local function check(v, m) if not v then error(m or \"check failed\") end end\n\
         local c = uploadpost.client({{ api_key = \"{KEY}\", base_url = \"{uri}/api\" }})\n{body}"
    )
}

async fn ok(server: &MockServer, body: &str) {
    run_lua(&client(&server.uri(), body)).await.unwrap();
}

async fn error_of(server: &MockServer, body: &str) -> String {
    run_lua(&client(&server.uri(), body))
        .await
        .expect_err("the call should have raised")
        .to_string()
}

fn reply(status: u16, body: Value) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(body)
}

fn route(verb: &str, at: &str) -> MockBuilder {
    Mock::given(method(verb))
        .and(path(at))
        .and(header("Authorization", format!("Apikey {KEY}").as_str()))
}

async fn once(server: &MockServer, request: MockBuilder, response: ResponseTemplate) {
    request.respond_with(response).expect(1).mount(server).await;
}

async fn mount(server: &MockServer, verb: &str, at: &str, response: ResponseTemplate) {
    once(server, route(verb, at), response).await;
}

async fn sent(server: &MockServer) -> Vec<wiremock::Request> {
    server.received_requests().await.unwrap()
}

fn accepted() -> ResponseTemplate {
    reply(
        200,
        json!({ "success": true, "request_id": "req-1", "total_platforms": 2 }),
    )
}

#[tokio::test]
async fn publish_video_sends_the_documented_json_body() {
    let server = MockServer::start().await;
    once(
        &server,
        route("POST", "/api/upload")        .and(header("Content-Type", "application/json"))
        .and(header("Idempotency-Key", "once-1"))
        .and(body_json(json!({
            "user": "demo", "platform": ["tiktok", "youtube"],
            "video": "https://example.com/v.mp4", "title": "T", "description": "D",
            "caption": "C", "scheduled_date": "2030-01-01T10:00:00", "timezone": "Europe/Madrid",
            "first_comment": "first", "external_id": "ext-1", "request_id": "mine-1",
            "privacyStatus": "unlisted", "tags": ["a", "b"], "async_upload": true
        }))),
        reply(
            202,
            json!({ "success": true, "job_id": "job-9", "scheduled_date": "2030-01-01T09:00:00Z" }),
        ),
    )
    .await;
    ok(
        &server,
        r#"
        local r = c:publish_video({
          profile = "demo", platforms = { "tiktok", "youtube" },
          video = "https://example.com/v.mp4", title = "T", description = "D", caption = "C",
          scheduled_date = "2030-01-01T10:00:00", timezone = "Europe/Madrid",
          first_comment = "first", external_id = "ext-1", request_id = "mine-1",
          idempotency_key = "once-1",
          options = { privacyStatus = "unlisted", tags = { "a", "b" } },
        })
        check(r.state == "scheduled", r.state)
        check(r.job_id == "job-9" and r.scheduled_date == "2030-01-01T09:00:00Z")
        check(#r.platforms == 0)
        "#,
    )
    .await;
}

#[tokio::test]
async fn publish_photos_and_text_are_asynchronous_and_return_the_request_id() {
    let server = MockServer::start().await;
    once(
        &server,
        route("POST", "/api/upload_photos").and(body_json(json!({
            "user": "demo", "platform": ["instagram"],
            "photos": ["https://example.com/1.jpg", "https://example.com/2.jpg"],
            "add_to_queue": true, "async_upload": true
        }))),
        accepted(),
    )
    .await;
    once(
        &server,
        route("POST", "/api/upload_text").and(body_json(json!({
            "user": "demo", "platform": ["x", "linkedin"], "title": "hello", "async_upload": true
        }))),
        accepted(),
    )
    .await;
    ok(
        &server,
        r#"
        local p = c:publish_photos({
          profile = "demo", platforms = { "instagram" }, queue = true,
          photos = { "https://example.com/1.jpg", "https://example.com/2.jpg" },
        })
        check(p.state == "accepted" and p.request_id == "req-1" and p.total_platforms == 2)
        local t = c:publish_text({ profile = "demo", platforms = { "x", "linkedin" }, title = "hello" })
        check(t.request_id == "req-1" and t.succeeded == nil)
        "#,
    )
    .await;
    for request in sent(&server).await {
        assert!(!request.headers.contains_key("idempotency-key"));
    }
}

#[tokio::test]
async fn a_synchronous_answer_keeps_each_platform_apart() {
    let server = MockServer::start().await;
    mount(
        &server,
        "POST",
        "/api/upload_text",
        reply(
            200,
            json!({ "success": true, "results": {
                "x": { "success": true, "url": "https://example.com/p" },
                "linkedin": { "success": false, "error": "expired" }
            } }),
        ),
    )
    .await;
    ok(
        &server,
        r#"
        local r = c:publish_text({ profile = "demo", platforms = { "x", "linkedin" }, title = "t" })
        check(r.state == "finished" and #r.platforms == 2)
        check(r.platforms[1].platform == "linkedin" and r.platforms[1].success == false)
        check(r.platforms[2].platform == "x" and r.platforms[2].success == true)
        "#,
    )
    .await;
}

#[tokio::test]
async fn a_publish_is_never_sent_twice() {
    for (status, unknown) in [
        (429, false),
        (400, false),
        (408, true),
        (409, true),
        (500, true),
        (503, true),
    ] {
        let server = MockServer::start().await;
        mount(
            &server,
            "POST",
            "/api/upload",
            reply(status, json!({ "message": "no" })),
        )
        .await;
        let text = error_of(
            &server,
            r#"c:publish_video({ profile = "demo", platforms = { "x" }, video = "https://example.com/v.mp4" })"#,
        )
        .await;
        assert!(text.contains(&format!("{status}")), "{status}: {text}");
        assert_eq!(text.contains("may have been accepted"), unknown, "{text}");
        assert_eq!(sent(&server).await.len(), 1, "HTTP {status} was retried");
    }
}

#[tokio::test]
async fn a_publish_answer_without_an_id_says_the_outcome_is_unknown() {
    for response in [
        reply(200, json!({ "success": true })),
        ResponseTemplate::new(200).set_body_string("<html>"),
    ] {
        let server = MockServer::start().await;
        mount(&server, "POST", "/api/upload_text", response).await;
        let text = error_of(
            &server,
            r#"c:publish_text({ profile = "demo", platforms = { "x" }, title = "t" })"#,
        )
        .await;
        assert!(text.contains("may have been accepted"), "{text}");
    }
}

#[tokio::test]
async fn a_dropped_connection_on_publish_says_the_outcome_is_unknown() {
    let script = format!(
        "local c = require(\"assay.uploadpost\").client({{ api_key = \"{KEY}\", \
         base_url = \"http://127.0.0.1:1\" }})\n\
         c:publish_text({{ profile = \"demo\", platforms = {{ \"x\" }}, title = \"t\" }})"
    );
    let text = run_lua(&script).await.unwrap_err().to_string();
    assert!(text.contains("did not complete"), "{text}");
    assert!(text.contains("may have been accepted"), "{text}");
    assert!(!text.contains(KEY), "{text}");
}

#[tokio::test]
async fn bad_arguments_are_refused_before_any_request() {
    let server = MockServer::start().await;
    let video = "video = \"https://example.com/v.mp4\"";
    let base = "profile = \"demo\", platforms = { \"x\" }";
    let cases = [
        (
            format!("c:publish_video({{ platforms = {{ \"x\" }}, {video} }})"),
            "profile is required",
        ),
        (
            format!("c:publish_video({{ profile = \"demo\", platforms = {{}}, {video} }})"),
            "platforms needs",
        ),
        (
            format!("c:publish_video({{ {base} }})"),
            "video is required",
        ),
        (
            format!("c:publish_video({{ {base}, video = \"/tmp/v.mp4\" }})"),
            "http(s) URL",
        ),
        (
            format!("c:publish_photos({{ {base}, photos = {{}} }})"),
            "photos needs",
        ),
        (format!("c:publish_text({{ {base} }})"), "title is required"),
        (
            format!("c:publish_video({{ {base}, {video}, schedule_date = \"2030\" }})"),
            "unknown post field schedule_date",
        ),
        (
            format!(
                "c:publish_video({{ {base}, {video}, queue = true, scheduled_date = \"2030\" }})"
            ),
            "cannot be used together",
        ),
        (
            format!("c:publish_video({{ {base}, {video}, options = {{ async_upload = false }} }})"),
            "options.async_upload",
        ),
        (
            format!("c:publish_video({{ {base}, {video}, options = {{ user = \"other\" }} }})"),
            "options.user",
        ),
        ("c:profile(\"..\")".into(), "single path segment"),
        ("c:scheduled_post(\"a/b\")".into(), "single path segment"),
        ("c:cancel_scheduled(\"\")".into(), "job_id is required"),
        ("c:status()".into(), "request_id or"),
        ("c:edit_scheduled(\"j\", {})".into(), "at least one change"),
        (
            "c:edit_scheduled(\"j\", { titel = \"x\" })".into(),
            "unknown scheduled post change",
        ),
        (
            "c:comments(\"demo\", \"instagram\", {})".into(),
            "post_id or post_url",
        ),
        ("c:analytics(\"demo\", {})".into(), "platforms needs"),
        ("c:create_profile(\"\")".into(), "username is required"),
        ("c:delete_profile()".into(), "username is required"),
    ];
    for (call, want) in cases {
        let text = error_of(&server, &call).await;
        assert!(text.contains(want), "{call} gave {text}, wanted {want}");
    }
    assert!(sent(&server).await.is_empty());
}

#[tokio::test]
async fn a_key_is_required() {
    let text = run_lua(r#"require("assay.uploadpost").client({ api_key = "  " })"#)
        .await
        .unwrap_err()
        .to_string();
    assert!(text.contains("api_key required"), "{text}");
}

#[tokio::test]
async fn http_errors_are_named_and_never_carry_the_key() {
    for (status, want) in [
        (401, "rejected the key"),
        (403, "plan or permission"),
        (402, "billing"),
        (
            429,
            "rate or plan limit reached (HTTP 429), retry after 30s",
        ),
        (418, "HTTP 418"),
    ] {
        let server = MockServer::start().await;
        let echoed = format!("{}{KEY} and {KEY}", "x".repeat(10));
        mount(
            &server,
            "GET",
            "/api/uploadposts/me",
            reply(
                status,
                json!({ "error_code": "some_code", "message": echoed }),
            )
            .insert_header("Retry-After", "30"),
        )
        .await;
        let text = error_of(&server, "c:me()").await;
        assert!(text.contains(want), "{status}: {text}");
        assert!(text.contains("some_code"), "{status}: {text}");
        assert!(text.contains("[redacted]"), "{status}: {text}");
        assert!(!text.contains(KEY), "{status}: {text}");
    }
}

#[tokio::test]
async fn a_key_cut_by_truncation_does_not_leak_a_prefix() {
    let server = MockServer::start().await;
    let body = format!("{}{KEY}", "x".repeat(495));
    mount(
        &server,
        "GET",
        "/api/uploadposts/me",
        ResponseTemplate::new(500).set_body_string(body),
    )
    .await;
    let text = error_of(&server, "c:me()").await;
    assert!(!text.contains(&KEY[..5]), "{text}");
}

fn result(platform: &str, success: bool) -> Value {
    json!({ "platform": platform, "success": success, "message": "m" })
}

fn status_body(status: &str, total: u32, results: Vec<Value>) -> Value {
    json!({ "request_id": "req-1", "status": status, "completed": results.len(),
            "total": total, "results": results })
}

#[tokio::test]
async fn status_reports_partial_failure_as_partial() {
    let cases = [
        (
            status_body(
                "completed",
                2,
                vec![result("x", true), result("linkedin", true)],
            ),
            "succeeded",
        ),
        (
            status_body(
                "completed",
                2,
                vec![result("x", true), result("linkedin", false)],
            ),
            "partial",
        ),
        (
            status_body("completed", 2, vec![result("x", true)]),
            "partial",
        ),
        (
            status_body("completed", 1, vec![result("x", false)]),
            "failed",
        ),
        (status_body("completed", 0, vec![]), "failed"),
        (status_body("failed", 1, vec![]), "failed"),
        (
            status_body("retryable", 1, vec![result("x", false)]),
            "failed",
        ),
        (
            status_body("in_progress", 2, vec![result("x", true)]),
            "unfinished",
        ),
    ];
    for (body, outcome) in cases {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/uploadposts/status"))
            .and(header("Authorization", format!("Apikey {KEY}").as_str()))
            .and(query_param("request_id", "req-1"))
            .respond_with(reply(200, body.clone()))
            .expect(1)
            .mount(&server)
            .await;
        ok(
            &server,
            &format!(
                r#"local u = c:status("req-1")
                check(u.outcome == "{outcome}", u.outcome .. " for {status}")
                check(u.succeeded == {succeeded})"#,
                status = body["status"].as_str().unwrap(),
                succeeded = outcome == "succeeded",
            ),
        )
        .await;
    }
}

#[tokio::test]
async fn status_lists_which_platforms_failed() {
    let server = MockServer::start().await;
    mount(
        &server,
        "GET",
        "/api/uploadposts/status",
        reply(
            200,
            status_body(
                "completed",
                2,
                vec![result("x", true), result("linkedin", false)],
            ),
        ),
    )
    .await;
    ok(
        &server,
        r#"local u = c:status({ job_id = "job-9" })
        check(u.job_id == "job-9" and u.terminated)
        check(#u.succeeded_platforms == 1 and u.succeeded_platforms[1] == "x")
        check(#u.failed_platforms == 1 and u.failed_platforms[1] == "linkedin")"#,
    )
    .await;
    assert_eq!(sent(&server).await[0].url.query(), Some("job_id=job-9"));
}

#[tokio::test]
async fn await_polls_until_a_terminal_state() {
    let server = MockServer::start().await;
    for state in ["pending", "queued", "processing", "in_progress"] {
        Mock::given(method("GET"))
            .and(path("/api/uploadposts/status"))
            .respond_with(reply(200, status_body(state, 1, vec![])))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    once(
        &server,
        route("GET", "/api/uploadposts/status"),
        reply(200, status_body("completed", 1, vec![result("x", true)])),
    )
    .await;
    ok(
        &server,
        r#"local u = c:await("req-1", { attempts = 10, poll_ms = 0 })
        check(u.terminated and u.succeeded, u.status)"#,
    )
    .await;
}

#[tokio::test]
async fn await_stops_at_its_attempt_budget() {
    let server = MockServer::start().await;
    route("GET", "/api/uploadposts/status")
        .respond_with(reply(200, status_body("in_progress", 1, vec![])))
        .expect(3)
        .mount(&server)
        .await;
    ok(
        &server,
        r#"local u = c:await("req-1", { attempts = 3, poll_ms = 0 })
        check(not u.terminated and not u.succeeded and u.outcome == "unfinished")"#,
    )
    .await;
}

#[tokio::test]
async fn await_keeps_the_id_when_every_read_fails() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/uploadposts/status"))
        .respond_with(ResponseTemplate::new(503))
        .expect(2)
        .mount(&server)
        .await;
    ok(
        &server,
        r#"local u = c:await("req-1", { attempts = 2, poll_ms = 0 })
        check(u.request_id == "req-1" and not u.terminated)
        check(u.poll_error:find("503", 1, true), u.poll_error)"#,
    )
    .await;
}

#[tokio::test]
async fn await_stops_on_a_state_that_waits_for_a_person() {
    let server = MockServer::start().await;
    mount(
        &server,
        "GET",
        "/api/uploadposts/status",
        reply(200, status_body("pending_approval", 1, vec![])),
    )
    .await;
    ok(
        &server,
        r#"local u = c:await("req-1", { attempts = 5, poll_ms = 0 })
        check(u.halted and not u.terminated and not u.succeeded)"#,
    )
    .await;
}

#[tokio::test]
async fn account_and_profile_calls_use_their_documented_routes() {
    let server = MockServer::start().await;
    let ok_body = || json!({ "success": true, "profile": { "username": "a b" } });
    mount(
        &server,
        "GET",
        "/api/uploadposts/me",
        reply(200, json!({ "plan": "free" })),
    )
    .await;
    mount(
        &server,
        "GET",
        "/api/uploadposts/users",
        reply(200, json!({ "profiles": [{ "username": "demo" }] })),
    )
    .await;
    mount(
        &server,
        "GET",
        "/api/uploadposts/users/a%20b%3Fc",
        reply(200, ok_body()),
    )
    .await;
    mount(
        &server,
        "POST",
        "/api/uploadposts/users",
        reply(201, ok_body()),
    )
    .await;
    mount(
        &server,
        "DELETE",
        "/api/uploadposts/users",
        reply(200, json!({ "success": true })),
    )
    .await;
    mount(
        &server,
        "POST",
        "/api/uploadposts/users/generate-jwt",
        reply(200, json!({ "access_url": "https://example.com/connect" })),
    )
    .await;
    ok(
        &server,
        r#"
        check(c:me().plan == "free")
        check(c:profiles()[1].username == "demo")
        check(c:profile("a b?c").username == "a b")
        check(c:create_profile("demo", { display_name = "Demo" }).username == "a b")
        check(c:delete_profile("demo").success)
        local link = c:connect_link("demo", { platforms = { "x" }, preserve_settings = true })
        check(link.access_url == "https://example.com/connect")
        "#,
    )
    .await;
    let bodies: Vec<Value> = sent(&server)
        .await
        .iter()
        .filter(|r| !r.body.is_empty())
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(
        bodies,
        vec![
            json!({ "username": "demo", "display_name": "Demo" }),
            json!({ "username": "demo" }),
            json!({ "username": "demo", "platforms": ["x"], "preserve_settings": true }),
        ]
    );
}

#[tokio::test]
async fn read_calls_encode_their_query() {
    let server = MockServer::start().await;
    for at in [
        "/api/uploadposts/history",
        "/api/uploadposts/schedule",
        "/api/uploadposts/schedule/job%201",
        "/api/analytics/a%20b",
        "/api/uploadposts/comments",
        "/api/uploadposts/best-times",
        "/api/uploadposts/facebook/pages",
        "/api/uploadposts/linkedin/pages",
        "/api/uploadposts/pinterest/boards",
    ] {
        mount(
            &server,
            "GET",
            at,
            reply(
                200,
                json!({ "pages": [{ "id": "p1" }], "boards": [{ "id": "b1" }],
                        "scheduled_posts": [{ "job_id": "job 1" }], "job_id": "job 1" }),
            ),
        )
        .await;
    }
    ok(
        &server,
        r#"
        c:history({ page = 2, limit = 20, profile = "a&b", status = "failed", request_id = "r" })
        check(c:scheduled_posts({ profile = "demo", limit = 5, offset = 10 })[1].job_id == "job 1")
        check(c:scheduled_post("job 1").job_id == "job 1")
        c:analytics("a b", { "instagram", "tiktok" }, { days = 7, page_id = "9" })
        c:comments("demo", "instagram", { post_url = "https://example.com/p?x=1&y=2", limit = 5 })
        c:best_times("demo", "tiktok", { timezone = "Europe/Madrid", top = 3 })
        check(c:facebook_pages("demo")[1].id == "p1")
        check(c:linkedin_pages()[1].id == "p1")
        check(c:pinterest_boards("demo")[1].id == "b1")
        "#,
    )
    .await;
    let queries: Vec<Option<String>> = sent(&server)
        .await
        .iter()
        .map(|r| r.url.query().map(str::to_string))
        .collect();
    let want = [
        Some("limit=20&page=2&profile_username=a%26b&request_id=r&status=failed"),
        Some("limit=5&offset=10&profile_username=demo"),
        None,
        Some("days=7&page_id=9&platforms=instagram%2Ctiktok"),
        Some(
            "limit=5&platform=instagram&post_url=https%3A%2F%2Fexample.com%2Fp%3Fx%3D1%26y%3D2&user=demo",
        ),
        Some("platform=tiktok&profile_username=demo&timezone=Europe%2FMadrid&top=3"),
        Some("profile=demo"),
        None,
        Some("user=demo"),
    ];
    assert_eq!(queries, want.map(|q| q.map(str::to_string)));
}

#[tokio::test]
async fn scheduled_posts_are_edited_and_cancelled() {
    let server = MockServer::start().await;
    once(
        &server,
        route("PATCH", "/api/uploadposts/schedule/job-9").and(body_json(
            json!({ "title": "new", "scheduled_date": "2030-01-01T00:00:00Z" }),
        )),
        reply(200, json!({ "success": true, "job_id": "job-9" })),
    )
    .await;
    mount(
        &server,
        "DELETE",
        "/api/uploadposts/schedule/job-9",
        reply(200, json!({ "success": true })),
    )
    .await;
    ok(
        &server,
        r#"
        check(c:edit_scheduled("job-9", { title = "new", scheduled_date = "2030-01-01T00:00:00Z" }).success)
        check(c:cancel_scheduled("job-9").success)
        "#,
    )
    .await;
}

/// Runs `call` under pcall and hands the error table to `checks` as `e`.
fn caught(call: &str, checks: &str) -> String {
    format!(
        "local ran, e = pcall(function() {call} end)\n\
         check(not ran, \"the call should have raised\")\n{checks}"
    )
}

const PUBLISH: &str = r#"c:publish_text({ profile = "demo", platforms = { "x" }, title = "t", request_id = "mine-1" })"#;

#[tokio::test]
async fn a_redirect_is_never_followed() {
    for status in [302, 307] {
        for other_host in [false, true] {
            let server = MockServer::start().await;
            let elsewhere = MockServer::start().await;
            let target = if other_host { &elsewhere } else { &server };
            Mock::given(path("/landed"))
                .respond_with(accepted())
                .expect(0)
                .mount(target)
                .await;
            let hop = ResponseTemplate::new(status)
                .insert_header("Location", format!("{}/landed", target.uri()).as_str());
            mount(&server, "POST", "/api/upload_text", hop.clone()).await;
            mount(&server, "GET", "/api/uploadposts/me", hop.clone()).await;
            mount(&server, "PATCH", "/api/uploadposts/schedule/j", hop.clone()).await;
            mount(&server, "DELETE", "/api/uploadposts/schedule/j", hop).await;
            for call in [
                PUBLISH,
                "c:me()",
                r#"c:edit_scheduled("j", { title = "n" })"#,
                r#"c:cancel_scheduled("j")"#,
            ] {
                let checks = format!(
                    "check(e.outcome == \"unknown\", e.outcome)\ncheck(e.status == {status})"
                );
                ok(&server, &caught(call, &checks)).await;
            }
            let landed = sent(&server)
                .await
                .iter()
                .chain(sent(&elsewhere).await.iter())
                .filter(|r| r.url.path() == "/landed")
                .count();
            assert_eq!(landed, 0, "{status} other_host={other_host}");
        }
    }
}

#[tokio::test]
async fn every_error_carries_a_readable_outcome() {
    let cases = [
        (400, "refused"),
        (401, "refused"),
        (402, "refused"),
        (403, "refused"),
        (404, "refused"),
        (429, "refused"),
        (408, "unknown"),
        (409, "unknown"),
        (418, "unknown"),
        (500, "unknown"),
    ];
    for (status, outcome) in cases {
        let server = MockServer::start().await;
        let response = ResponseTemplate::new(status);
        mount(&server, "POST", "/api/upload_text", response).await;
        let checks = format!(
            r#"check(e.outcome == "{outcome}", e.outcome)
            check(e.status == {status})
            check(e.request_id == "mine-1")
            check(tostring(e) == e.message and e.message:find("uploadpost: POST", 1, true) == 1)"#
        );
        ok(&server, &caught(PUBLISH, &checks)).await;
    }
    let server = MockServer::start().await;
    let checks = r#"check(e.outcome == "not_sent" and e.status == nil)"#;
    let unsent = r#"c:publish_text({ profile = "demo" })"#;
    ok(&server, &caught(unsent, checks)).await;
    let text = error_of(&server, unsent).await;
    assert!(text.contains("uploadpost: platforms needs"), "{text}");
}

#[tokio::test]
async fn anything_after_a_2xx_is_unknown_and_keeps_the_id() {
    for response in [
        reply(200, json!({ "success": true })),
        ResponseTemplate::new(200).set_body_string("<html>"),
    ] {
        let server = MockServer::start().await;
        mount(&server, "POST", "/api/upload_text", response).await;
        let checks = r#"check(e.outcome == "unknown", e.outcome)
            check(e.status == 200 and e.request_id == "mine-1")"#;
        ok(&server, &caught(PUBLISH, checks)).await;
    }
}

#[tokio::test]
async fn an_unexpected_result_shape_keeps_the_receipt() {
    for results in [json!({ "x": "queued" }), json!(["queued"])] {
        let server = MockServer::start().await;
        let body = json!({ "request_id": "r", "results": results });
        mount(&server, "POST", "/api/upload_text", reply(200, body)).await;
        let call = format!(
            "local r = {PUBLISH}\ncheck(r.request_id == \"r\")\n\
             check(r.platforms[1].success == false and r.platforms[1].value == \"queued\")"
        );
        ok(&server, &call).await;
    }
}

#[tokio::test]
async fn options_may_not_carry_a_post_field_name() {
    let server = MockServer::start().await;
    for name in [
        "profile",
        "platforms",
        "queue",
        "idempotency_key",
        "options",
        "title",
        "scheduled_date",
        "add_to_queue",
    ] {
        let call = format!(
            r#"c:publish_text({{ profile = "demo", platforms = {{ "x" }}, title = "t",
                options = {{ {name} = "v" }} }})"#
        );
        let text = error_of(&server, &call).await;
        assert!(text.contains(&format!("options.{name} is set")), "{text}");
    }
    assert!(sent(&server).await.is_empty());
}

#[tokio::test]
async fn a_platform_name_may_not_hold_a_comma() {
    let server = MockServer::start().await;
    for call in [
        r#"c:analytics("demo", { "x,tiktok" })"#,
        r#"c:publish_text({ profile = "demo", platforms = { "x,tiktok" }, title = "t" })"#,
    ] {
        let text = error_of(&server, call).await;
        assert!(text.contains("comma"), "{text}");
    }
    assert!(sent(&server).await.is_empty());
}

/// A server that reads each request and hangs up without answering, and
/// reports the request lines it saw once no more arrive.
async fn hangs_up() -> (String, tokio::task::JoinHandle<Vec<String>>) {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let seen = tokio::spawn(async move {
        let mut lines = Vec::new();
        let quiet = std::time::Duration::from_millis(500);
        while let Ok(Ok((mut socket, _))) = tokio::time::timeout(quiet, listener.accept()).await {
            let mut buffer = [0u8; 4096];
            let n = socket.read(&mut buffer).await.unwrap();
            let request = String::from_utf8_lossy(&buffer[..n]);
            lines.push(request.lines().next().unwrap_or_default().to_string());
        }
        lines
    });
    (uri, seen)
}

#[tokio::test]
async fn a_connection_dropped_after_the_request_is_unknown() {
    for (call, advice) in [
        (PUBLISH, "or the account before trying again"),
        (
            r#"c:edit_scheduled("j", { title = "n" })"#,
            "read the scheduled post",
        ),
        (r#"c:cancel_scheduled("j")"#, "read the scheduled post"),
        (r#"c:delete_profile("demo")"#, "read the profile"),
    ] {
        let (uri, seen) = hangs_up().await;
        let checks = format!(
            "check(e.outcome == \"unknown\" and e.status == nil)\n\
             check(e.message:find(\"{advice}\", 1, true), e.message)\n\
             check(not e.message:find(\"\\n\", 1, true), e.message)\n\
             check(not e.message:find(\"traceback\", 1, true), e.message)"
        );
        run_lua(&client(&uri, &caught(call, &checks)))
            .await
            .unwrap();
        assert_eq!(seen.await.unwrap().len(), 1, "{call}");
    }
}

#[tokio::test]
async fn a_change_the_vendor_refuses_has_no_unknown_advice() {
    let server = MockServer::start().await;
    let response = ResponseTemplate::new(404);
    mount(&server, "DELETE", "/api/uploadposts/schedule/j", response).await;
    let checks = r#"check(e.outcome == "refused")
        check(not e.message:find("unknown", 1, true), e.message)"#;
    ok(&server, &caught(r#"c:cancel_scheduled("j")"#, checks)).await;
}

#[tokio::test]
async fn platforms_are_not_listed_as_succeeded_before_the_end() {
    let server = MockServer::start().await;
    let body = status_body("in_progress", 2, vec![result("x", true)]);
    mount(&server, "GET", "/api/uploadposts/status", reply(200, body)).await;
    ok(
        &server,
        r#"local u = c:status("req-1")
        check(#u.succeeded_platforms == 0 and #u.failed_platforms == 0)
        check(u.platforms[1].success)"#,
    )
    .await;
}

#[tokio::test]
async fn await_gives_up_at_once_on_a_refused_key() {
    for status in [401, 403] {
        let server = MockServer::start().await;
        let response = ResponseTemplate::new(status);
        mount(&server, "GET", "/api/uploadposts/status", response).await;
        ok(
            &server,
            r#"local u = c:await("req-1", { attempts = 5, poll_ms = 0 })
            check(u.request_id == "req-1" and not u.terminated and u.poll_error)"#,
        )
        .await;
    }
}

#[tokio::test]
async fn plain_http_is_for_loopback_only() {
    let script = |base: &str| {
        format!(
            "require(\"assay.uploadpost\").client({{ api_key = \"k\", base_url = \"{base}\" }})"
        )
    };
    for base in [
        "http://api.example.com/api",
        "http://127.0.0.1.example.com",
        "http://localhost.example.com",
        "http://localhost@example.com",
        "http://10.0.0.1",
        "ftp://localhost",
        "api.example.com",
    ] {
        let text = run_lua(&script(base)).await.unwrap_err().to_string();
        assert!(text.contains("must be https"), "{base}: {text}");
    }
    for base in [
        "https://api.example.com/api",
        "http://localhost:8080",
        "http://127.0.0.1",
        "http://[::1]:9/api",
    ] {
        run_lua(&script(base)).await.expect(base);
    }
}

#[tokio::test]
async fn a_key_echoed_in_a_successful_body_is_redacted() {
    let server = MockServer::start().await;
    let mut body = json!({ "echo": [format!("Apikey {KEY}")] });
    body[KEY] = json!({ "inner": KEY });
    mount(&server, "GET", "/api/uploadposts/me", reply(200, body)).await;
    let checks = format!(
        r#"local me = c:me()
        check(me.echo[1] == "Apikey [redacted]", me.echo[1])
        check(me["[redacted]"].inner == "[redacted]")
        check(me["{KEY}"] == nil)"#
    );
    ok(&server, &checks).await;
}

#[tokio::test]
async fn a_misspelt_schedule_in_options_is_refused() {
    let server = MockServer::start().await;
    for name in [
        "schedule_date",
        "Schedule-Date",
        "scheduled_at",
        "queue_post",
        "publish_at",
        "publishDate",
        "post_at",
        "time_zone",
    ] {
        let call = format!(
            r#"c:publish_text({{ profile = "demo", platforms = {{ "x" }}, title = "t",
                options = {{ ["{name}"] = "2030-01-01T00:00:00Z" }} }})"#
        );
        let text = error_of(&server, &call).await;
        assert!(text.contains("looks like scheduling"), "{name}: {text}");
    }
    assert!(sent(&server).await.is_empty());
}

#[tokio::test]
async fn the_documented_scheduling_options_pass() {
    let server = MockServer::start().await;
    let options = json!({
        "mastodon_scheduled_at": "a", "gbp_scheduled_time": "b", "youtube_publish_at": "c"
    });
    let mut body = json!({
        "user": "demo", "platform": ["x"], "title": "t", "async_upload": true
    });
    body.as_object_mut()
        .unwrap()
        .extend(options.as_object().unwrap().clone());
    let request = route("POST", "/api/upload_text").and(body_json(body));
    once(&server, request, accepted()).await;
    ok(
        &server,
        r#"c:publish_text({ profile = "demo", platforms = { "x" }, title = "t", options = {
            mastodon_scheduled_at = "a", gbp_scheduled_time = "b", youtube_publish_at = "c" } })"#,
    )
    .await;
}

#[tokio::test]
async fn repeating_is_advised_only_when_a_key_was_sent() {
    for (key, repeat) in [("", false), (r#", idempotency_key = "k""#, true)] {
        for response in [
            ResponseTemplate::new(500),
            reply(200, json!({ "success": true })),
        ] {
            let server = MockServer::start().await;
            mount(&server, "POST", "/api/upload_text", response).await;
            let call = format!(
                r#"c:publish_text({{ profile = "demo", platforms = {{ "x" }}, title = "t"{key} }})"#
            );
            let text = error_of(&server, &call).await;
            assert_eq!(text.contains("repeat with the SAME"), repeat, "{text}");
            assert_eq!(text.contains("before trying again"), !repeat, "{text}");
        }
    }
}

#[tokio::test]
async fn a_write_blocked_by_read_only_mode_was_not_sent() {
    let server = MockServer::start().await;
    let vm = assay::lua::create_vm_configured(reqwest::Client::new(), None, true).unwrap();
    for call in [
        PUBLISH,
        r#"c:edit_scheduled("j", { title = "n" })"#,
        r#"c:cancel_scheduled("j")"#,
        r#"c:delete_profile("demo")"#,
    ] {
        let checks = r#"check(e.outcome == "not_sent" and e.status == nil, e.outcome)
            check(e.message:find("readonly: http.", 1, true), e.message)
            check(not e.message:find("may have been", 1, true), e.message)
            check(not e.message:find("outcome unknown", 1, true), e.message)"#;
        vm.load(client(&server.uri(), &caught(call, checks)))
            .exec_async()
            .await
            .unwrap();
    }
    assert!(sent(&server).await.is_empty());
}

#[tokio::test]
async fn status_rows_read_the_link_id_and_error_under_the_vendors_names() {
    let server = MockServer::start().await;
    let rows = vec![
        json!({ "platform": "x", "success": true, "post_url": "https://example.com/p",
                "platform_post_id": "123" }),
        json!({ "platform": "linkedin", "success": false, "error_message": "expired" }),
        json!({ "platform": "tiktok", "success": true, "url": "https://example.com/own",
                "post_url": "https://example.com/other", "post_id": "own",
                "platform_post_id": "other", "error": "own", "error_message": "other" }),
    ];
    let body = status_body("completed", 3, rows);
    mount(&server, "GET", "/api/uploadposts/status", reply(200, body)).await;
    ok(
        &server,
        r#"local p = c:status("req-1").platforms
        check(p[1].url == "https://example.com/p" and p[1].post_id == "123", p[1].url)
        check(p[1].error == nil)
        check(p[2].error == "expired" and p[2].url == nil and p[2].post_id == nil)
        check(p[3].url == "https://example.com/own" and p[3].post_id == "own")
        check(p[3].error == "own")"#,
    )
    .await;
}
