//! Recipient endpoints and sender push notifications, sent from the
//! durable job queue.

pub mod payload;
pub mod worker;

pub use worker::{run_once, spawn_delivery};

/// Associated data binding an endpoint secret to its DID and endpoint id.
pub fn endpoint_aad(did: &str, endpoint_id: &str) -> String {
    format!("endpoint:{did}:{endpoint_id}")
}

/// Associated data binding push secrets to their config.
pub fn push_aad(config_id: &str) -> String {
    format!("push:{config_id}")
}

/// Associated data binding an endpoint's auth credentials to its DID and id.
pub fn endpoint_auth_aad(did: &str, endpoint_id: &str) -> String {
    format!("endpoint-auth:{did}:{endpoint_id}")
}

pub const MAX_CREDENTIAL_CHARS: usize = 4096;

/// An HTTP auth scheme is an RFC 9110 token; anything else could split headers.
pub fn valid_scheme(scheme: &str) -> bool {
    !scheme.is_empty()
        && scheme.len() <= 64
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c))
}

/// Credentials go into a header value: printable ASCII only.
pub fn valid_credentials(credentials: &str) -> bool {
    credentials.len() <= MAX_CREDENTIAL_CHARS
        && credentials
            .chars()
            .all(|c| c.is_ascii_graphic() || c == ' ')
}
