//! Master KEK handle.
//!
//! The KEK is a 256-bit symmetric key. Every DEK in KV (per-record),
//! every transit-key version, and every collection key envelope (Phase 3
//! server-side wrap fallback if used) is wrapped with this KEK.
//!
//! At rest the KEK lives in `vault.kek_metadata.sealed_blob`; how the
//! blob maps back to raw bytes depends on `sealing_method`:
//!
//! - `env-aes-gcm`: blob is the KEK under AES-GCM with a key derived
//!   from the configured unseal material. This is what a store gets
//!   when `[vault.sealing]` resolves to any source.
//! - `plaintext`: blob *is* the 32 raw bytes. Only reachable with
//!   `[vault.sealing] allow_plaintext_kek = true`, which is logged at
//!   ERROR on every boot; without it a vault-enabled engine refuses to
//!   start rather than mint a key in the clear.
//! - `shamir` / `kms-*` / `hsm`: real sealing — the unsealed bytes
//!   never touch disk; this handle holds them in memory only.
//!
//! The handle exposes envelope ops (wrap / unwrap a DEK) but never
//! exposes the raw bytes — every consumer goes through the wrap/unwrap
//! API. That confines the KEK material to this file.

use std::sync::Arc;

use zeroize::Zeroize;

use crate::crypto::aead::{KEY_LEN, NONCE_LEN, decrypt, encrypt, random_nonce};
use crate::error::{Result, VaultError};

/// The table the KEK lives in at rest. Named as a constant so the
/// operator-facing messages that tell someone to back it up before an
/// irreversible re-seal cannot drift from the schema.
pub const KEK_TABLE: &str = "vault.kek_metadata";

/// In-memory KEK material. Cheap to clone — the inner Arc shares the
/// raw bytes across consumers without re-allocating.
#[derive(Clone)]
#[non_exhaustive]
pub struct KekHandle {
    inner: Arc<KekInner>,
}

/// Hand-written rather than derived: a derived `Debug` would print the
/// key, and the whole point of confining the bytes to this file is that
/// no containing struct can start logging them by adding a derive.
impl std::fmt::Debug for KekHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KekHandle {{ kid: {:?}, key: redacted }}", self.kid())
    }
}

struct KekInner {
    kid: String,
    key: [u8; KEY_LEN],
}

