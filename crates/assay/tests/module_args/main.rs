//! Arguments to vendor modules are validated, and replies carry no secrets.

#[path = "../common/mod.rs"]
mod common;

mod errors;
mod github;
mod gitlab;
mod isolation;
mod neutron;
mod replies;
mod saas;
mod storage;
mod vendors;

use common::run_lua;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A mock answering every request with `body`.
pub async fn answering(body: serde_json::Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;
    server
}

/// Run `script` with `BASE` bound to the mock.
pub async fn run(server: &MockServer, script: &str) {
    let script = format!("local BASE = '{}'\n{script}", server.uri());
    run_lua(&script).await.unwrap();
}

/// Each call must fail with `why` before anything is sent. `setup` defines the
/// client the calls use.
pub async fn refused(setup: &str, why: &str, calls: &[&str]) {
    let server = answering(serde_json::json!({})).await;
    for call in calls {
        let script = format!(
            r#"{setup}
            local ok, err = pcall(function() {call} end)
            if ok then error("was not refused") end
            if not tostring(err):find("{why}", 1, true) then error(tostring(err)) end"#
        );
        let script = format!("local BASE = '{}'\n{script}", server.uri());
        if let Err(error) = run_lua(&script).await {
            panic!("{call}: {error}");
        }
    }
    let sent = server.received_requests().await.unwrap();
    assert!(sent.is_empty(), "requests were sent: {sent:?}");
}

/// The path and query of each request the mock received.
pub async fn sent(server: &MockServer) -> Vec<String> {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .map(|r| match r.url.query() {
            Some(query) => format!("{} {}?{query}", r.method, r.url.path()),
            None => format!("{} {}", r.method, r.url.path()),
        })
        .collect()
}
