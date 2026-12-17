//! Standard Webhooks symmetric signatures (`v1`): HMAC-SHA256 over
//! `"<webhook-id>.<webhook-timestamp>.<body>"`, keyed by the bytes behind a
//! `whsec_<base64>` secret.

use data_encoding::BASE64;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;

pub const SECRET_PREFIX: &str = "whsec_";
const SECRET_BYTES: usize = 32;

pub fn new_secret() -> String {
    let mut key = [0u8; SECRET_BYTES];
    rand::rng().fill_bytes(&mut key);
    format!("{SECRET_PREFIX}{}", BASE64.encode(&key))
}

fn key_bytes(secret: &str) -> Option<Vec<u8>> {
    let b64 = secret.strip_prefix(SECRET_PREFIX).unwrap_or(secret);
    BASE64.decode(b64.as_bytes()).ok().filter(|k| !k.is_empty())
}

/// The `webhook-signature` header value for one delivery.
pub fn sign(secret: &str, id: &str, timestamp: i64, body: &[u8]) -> Option<String> {
    let key = key_bytes(secret)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).ok()?;
    mac.update(id.as_bytes());
    mac.update(b".");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    Some(format!(
        "v1,{}",
        BASE64.encode(&mac.finalize().into_bytes())
    ))
}

/// Receiver side: true when any `v1` entry of `header` matches. Constant-time
/// comparison through the MAC itself.
pub fn verify(secret: &str, id: &str, timestamp: i64, body: &[u8], header: &str) -> bool {
    let Some(key) = key_bytes(secret) else {
        return false;
    };
    header.split_whitespace().any(|entry| {
        let Some(sig) = entry.strip_prefix("v1,") else {
            return false;
        };
        let Ok(expected) = BASE64.decode(sig.as_bytes()) else {
            return false;
        };
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(&key) else {
            return false;
        };
        mac.update(format!("{id}.{timestamp}.").as_bytes());
        mac.update(body);
        mac.verify_slice(&expected).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "whsec_C2FVsBQIhrscChlQIMV+b5sSYspob7oD";
    const ID: &str = "msg_27UH4WbU6Z5A5EzD8u03UvzRbpk";
    const TS: i64 = 1649367553;
    const BODY: &[u8] = br#"{"email":"test@example.com","username":"test_user"}"#;

    #[test]
    fn matches_the_reference_library_vector() {
        assert_eq!(
            sign(SECRET, ID, TS, BODY).as_deref(),
            Some("v1,tZ1I4/hDygAJgO5TYxiSd6Sd0kDW6hPenDe+bTa3Kkw=")
        );
    }

    #[test]
    fn verifies_its_own_signature_and_rejects_tampering() {
        let header = sign(SECRET, ID, TS, BODY).unwrap();
        assert!(verify(SECRET, ID, TS, BODY, &header));
        assert!(verify(SECRET, ID, TS, BODY, &format!("v2a,abc {header}")));
        assert!(!verify(SECRET, ID, TS + 1, BODY, &header));
        assert!(!verify(SECRET, "msg_other", TS, BODY, &header));
        assert!(!verify(SECRET, ID, TS, b"{}", &header));
        assert!(!verify(&new_secret(), ID, TS, BODY, &header));
        assert!(!verify(
            SECRET,
            ID,
            TS,
            BODY,
            "v1,R3PTzyfHASBKHH98a7yexTwaJ4yNIcGhFQc1yuN+BPU="
        ));
    }

    #[test]
    fn fresh_secrets_are_prefixed_32_byte_keys() {
        let s = new_secret();
        assert!(s.starts_with(SECRET_PREFIX));
        assert_eq!(key_bytes(&s).unwrap().len(), 32);
        assert_ne!(s, new_secret());
    }
}