/// Scrub the KEK when the last handle goes. The `Arc` means this runs
/// exactly once, on the final drop, rather than every time a cheap
/// clone falls out of scope.
impl Drop for KekInner {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

/// Fully-resolved wrapped DEK — the bytes the storage layer puts on
/// disk. Layout: `nonce (12) || wrapped DEK ciphertext (32+16 = 48)`.
/// Total 60 bytes. Stored as a single BYTEA / BLOB column.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct WrappedDek(pub Vec<u8>);

impl WrappedDek {
    /// Convert from on-disk bytes (no validation — failures surface at
    /// unwrap time when the AEAD tag check fires).
    pub fn from_bytes(b: Vec<u8>) -> Self {
        Self(b)
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl KekHandle {
    /// Construct from raw key bytes + a stable `kid`. Caller is
    /// responsible for sourcing the bytes from a trusted path (engine
    /// boot's [`crate::crypto::kek_store`] helpers, or test code).
    pub fn from_bytes(kid: impl Into<String>, key: [u8; KEY_LEN]) -> Self {
        Self {
            inner: Arc::new(KekInner {
                kid: kid.into(),
                key,
            }),
        }
    }

    /// Generate a fresh ephemeral KEK with a content-addressed kid.
    /// Useful for tests + first-boot bootstrap before any persistence
    /// path runs.
    pub fn generate_ephemeral() -> Self {
        let key = crate::crypto::aead::random_dek();
        let kid = mint_kid(&key);
        Self::from_bytes(kid, key)
    }

    /// Stable identifier for this KEK — recorded in every `kek_kid`
    /// column so a future rotation can find which KEK wrapped each DEK.
    pub fn kid(&self) -> &str {
        &self.inner.kid
    }

    /// Wrap a DEK so it can be persisted at rest. The DEK itself is
    /// random per-record; this method just AEAD-encrypts those 32 bytes
    /// under the KEK with a fresh nonce. The kid binds the auth tag so
    /// a future "which KEK wrapped this?" lookup can sanity-check.
    pub fn wrap_dek(&self, dek: &[u8; KEY_LEN]) -> Result<WrappedDek> {
        let nonce = random_nonce();
        let aad = self.inner.kid.as_bytes();
        let ct = encrypt(&self.inner.key, &nonce, aad, dek)?;
        // Layout: nonce || ciphertext. Caller stores as a single blob.
        let mut buf = Vec::with_capacity(NONCE_LEN + ct.len());
        buf.extend_from_slice(&nonce);
        buf.extend_from_slice(&ct);
        Ok(WrappedDek(buf))
    }

    /// Unwrap a DEK previously produced by [`Self::wrap_dek`]. Fails if
    /// the kid is wrong (AAD mismatch) or the bytes are tampered (tag
    /// fails). The unwrapped DEK is returned by value — callers should
    /// keep it on the stack and let it drop at end of scope.
    pub fn unwrap_dek(&self, wrapped: &WrappedDek) -> Result<[u8; KEY_LEN]> {
        let bytes = wrapped.as_bytes();
        if bytes.len() < NONCE_LEN {
            return Err(VaultError::Crypto("wrapped DEK truncated".into()));
        }
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&bytes[..NONCE_LEN]);
        let ct = &bytes[NONCE_LEN..];
        let aad = self.inner.kid.as_bytes();
        let pt = zeroize::Zeroizing::new(decrypt(&self.inner.key, &nonce, aad, ct)?);
        if pt.len() != KEY_LEN {
            return Err(VaultError::Crypto(format!(
                "wrapped DEK plaintext is {} bytes; expected {}",
                pt.len(),
                KEY_LEN
            )));
        }
        let mut dek = [0u8; KEY_LEN];
        dek.copy_from_slice(&pt);
        Ok(dek)
    }

    /// Derive the KEK for one tenant realm from this master KEK.
    /// HKDF-SHA256 binds the tenant id into the info string, so each
    /// realm wraps DEKs under its own key material, derivable
    /// deterministically across restarts with nothing stored.
    /// The legacy realm (`""`) returns this handle unchanged, so
    /// pre-realm rows unwrap byte-identically with no migration.
    pub fn realm_handle(&self, tenant_id: &str) -> KekHandle {
        if tenant_id.is_empty() {
            return self.clone();
        }
        let mut info = Vec::with_capacity(32 + tenant_id.len());
        info.extend_from_slice(b"assay-vault-realm-kek/v1");
        info.push(0);
        info.extend_from_slice(tenant_id.as_bytes());
        let derived = hkdf_sha256_32(&self.inner.key, &info);
        KekHandle::from_bytes(format!("{}#realm:{}", self.inner.kid, tenant_id), derived)
    }

    /// BYOK realm handle: tenant-held KEK used directly; the kid stays
    /// stable across master rotation and binds every wrap's AAD.
    pub fn byok_realm_handle(tenant_id: &str, byok_kek: &[u8; KEY_LEN]) -> KekHandle {
        KekHandle::from_bytes(format!("byok:{tenant_id}"), *byok_kek)
    }
}

/// HKDF-SHA256 (RFC 5869) for a 32-byte output: extract with a zero
/// salt, then one expand block. Hand-rolled over `sha2` so deriving
/// a realm key needs no extra dependency.
fn hkdf_sha256_32(ikm: &[u8; KEY_LEN], info: &[u8]) -> [u8; KEY_LEN] {
    let prk = hmac_sha256(&[0u8; 32], ikm);
    let mut msg = Vec::with_capacity(info.len() + 1);
    msg.extend_from_slice(info);
    msg.push(1);
    hmac_sha256(&prk, &msg)
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    const BLOCK_LEN: usize = 64;
    let mut key_block = [0u8; BLOCK_LEN];
    if key.len() > BLOCK_LEN {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    for byte in key_block.iter_mut() {
        *byte ^= 0x36;
    }
    inner.update(key_block);
    inner.update(msg);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    for byte in key_block.iter_mut() {
        *byte ^= 0x36 ^ 0x5c;
    }
    outer.update(key_block);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Content-address a KEK by hashing the public key material so different
/// KEKs get different kids without an external counter. Hex-encoded
/// SHA-256 truncated to 16 chars — 64 bits of collision resistance,
/// short enough to grep for in logs. The hash uses a domain-separation
/// label so pre-image attacks against unrelated SHA-256 outputs don't
/// transfer.
pub(crate) fn mint_kid(key: &[u8; KEY_LEN]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"assay-vault/kek-kid/v1");
    h.update(key);
    let digest = h.finalize();
    format!(
        "kek-{}",
        data_encoding::HEXLOWER_PERMISSIVE.encode(&digest[..8])
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::aead::random_dek;

    #[test]
    fn wrap_unwrap_round_trip() {
        let kek = KekHandle::generate_ephemeral();
        let dek = random_dek();
        let wrapped = kek.wrap_dek(&dek).unwrap();
        let dek2 = kek.unwrap_dek(&wrapped).unwrap();
        assert_eq!(dek, dek2);
    }

    #[test]
    fn unwrap_with_different_kek_fails() {
        let kek_a = KekHandle::generate_ephemeral();
        let kek_b = KekHandle::generate_ephemeral();
        let dek = random_dek();
        let wrapped = kek_a.wrap_dek(&dek).unwrap();
        assert!(
            kek_b.unwrap_dek(&wrapped).is_err(),
            "wrong KEK must fail to unwrap"
        );
    }

    #[test]
    fn unwrap_with_kid_collision_fails() {
        // Construct two KEKs with the same kid but different bytes — AAD
        // matches but key doesn't, so the tag check still fails.
        let key_a = random_dek();
        let key_b = random_dek();
        let kid = "kek-fixed";
        let kek_a = KekHandle::from_bytes(kid, key_a);
        let kek_b = KekHandle::from_bytes(kid, key_b);
        let wrapped = kek_a.wrap_dek(&random_dek()).unwrap();
        assert!(kek_b.unwrap_dek(&wrapped).is_err());
    }

    #[test]
    fn hmac_sha256_matches_known_vector() {
        // Widely published HMAC-SHA256 test vector (key = "key").
        let mac = hmac_sha256(b"key", b"The quick brown fox jumps over the lazy dog");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    #[test]
    fn legacy_realm_handle_is_the_master_handle() {
        let master = KekHandle::generate_ephemeral();
        let legacy = master.realm_handle("");
        assert_eq!(legacy.kid(), master.kid());
        let dek = random_dek();
        let wrapped = master.wrap_dek(&dek).unwrap();
        assert_eq!(legacy.unwrap_dek(&wrapped).unwrap(), dek);
    }

    #[test]
    fn realm_handles_are_isolated_and_deterministic() {
        let master = KekHandle::from_bytes("kek-main", [7u8; KEY_LEN]);
        let alice = master.realm_handle("alice");
        let bob = master.realm_handle("bob");
        assert_eq!(alice.kid(), "kek-main#realm:alice");
        assert_ne!(alice.kid(), bob.kid());
        let dek = random_dek();
        let wrapped = alice.wrap_dek(&dek).unwrap();
        assert!(
            bob.unwrap_dek(&wrapped).is_err(),
            "bob must not unwrap alice"
        );
        assert!(
            master.unwrap_dek(&wrapped).is_err(),
            "master must not unwrap a realm-wrapped DEK"
        );
        // Same master bytes + tenant derive the same handle after a
        // restart, so stored rows stay readable with nothing persisted.
        let restarted = KekHandle::from_bytes("kek-main", [7u8; KEY_LEN]);
        let alice2 = restarted.realm_handle("alice");
        assert_eq!(alice2.unwrap_dek(&wrapped).unwrap(), dek);
    }

    #[test]
    fn truncated_wrapped_dek_fails() {
        let kek = KekHandle::generate_ephemeral();
        let wrapped = WrappedDek(vec![0u8; 5]);
        assert!(kek.unwrap_dek(&wrapped).is_err());
    }

    /// A KEK that reaches a log line is a KEK in the log. The handle
    /// prints its kid, which is public and greppable, and nothing else.
    #[test]
    fn debug_prints_the_kid_and_not_the_key() {
        let key = [0xABu8; KEY_LEN];
        let kek = KekHandle::from_bytes("kek-visible", key);
        let rendered = format!("{kek:?}");
        assert!(rendered.contains("kek-visible"), "{rendered}");
        assert!(rendered.contains("redacted"), "{rendered}");
        assert!(!rendered.contains("171"), "{rendered}");
        assert!(!rendered.contains("ab"), "{rendered}");
    }

    #[test]
    fn kid_is_content_addressed() {
        let key = [42u8; KEY_LEN];
        let kek1 = KekHandle::from_bytes(mint_kid(&key), key);
        let kek2 = KekHandle::from_bytes(mint_kid(&key), key);
        assert_eq!(kek1.kid(), kek2.kid());

        let other = KekHandle::generate_ephemeral();
        assert_ne!(kek1.kid(), other.kid());
    }
}
