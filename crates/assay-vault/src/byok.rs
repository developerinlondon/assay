//! Retail BYOK: tenant-held realm KEKs. Registration stores only
//! client-wrapped blobs (wrapped KEK + probe); the KEK itself is
//! cached in memory only after a probe-verified unlock. A registered
//! realm that is locked fails closed instead of falling back to the
//! server-derived realm key.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use zeroize::Zeroizing;

use crate::crypto::aead::{KEY_LEN, NONCE_LEN, decrypt, encrypt, random_nonce};
use crate::crypto::kek::KekHandle;
use crate::error::{Result, VaultError};

/// Fixed plaintext every registration probe seals. Unlock compares
/// byte-for-byte, so a wrong KEK cannot produce a passing probe.
pub const PROBE_PLAINTEXT: &[u8] = b"assay-byok-probe/v1";

/// How long an unlocked realm KEK stays in memory without a re-unlock.
pub const UNLOCK_TTL_SECS: u64 = 900;

const MIN_WRAPPED_LEN: usize = 16;
const MAX_WRAPPED_LEN: usize = 8192;
const MIN_PROBE_LEN: usize = NONCE_LEN + 16;
const MAX_PROBE_LEN: usize = 8192;

/// One BYOK registration row (`vault.realm_byok`).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RealmByokRow {
    pub realm: String,
    pub wrapped_kek: Vec<u8>,
    pub probe: Vec<u8>,
    pub kek_kid: String,
    pub created_at: f64,
    pub updated_at: f64,
}

/// Pure-IO store for BYOK registrations. No crypto here.
#[async_trait]
pub trait RealmByokStore: Send + Sync + 'static {
    async fn get(&self, realm: &str) -> Result<Option<RealmByokRow>>;
    async fn put(&self, row: &RealmByokRow) -> Result<()>;
    async fn delete(&self, realm: &str) -> Result<bool>;
}

pub type DynRealmByokStore = Arc<dyn RealmByokStore>;

struct SessionEntry {
    kek: Zeroizing<[u8; KEY_LEN]>,
    expires: Instant,
}

/// In-memory unlocked KEKs. Nothing here survives a restart.
#[derive(Clone, Default)]
pub struct ByokSessions {
    inner: Arc<Mutex<HashMap<String, SessionEntry>>>,
}

impl ByokSessions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn unlock(&self, realm: &str, kek: [u8; KEY_LEN]) {
        let entry = SessionEntry {
            kek: Zeroizing::new(kek),
            expires: Instant::now() + Duration::from_secs(UNLOCK_TTL_SECS),
        };
        self.inner
            .lock()
            .expect("byok sessions mutex poisoned")
            .insert(realm.to_string(), entry);
    }

    pub fn get(&self, realm: &str) -> Option<[u8; KEY_LEN]> {
        let mut map = self.inner.lock().expect("byok sessions mutex poisoned");
        let entry = map.get(realm)?;
        if entry.expires <= Instant::now() {
            map.remove(realm);
            return None;
        }
        Some(*entry.kek)
    }

    pub fn lock(&self, realm: &str) {
        self.inner
            .lock()
            .expect("byok sessions mutex poisoned")
            .remove(realm);
    }

    pub fn is_unlocked(&self, realm: &str) -> bool {
        self.get(realm).is_some()
    }
}

/// Seal a registration probe under a BYOK KEK: `nonce || ciphertext`
/// over [`PROBE_PLAINTEXT`], with the realm kid as AAD. Clients run
/// this locally so the server never sees the KEK at registration.
pub fn seal_probe(kek: &[u8; KEY_LEN], tenant_id: &str) -> Result<Vec<u8>> {
    let kid = KekHandle::byok_realm_handle(tenant_id, kek)
        .kid()
        .to_string();
    let nonce = random_nonce();
    let ct = encrypt(kek, &nonce, kid.as_bytes(), PROBE_PLAINTEXT)?;
    let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

fn verify_probe(row: &RealmByokRow, kek: &[u8; KEY_LEN]) -> Result<()> {
    let fail = || VaultError::Invalid("BYOK unlock failed".into());
    if row.probe.len() < NONCE_LEN + 16 {
        return Err(fail());
    }
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&row.probe[..NONCE_LEN]);
    let pt = decrypt(kek, &nonce, row.kek_kid.as_bytes(), &row.probe[NONCE_LEN..])
        .map_err(|_| fail())?;
    if pt != PROBE_PLAINTEXT {
        return Err(fail());
    }
    Ok(())
}

