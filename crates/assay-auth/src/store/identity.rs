//! The embedding application selects one DID authority before opening its stores.

use std::sync::OnceLock;

#[derive(Debug, PartialEq, Eq)]
struct Authority {
    host: String,
    previous_prefix: Option<String>,
}

static AUTHORITY: OnceLock<Authority> = OnceLock::new();

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

/// Call at process startup, before opening any identity store. Supply a previous
/// host only for the v33 upgrade of a pre-v33 store that used that authority.
/// Repeating the same configuration is harmless. A different authority requires
/// a separate process and store.
pub fn configure_did_host(host: &str, previous: Option<&str>) -> anyhow::Result<()> {
    anyhow::ensure!(valid_host(host), "expected a lowercase DID hostname");
    if let Some(old) = previous {
        anyhow::ensure!(
            valid_host(old) && old != host,
            "invalid previous DID hostname"
        );
    }
    let authority = Authority {
        host: host.into(),
        previous_prefix: previous.map(|old| format!("did:web:{old}:")),
    };
    if let Err(requested) = AUTHORITY.set(authority) {
        anyhow::ensure!(
            AUTHORITY.get() == Some(&requested),
            "DID host already configured"
        );
    }
    Ok(())
}

fn authority() -> Option<&'static Authority> {
    #[cfg(test)]
    AUTHORITY.get_or_init(|| Authority {
        host: "identity.example.test".into(),
        previous_prefix: Some("did:web:previous.example.test:".into()),
    });
    AUTHORITY.get()
}

/// Read the identity host before opening a store.
pub fn try_did_host() -> anyhow::Result<&'static str> {
    authority()
        .map(|authority| authority.host.as_str())
        .ok_or_else(|| anyhow::anyhow!("call configure_did_host before opening the identity store"))
}

/// The authority selected by the embedding application.
///
/// # Panics
/// If called before configuring the host. Store startup checks this first.
pub fn did_host() -> &'static str {
    try_did_host().expect("DID host is not configured")
}

pub(crate) fn previous_prefix() -> Option<&'static str> {
    authority()?.previous_prefix.as_deref()
}

pub fn is_legacy_did(did: &str) -> bool {
    previous_prefix().is_some_and(|prefix| did.starts_with(prefix))
}
