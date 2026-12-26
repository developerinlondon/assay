//! A redirect is a request the script never named, so each hop is judged by
//! the policy and the gate's classifier before reqwest follows it. reqwest
//! decides inside the future the transport awaits, so the request travels to
//! that decision in a task-local: the client is shared and predates the VM.

use std::sync::Arc;

use reqwest::StatusCode;
use reqwest::redirect::{Attempt, Policy};

use crate::lua::builtins::gated::{self, HttpCall};
use crate::lua::policy;

const MAX_REDIRECTS: usize = 10;

/// Caller headers that may travel to another origin.
const PORTABLE_HEADERS: [&str; 4] = ["accept", "accept-language", "content-type", "user-agent"];

tokio::task_local! {
    static GUARD: Guard;
}

/// The request whose redirects are being followed, and what judges them.
pub(crate) struct Guard {
    /// `readonly` or `approval` when a gate is on; `None` leaves only policy.
    pub gate: Option<&'static str>,
    pub policy: Option<Arc<policy::Policy>>,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    /// The URL carries a username or password.
    pub url_credentials: bool,
}

/// The redirect policy every client assay builds carries. With no guard in
/// scope it behaves like reqwest's default.
///
/// A request with a guard stays on its origin when it carries a header outside
/// `PORTABLE_HEADERS`, URL credentials, or a body the hop would send again.
pub fn policy() -> Policy {
    Policy::custom(|attempt: Attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let verdict = GUARD.try_with(|guard| {
            let origin = attempt.previous().first().map(url::Url::origin);
            if origin.is_some_and(|origin| origin != attempt.url().origin()) {
                guard.check_leaving(attempt.status(), attempt.url())?;
            }
            guard.check(attempt.status(), attempt.url())
        });
        match verdict {
            Ok(Err(refusal)) => attempt.error(refusal),
            _ => attempt.follow(),
        }
    })
}

/// A client builder with the redirect rule applied and no `Referer`. An
/// embedder builds the client it gives `create_vm*` from this: the rule for
/// `http.*` and `http.download` lives in that client, and one built any other
/// way does not have it.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().redirect(policy()).referer(false)
}

/// Run `send` with `guard` judging each redirect it follows.
pub(crate) async fn guarded<F: std::future::Future>(guard: Guard, send: F) -> F::Output {
    GUARD.scope(guard, send).await
}

impl Guard {
    fn check_leaving(&self, status: StatusCode, next: &url::Url) -> Result<(), String> {
        let resends_body = self.body.is_some() && hop_method(&self.method, status) == self.method;
        let own_header = self
            .headers
            .iter()
            .any(|(name, _)| !PORTABLE_HEADERS.contains(&name.as_str()));
        if !(own_header || resends_body || self.url_credentials) {
            return Ok(());
        }
        let host = next.host_str().unwrap_or("?");
        let port = next.port().map(|p| format!(":{p}")).unwrap_or_default();
        Err(format!(
            "redirect to {host}{port} not followed: it leaves the original origin and the request \
             carries headers, credentials or a body meant for that origin only; set \
             follow_redirects = false on an http.client and follow it without them"
        ))
    }

    fn check(&self, status: StatusCode, next: &url::Url) -> Result<(), String> {
        let method = hop_method(&self.method, status);
        if let Some(policy) = &self.policy {
            policy.check_http(&method, next.as_str())?;
        }
        let Some(gate) = self.gate else {
            return Ok(());
        };
        let keeps_body = method == self.method;
        // Every original header is assumed to travel. reqwest drops
        // `Authorization` on a cross-origin hop, but judging the hop as still
        // signed can only make it stricter.
        let call = HttpCall {
            url: Some(next.to_string()),
            headers: self.headers.clone(),
            headers_collide: false,
            body: self.body.clone().filter(|_| keeps_body),
            method,
        };
        if gated::call_is_read(self.policy.as_deref(), &call) {
            return Ok(());
        }
        let host = next.host_str().unwrap_or("?");
        let reason = gated::call_write_reason(self.policy.as_deref(), &call)
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        Err(format!("{gate}: redirect to {host} blocked{reason}"))
    }
}

/// The method reqwest re-sends a hop with.
fn hop_method(method: &str, status: StatusCode) -> String {
    let to_get = match status {
        StatusCode::SEE_OTHER => !method.eq_ignore_ascii_case("head"),
        StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => method.eq_ignore_ascii_case("post"),
        _ => false,
    };
    if to_get {
        "get".to_string()
    } else {
        method.to_ascii_lowercase()
    }
}
