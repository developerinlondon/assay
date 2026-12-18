//! One POST to a guarded URL: pinned to the checked address, no proxy, no
//! redirects, short timeouts, and at most 64 KiB of the answer read.

use std::time::Duration;

use super::guard::{Checked, Guard, Refusal};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub enum PostError {
    Refused(Refusal),
    /// Connection, TLS or timeout failure; worth retrying.
    Transport(String),
}

#[derive(Debug)]
pub struct PostOutcome {
    pub status: u16,
    pub body: Vec<u8>,
}

fn client_for(checked: &Checked) -> Result<reqwest::Client, PostError> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TOTAL_TIMEOUT)
        .user_agent(concat!("assay-mail/", env!("CARGO_PKG_VERSION")));
    if checked.url.domain().is_some() {
        builder = builder.resolve(&checked.host, checked.addr);
    }
    builder
        .build()
        .map_err(|e| PostError::Transport(format!("client: {e}")))
}

/// Guard `url`, then POST `body` with `headers`. A 3xx is returned as its
/// status, never followed.
pub async fn post(
    guard: &Guard,
    url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
) -> Result<PostOutcome, PostError> {
    let checked = guard.check(url).await.map_err(PostError::Refused)?;
    let client = client_for(&checked)?;
    let mut request = client.post(checked.url.clone()).body(body);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let mut response = request
        .send()
        .await
        .map_err(|e| PostError::Transport(transport_class(&e)))?;
    let status = response.status().as_u16();
    let mut out = Vec::new();
    while out.len() < MAX_RESPONSE_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => out.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(e) => return Err(PostError::Transport(transport_class(&e))),
        }
    }
    out.truncate(MAX_RESPONSE_BYTES);
    Ok(PostOutcome { status, body: out })
}

/// A short class for logs and the endpoint's `last_error`; never the URL,
/// which may carry a path secret.
fn transport_class(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timeout".to_string()
    } else if e.is_connect() {
        "connect failed".to_string()
    } else if e.is_body() || e.is_decode() {
        "response body error".to_string()
    } else {
        "request failed".to_string()
    }
}