fn validate_len(name: &str, len: usize, min: usize, max: usize) -> Result<()> {
    if !(min..=max).contains(&len) {
        return Err(VaultError::Invalid(format!(
            "{name} must be {min}..={max} bytes, got {len}"
        )));
    }
    Ok(())
}

/// Resolves realm KEKs and owns the register / unlock lifecycle.
#[derive(Clone)]
pub struct ByokResolver {
    store: DynRealmByokStore,
    sessions: ByokSessions,
}

impl ByokResolver {
    pub fn new(store: DynRealmByokStore, sessions: ByokSessions) -> Self {
        Self { store, sessions }
    }

    pub fn sessions(&self) -> &ByokSessions {
        &self.sessions
    }

    /// The KEK handle for one realm: BYOK-unlocked when registered,
    /// server-derived HKDF otherwise, `Sealed` when registered+locked.
    pub async fn realm_kek(&self, master: &KekHandle, tenant_id: &str) -> Result<KekHandle> {
        if self.store.get(tenant_id).await?.is_some() {
            return match self.sessions.get(tenant_id) {
                Some(kek) => Ok(KekHandle::byok_realm_handle(tenant_id, &kek)),
                None => Err(VaultError::Sealed),
            };
        }
        Ok(master.realm_handle(tenant_id))
    }

    pub async fn register(
        &self,
        tenant_id: &str,
        wrapped_kek: &[u8],
        probe: &[u8],
    ) -> Result<String> {
        validate_len(
            "wrapped_kek",
            wrapped_kek.len(),
            MIN_WRAPPED_LEN,
            MAX_WRAPPED_LEN,
        )?;
        validate_len("probe", probe.len(), MIN_PROBE_LEN, MAX_PROBE_LEN)?;
        if self.store.get(tenant_id).await?.is_some() {
            return Err(VaultError::Conflict(
                "realm already registered for BYOK".into(),
            ));
        }
        let kid = KekHandle::byok_realm_handle(tenant_id, &[0u8; KEY_LEN])
            .kid()
            .to_string();
        self.store
            .put(&RealmByokRow {
                realm: tenant_id.to_string(),
                wrapped_kek: wrapped_kek.to_vec(),
                probe: probe.to_vec(),
                kek_kid: kid.clone(),
                created_at: 0.0,
                updated_at: 0.0,
            })
            .await?;
        Ok(kid)
    }

    pub async fn unlock(&self, tenant_id: &str, kek: &[u8; KEY_LEN]) -> Result<()> {
        let row = self
            .store
            .get(tenant_id)
            .await?
            .ok_or(VaultError::NotFound)?;
        verify_probe(&row, kek)?;
        self.sessions.unlock(tenant_id, *kek);
        Ok(())
    }

    pub fn lock(&self, tenant_id: &str) {
        self.sessions.lock(tenant_id);
    }

    pub async fn status(&self, tenant_id: &str) -> Result<(bool, bool)> {
        let registered = self.store.get(tenant_id).await?.is_some();
        Ok((registered, self.sessions.is_unlocked(tenant_id)))
    }

    pub async fn unregister(&self, tenant_id: &str) -> Result<bool> {
        let deleted = self.store.delete(tenant_id).await?;
        if deleted {
            self.sessions.lock(tenant_id);
        }
        Ok(deleted)
    }
}
