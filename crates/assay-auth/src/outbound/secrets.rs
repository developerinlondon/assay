//! At-rest encryption for delivery secrets (endpoint signing keys, push
//! tokens and credentials). AES-256-GCM-SIV under the operator's
//! `delivery_key`; the associated data binds a ciphertext to its row, so a
//! value copied onto another endpoint does not decrypt.

#![allow(deprecated)] // aes-gcm-siv 0.11 exposes generic-array 0.14's deprecated from_slice

use aes_gcm_siv::aead::{Aead, KeyInit, Payload};
use aes_gcm_siv::{Aes256GcmSiv, Key, Nonce};
use data_encoding::BASE64;
use rand::RngCore;
use sha2::Digest;

const NONCE_LEN: usize = 12;
pub const KEY_LEN: usize = 32;

#[derive(Clone)]
struct Keyed {
    id: String,
    key: [u8; KEY_LEN],
}

impl Keyed {
    fn new(key: [u8; KEY_LEN]) -> Self {
        let digest = sha2::Sha256::digest(key);
        Self {
            id: data_encoding::HEXLOWER.encode(&digest[..4]),
            key,
        }
    }

    fn cipher(&self) -> Aes256GcmSiv {
        Aes256GcmSiv::new(Key::<Aes256GcmSiv>::from_slice(&self.key))
    }
}

/// Seals under the current key; opens under the current key or any
/// previous one. Each ciphertext names its key (`<key id>.<base64>`), so a
/// key can be rotated while existing secrets still open.
#[derive(Clone)]
pub struct SecretBox {
    current: Keyed,
    previous: Vec<Keyed>,
}

impl std::fmt::Debug for SecretBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SecretBox(key {})", self.current.id)
    }
}

fn decode_key(raw: &str) -> anyhow::Result<[u8; KEY_LEN]> {
    let raw = raw.trim();
    [&BASE64, &data_encoding::HEXLOWER_PERMISSIVE]
        .iter()
        .filter_map(|enc| enc.decode(raw.as_bytes()).ok())
        .find_map(|bytes| <[u8; KEY_LEN]>::try_from(bytes.as_slice()).ok())
        .ok_or_else(|| anyhow::anyhow!("delivery key must be {KEY_LEN} bytes, base64 or hex"))
}

impl SecretBox {
    pub fn new(key: [u8; KEY_LEN]) -> Self {
        Self {
            current: Keyed::new(key),
            previous: Vec::new(),
        }
    }

    /// From the operator's key material: 32 bytes, base64 or hex.
    pub fn from_encoded(raw: &str) -> anyhow::Result<Self> {
        decode_key(raw).map(Self::new)
    }

    /// Add a retired key that may still open older ciphertexts.
    pub fn with_previous_encoded(mut self, raw: &str) -> anyhow::Result<Self> {
        self.previous.push(Keyed::new(decode_key(raw)?));
        Ok(self)
    }

    pub fn key_id(&self) -> &str {
        &self.current.id
    }

    pub fn seal(&self, aad: &str, plaintext: &str) -> anyhow::Result<String> {
        let mut nonce = [0u8; NONCE_LEN];
        rand::rng().fill_bytes(&mut nonce);
        let ct = self
            .current
            .cipher()
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plaintext.as_bytes(),
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("seal delivery secret"))?;
        let mut out = nonce.to_vec();
        out.extend_from_slice(&ct);
        Ok(format!("{}.{}", self.current.id, BASE64.encode(&out)))
    }

    pub fn open(&self, aad: &str, sealed: &str) -> anyhow::Result<String> {
        let (kid, body) = sealed
            .split_once('.')
            .ok_or_else(|| anyhow::anyhow!("sealed delivery secret has no key id"))?;
        let keyed = std::iter::once(&self.current)
            .chain(self.previous.iter())
            .find(|k| k.id == kid)
            .ok_or_else(|| anyhow::anyhow!("sealed under key {kid}, which is not configured"))?;
        let raw = BASE64
            .decode(body.as_bytes())
            .map_err(|_| anyhow::anyhow!("sealed delivery secret is not base64"))?;
        if raw.len() <= NONCE_LEN {
            anyhow::bail!("sealed delivery secret is truncated");
        }
        let (nonce, ct) = raw.split_at(NONCE_LEN);
        let pt = keyed
            .cipher()
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ct,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("open delivery secret"))?;
        String::from_utf8(pt).map_err(|_| anyhow::anyhow!("delivery secret is not utf-8"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_binds_to_its_row() {
        let b = SecretBox::new([7u8; KEY_LEN]);
        let sealed = b.seal("endpoint:a", "whsec_x").unwrap();
        assert!(!sealed.contains("whsec_x"));
        assert_eq!(b.open("endpoint:a", &sealed).unwrap(), "whsec_x");
        assert!(b.open("endpoint:b", &sealed).is_err());
        assert!(
            SecretBox::new([8u8; KEY_LEN])
                .open("endpoint:a", &sealed)
                .is_err()
        );
    }

    #[test]
    fn a_rotated_key_still_opens_what_it_sealed_and_new_seals_use_the_new_key() {
        let old = SecretBox::new([1u8; KEY_LEN]);
        let sealed = old.seal("a", "s").unwrap();
        assert!(sealed.starts_with(&format!("{}.", old.key_id())));
        let rotated = SecretBox::new([2u8; KEY_LEN])
            .with_previous_encoded(&BASE64.encode(&[1u8; 32]))
            .unwrap();
        assert_eq!(rotated.open("a", &sealed).unwrap(), "s");
        let fresh = rotated.seal("a", "t").unwrap();
        assert!(fresh.starts_with(&format!("{}.", rotated.key_id())));
        assert!(
            old.open("a", &fresh).is_err(),
            "the old key alone cannot open new seals"
        );
        assert!(SecretBox::new([2u8; KEY_LEN]).open("a", &sealed).is_err());
    }

    #[test]
    fn parses_base64_and_hex_keys_of_exactly_32_bytes() {
        assert!(SecretBox::from_encoded(&BASE64.encode(&[1u8; 32])).is_ok());
        assert!(SecretBox::from_encoded(&"ab".repeat(32)).is_ok());
        assert!(SecretBox::from_encoded(&BASE64.encode(&[1u8; 16])).is_err());
        assert!(SecretBox::from_encoded("not a key").is_err());
    }
}
