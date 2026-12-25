//! A request that carries something of the caller's is not redirected to
//! another origin.

use std::time::Duration;

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "dummy-key-123";

fn vm() -> mlua::Lua {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(assay::lua::builtins::http::redirect_policy())
        .referer(false)
        .build()
        .unwrap();
    assay::lua::create_vm(client).unwrap()
}

async fn redirecting(status: u16, to: String) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/start"))
        .respond_with(ResponseTemplate::new(status).insert_header("location", to.as_str()))
        .mount(&server)
        .await;
    server
}

async fn target() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/next"))
        .respond_with(ResponseTemplate::new(200).set_body_string("arrived"))
        .mount(&server)
        .await;
    server
}

/// Runs `script` with `START` bound to the redirecting URL.
async fn run(start: &MockServer, script: &str) -> mlua::Result<String> {
    let vm = vm();
    vm.globals()
        .set("START", format!("{}/start", start.uri()))?;
    vm.load(script).eval_async::<String>().await
}

async fn refused(status: u16, script: &str) {
    let other = target().await;
    let start = redirecting(status, format!("{}/next", other.uri())).await;
    let err = run(&start, script).await.unwrap_err().to_string();
    let host = format!(
        "redirect to 127.0.0.1:{} not followed",
        other.address().port()
    );
    assert!(err.contains(&host), "got: {err}");
    assert!(!err.contains(KEY), "a header value leaked: {err}");
    assert!(other.received_requests().await.unwrap().is_empty());
}

async fn followed(status: u16, script: &str) {
    let other = target().await;
    let start = redirecting(status, format!("{}/next", other.uri())).await;
    assert_eq!(run(&start, script).await.unwrap(), "arrived");
}

const OPTS: &str = r#"{ headers = { ["X-Api-Key"] = "dummy-key-123" } }"#;

#[tokio::test]
async fn shortcut_verbs_keep_a_custom_header_on_its_origin() {
    for verb in ["get", "delete"] {
        refused(302, &format!("return http.{verb}(START, {OPTS}).body")).await;
    }
    for verb in ["post", "put", "patch"] {
        refused(307, &format!("return http.{verb}(START, '', {OPTS}).body")).await;
    }
}

#[tokio::test]
async fn client_handles_keep_a_custom_header_on_its_origin() {
    for call in [
        format!("c:get(START, {OPTS})"),
        format!("c:delete(START, {OPTS})"),
        format!("c:post(START, '', {OPTS})"),
        format!("c:put(START, '', {OPTS})"),
        format!("c:patch(START, '', {OPTS})"),
    ] {
        refused(302, &format!("local c = http.client() return {call}.body")).await;
    }
}

#[tokio::test]
async fn any_header_outside_the_portable_list_stays() {
    for name in ["Authorization", "PRIVATE-TOKEN", "Cookie", "X-Anything"] {
        let script =
            format!(r#"return http.get(START, {{ headers = {{ ["{name}"] = "{KEY}" }} }}).body"#);
        refused(302, &script).await;
    }
}

#[tokio::test]
async fn streaming_requests_are_judged_too() {
    refused(
        302,
        r#"return http.get(START, { headers = { ["X-Api-Key"] = "dummy-key-123" },
            on_event = function() end }).body"#,
    )
    .await;
}

#[tokio::test]
async fn downloads_keep_a_custom_header_on_its_origin() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    refused(
        302,
        &format!(
            "http.download(START, '{}', {OPTS}) return ''",
            dest.display()
        ),
    )
    .await;
    assert!(!dest.exists());
}

#[tokio::test]
async fn a_body_is_not_resent_to_another_origin() {
    for status in [307, 308] {
        refused(
            status,
            "return http.post(START, 'secret=dummy-key-123').body",
        )
        .await;
    }
}

#[tokio::test]
async fn url_credentials_stay_on_their_origin() {
    refused(
        302,
        r#"return http.get((START:gsub("://", "://user:dummy-key-123@"))).body"#,
    )
    .await;
}

#[tokio::test]
async fn portable_headers_still_follow_to_another_origin() {
    followed(302, "return http.get(START).body").await;
    followed(
        302,
        r#"return http.get(START, { headers = { Accept = "a/b", ["User-Agent"] = "x",
            ["Accept-Language"] = "en", ["Content-Type"] = "c/d" } }).body"#,
    )
    .await;
    followed(302, "local c = http.client() return c:get(START).body").await;
    // A 303 drops the body, so nothing of the caller's travels.
    followed(303, "return http.post(START, 'a=b').body").await;
}

#[tokio::test]
async fn a_public_download_still_follows_to_another_origin() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.bin");
    followed(
        302,
        &format!(
            "http.download(START, '{d}') return fs.read('{d}')",
            d = dest.display()
        ),
    )
    .await;
}

#[tokio::test]
async fn the_same_origin_keeps_the_custom_header() {
    let server = MockServer::start().await;
    Mock::given(path("/start"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/next"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/next"))
        .and(wiremock::matchers::header("x-api-key", KEY))
        .respond_with(ResponseTemplate::new(200).set_body_string("arrived"))
        .mount(&server)
        .await;
    let body = run(&server, &format!("return http.get(START, {OPTS}).body"))
        .await
        .unwrap();
    assert_eq!(body, "arrived");
}

#[tokio::test]
async fn a_caller_can_follow_a_redirect_itself() {
    let other = target().await;
    let start = redirecting(302, format!("{}/next", other.uri())).await;
    let body = run(
        &start,
        &format!(
            r#"local c = http.client({{ follow_redirects = false }})
            local first = c:get(START, {OPTS})
            if first.status ~= 302 then error("status " .. first.status) end
            return http.get(first.headers.location).body"#
        ),
    )
    .await
    .unwrap();
    assert_eq!(body, "arrived");
    let seen = other.received_requests().await.unwrap();
    assert!(!seen[0].headers.contains_key("x-api-key"));
}

#[tokio::test]
async fn the_query_string_is_not_sent_on_as_a_referer() {
    let other = target().await;
    let start = redirecting(302, format!("{}/next", other.uri())).await;
    let vm = vm();
    vm.globals()
        .set("START", format!("{}/start?key={KEY}", start.uri()))
        .unwrap();
    vm.load("local c = http.client() return c:get(START).body")
        .eval_async::<String>()
        .await
        .unwrap();
    let seen = other.received_requests().await.unwrap();
    assert!(!seen[0].headers.contains_key("referer"));
}
