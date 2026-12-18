//! WebAuthn / passkey registration + authentication.
//!
//! Plan 12c task 5.2 reference. Wraps [`webauthn_rs`] 0.5 so HTTP
//! handlers can drive register / authenticate without
//! touching the library's verbose builder surface.
//!
//! In-progress state ([`PasskeyRegistration`], [`PasskeyAuthentication`])
//! never leaves the server: the HTTP handlers park it in the manager's
//! [`ceremony`] store and give the client a single-use nonce instead.

pub mod ceremony;

use std::sync::Arc;
use std::time::Duration;

use url::Url;
use uuid::Uuid;
use webauthn_rs::Webauthn;
use webauthn_rs::prelude::{
    CreationChallengeResponse, Passkey, PasskeyAuthentication, PasskeyRegistration,
    PublicKeyCredential, RegisterPublicKeyCredential, RequestChallengeResponse, WebauthnBuilder,
};

use crate::error::{Error, Result};
use crate::store::UserStore;
use ceremony::{CEREMONY_TTL, CeremonyLimits, Clock, PasskeyCeremonyStore};

/// Operator-supplied relying-party config. `rp_id` is the host (no
/// scheme, no port — e.g. `"app.example.com"`); `rp_name` is the
/// human-readable label browsers show; `origin` is the canonical URL of
/// the page that hosts the WebAuthn JS.
///
/// All three come from `engine.toml` so a deployment can run multiple
/// engines behind one RP id without each rebuilding the wiring.
#[derive(Clone, Debug)]
pub struct PasskeyConfig {
    pub rp_id: String,
    pub rp_name: String,
    pub origin: Url,
}

/// Owns the [`Webauthn`] instance + the user store the manager needs to
/// look up existing credentials for the authenticate flow.
///
/// Cheap to clone — both fields are reference-counted.
#[derive(Clone)]
pub struct PasskeyManager {
    webauthn: Arc<Webauthn>,
    users: Arc<dyn UserStore>,
    config: PasskeyConfig,
    ceremonies: Arc<dyn PasskeyCeremonyStore>,
    ceremony_ttl: Duration,
    ceremony_limits: CeremonyLimits,
    clock: Clock,
}

impl PasskeyManager {
    /// Build the manager from operator config + the auth user store.
    /// Errors if the rp_id / origin fail [`webauthn_rs`]'s validation
    /// (e.g. mismatched host, missing TLD on a bare `localhost`-ish
    /// origin in production). `ceremonies` holds in-flight ceremony state
    /// between start and finish.
    pub fn new(
        config: PasskeyConfig,
        users: Arc<dyn UserStore>,
        ceremonies: Arc<dyn PasskeyCeremonyStore>,
    ) -> Result<Self> {
        Self::new_with_origins(config, &[], users, ceremonies)
    }

    /// [`PasskeyManager::new`] with further origins allowed to run ceremonies
    /// for `rp_id`, such as the site that hosts the sign-in pages.
    pub fn new_with_origins(
        config: PasskeyConfig,
        extra_origins: &[Url],
        users: Arc<dyn UserStore>,
        ceremonies: Arc<dyn PasskeyCeremonyStore>,
    ) -> Result<Self> {
        let mut builder = WebauthnBuilder::new(&config.rp_id, &config.origin)
            .map_err(|e| Error::Passkey(format!("WebauthnBuilder::new: {e}")))?
            .rp_name(&config.rp_name);
        for origin in extra_origins {
            builder = builder.append_allowed_origin(origin);
        }
        let webauthn = builder
            .build()
            .map_err(|e| Error::Passkey(format!("WebauthnBuilder::build: {e}")))?;
        Ok(Self {
            webauthn: Arc::new(webauthn),
            users,
            config,
            ceremonies,
            ceremony_ttl: CEREMONY_TTL,
            ceremony_limits: CeremonyLimits::default(),
            clock: Arc::new(ceremony::wall_clock),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_ceremony_clock(mut self, limits: CeremonyLimits, clock: Clock) -> Self {
        self.ceremony_limits = limits;
        self.clock = clock;
        self
    }

    /// Borrow the operator config — handy for `/well-known/...` style
    /// admin endpoints + tests.
    pub fn config(&self) -> &PasskeyConfig {
        &self.config
    }

    /// Borrow the underlying user store. Phase 8 handlers may need it
    /// directly when they upsert the resulting passkey via
    /// [`UserStore::add_passkey`].
    pub fn users(&self) -> &Arc<dyn UserStore> {
        &self.users
    }

    /// Step 1 of registration. Returns the challenge to ship to the
    /// browser plus the in-progress state, which must stay server-side.
    ///
    /// `user_unique_id` is the [`Uuid`] [`webauthn_rs`] uses internally
    /// — typically a deterministic UUIDv5 derived from the user's
    /// `auth.users.id` (or any stable opaque id mapped to UUID space).
    /// `user_name` is the WebAuthn "name" (typically the email);
    /// `display_name` is the human-readable label.
    ///
    /// `auth_user_id` is the canonical opaque id stored on
    /// `auth.users.id` — used to look up existing passkeys so the
    /// browser can exclude them from the prompt. Pass `None` for fresh
    /// signups where no row exists yet.
    pub async fn start_registration(
        &self,
        user_unique_id: Uuid,
        user_name: &str,
        display_name: &str,
        auth_user_id: Option<&str>,
    ) -> Result<(CreationChallengeResponse, PasskeyRegistration)> {
        // Pre-load the user's existing passkeys so the browser can
        // exclude them from the prompt (avoids a duplicate-credential
        // attestation error). Failing this lookup is non-fatal — we just
        // skip exclusion and let webauthn-rs' own duplicate detection
        // catch it on `finish_registration`.
        let exclude = if let Some(uid) = auth_user_id {
            self.users
                .list_passkeys(uid)
                .await
                .map(|creds| {
                    creds
                        .into_iter()
                        .map(|c| c.credential_id.into())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let exclude = if exclude.is_empty() {
            None
        } else {
            Some(exclude)
        };
        self.webauthn
            .start_passkey_registration(user_unique_id, user_name, display_name, exclude)
            .map_err(|e| Error::Passkey(format!("start_passkey_registration: {e}")))
    }

    /// [`PasskeyManager::start_registration`] with the challenge as JSON that
    /// asks for a discoverable credential so sign-in needs no email, but does
    /// not require one: authenticators that cannot store them still register
    /// and sign in by email.
    pub async fn start_registration_discoverable(
        &self,
        user_unique_id: Uuid,
        user_name: &str,
        display_name: &str,
        auth_user_id: Option<&str>,
    ) -> Result<(serde_json::Value, PasskeyRegistration)> {
        let (challenge, state) = self
            .start_registration(user_unique_id, user_name, display_name, auth_user_id)
            .await?;
        let mut challenge = serde_json::to_value(&challenge)
            .map_err(|e| Error::Passkey(format!("encode registration challenge: {e}")))?;
        if let Some(selection) = challenge.pointer_mut("/publicKey/authenticatorSelection") {
            selection["requireResidentKey"] = serde_json::json!(false);
            selection["residentKey"] = serde_json::json!("preferred");
        }
        Ok((challenge, state))
    }

    /// Step 2 of registration. Verifies the browser's
    /// [`RegisterPublicKeyCredential`] against the stored
    /// [`PasskeyRegistration`] state and returns the
    /// [`webauthn_rs::prelude::Passkey`] for the caller to persist via
    /// [`UserStore::add_passkey`].
    ///
    /// We return the library's `Passkey` rather than our
    /// [`crate::store::PasskeyCred`] so handlers can also stash the
    /// serialised form for later re-verification — converting via
    /// [`passkey_to_cred`] is a one-liner when persistence is wanted.
    pub fn finish_registration(
        &self,
        state: &PasskeyRegistration,
        response: &RegisterPublicKeyCredential,
    ) -> Result<Passkey> {
        self.webauthn
            .finish_passkey_registration(response, state)
            .map_err(|e| Error::Passkey(format!("finish_passkey_registration: {e}")))
    }

    /// Step 1 of authentication. Loads the user's stored passkeys via
    /// [`UserStore::list_passkeys`] (caller passes the user_id) and
    /// asks [`webauthn_rs`] for a fresh challenge. Returns the challenge
    /// to ship to the browser plus the in-progress state, which must stay
    /// server-side.
    ///
    /// Errors with [`Error::Passkey`] when the user has no registered
    /// passkeys — callers should fall back to a different auth method
    /// instead of presenting an empty challenge.
    pub async fn start_authentication(
        &self,
        user_id: &str,
    ) -> Result<(RequestChallengeResponse, PasskeyAuthentication)> {
        let stored = self
            .users
            .list_passkeys(user_id)
            .await
            .map_err(|e| Error::Backend(anyhow::anyhow!("list_passkeys({user_id}): {e}")))?;
        if stored.is_empty() {
            return Err(Error::Passkey(format!(
                "no passkeys registered for user {user_id}"
            )));
        }
        // We don't persist the full `Passkey` blob in `auth.passkeys`
        // (only credential_id + public_key + sign_count), so we can't
        // round-trip a `webauthn_rs::Passkey` from the table without a
        // second column carrying the serialised form. For phase 5 we
        // raise a clear error; phase 8 will introduce that column when
        // it wires the actual HTTP handler. Until then, callers that
        // hold a freshly-registered Passkey can call
        // [`PasskeyManager::start_authentication_with`] directly.
        Err(Error::Passkey(format!(
            "passkey reauthentication needs the serialised Passkey blob (count={}); \
             use PasskeyManager::start_authentication_with after wiring `auth.passkeys.passkey_json`",
            stored.len()
        )))
    }

    /// Variant of [`PasskeyManager::start_authentication`] that takes
    /// the already-deserialised [`webauthn_rs::prelude::Passkey`] list
    /// directly. Useful for tests + for any future caller that holds the
    /// serialised blob outside of the canonical store layout.
    pub fn start_authentication_with(
        &self,
        creds: &[Passkey],
    ) -> Result<(RequestChallengeResponse, PasskeyAuthentication)> {
        if creds.is_empty() {
            return Err(Error::Passkey(
                "passkey list is empty; cannot start authentication".to_string(),
            ));
        }
        self.webauthn
            .start_passkey_authentication(creds)
            .map_err(|e| Error::Passkey(format!("start_passkey_authentication: {e}")))
    }

    /// Start a sign-in that names no account: the authenticator offers the
    /// passkeys it holds for this relying party. Modal, not conditional, so
    /// a button press opens the picker.
    pub fn start_discoverable_authentication(
        &self,
    ) -> Result<(
        RequestChallengeResponse,
        webauthn_rs::prelude::DiscoverableAuthentication,
    )> {
        let (mut challenge, state) = self
            .webauthn
            .start_discoverable_authentication()
            .map_err(|e| Error::Passkey(format!("start_discoverable_authentication: {e}")))?;
        challenge.mediation = None;
        Ok((challenge, state))
    }

    /// The user handle the authenticator asserted, when it sent one.
    pub fn identify_discoverable(&self, response: &PublicKeyCredential) -> Option<Uuid> {
        self.webauthn
            .identify_discoverable_authentication(response)
            .ok()
            .map(|(user, _)| user)
    }

    pub fn finish_discoverable_authentication(
        &self,
        state: webauthn_rs::prelude::DiscoverableAuthentication,
        response: &PublicKeyCredential,
        stored: &[Passkey],
    ) -> Result<webauthn_rs::prelude::AuthenticationResult> {
        let keys: Vec<webauthn_rs::prelude::DiscoverableKey> =
            stored.iter().map(Into::into).collect();
        self.webauthn
            .finish_discoverable_authentication(response, state, &keys)
            .map_err(|e| Error::Passkey(format!("finish_discoverable_authentication: {e}")))
    }

    /// Step 2 of authentication. Verifies the browser's
    /// [`PublicKeyCredential`] against the in-progress state and returns
    /// the library's [`AuthenticationResult`].
    ///
    /// The library enforces the sign-counter here: because
    /// [`PasskeyManager::start_authentication_with`] is fed the stored
    /// [`Passkey`] carrying its persisted counter, a regression (clone /
    /// replay) surfaces as a `CredentialPossibleCompromise` error from
    /// the library and this call fails closed. On success the caller
    /// persists the bumped counter — see [`apply_auth_update`] +
    /// [`crate::store::UserStore::update_passkey_counter`].
    pub fn finish_authentication(
        &self,
        state: &PasskeyAuthentication,
        response: &PublicKeyCredential,
    ) -> Result<webauthn_rs::prelude::AuthenticationResult> {
        self.webauthn
            .finish_passkey_authentication(response, state)
            .map_err(|e| Error::Passkey(format!("finish_passkey_authentication: {e}")))
    }
}

/// Project a [`webauthn_rs::prelude::Passkey`] into a
/// [`crate::store::PasskeyCred`] for persistence in `auth.passkeys`.
/// Phase 5 lacks a place for the full serialised `Passkey` JSON blob
/// (the table doesn't have a payload column yet), so the projection is
/// lossy — re-authentication needs a future column to round-trip the
/// blob. Tests and admin tooling that just want to enumerate stored
/// credentials are fine with the projection.
/// Project a freshly-registered [`Passkey`] into a
/// [`crate::store::PasskeyCred`] for persistence in `auth.passkeys`.
///
/// Returns [`Error::Passkey`] if the Passkey cannot be serialised —
/// this must fail loudly at registration time rather than persisting a
/// credential that can never drive a login (a `NULL` `passkey_json`
/// blob means `cred_to_passkey` fails closed at authentication).
pub fn passkey_to_cred(passkey: &Passkey, created_at: f64) -> Result<crate::store::PasskeyCred> {
    // Serialise the full Passkey blob first — if this fails we must
    // not return a partially-built cred.
    let passkey_json = serde_json::to_string(passkey)
        .map_err(|e| Error::Passkey(format!("serialise Passkey for storage: {e}")))?;
    Ok(crate::store::PasskeyCred {
        credential_id: passkey.cred_id().as_ref().to_vec(),
        // Public key bytes aren't directly exposed by webauthn-rs'
        // public surface; we fall back to a JSON serialisation of the
        // COSE key for storage. Phase 8 may swap this for the raw COSE
        // bytes once the schema lands.
        public_key: serde_json::to_vec(passkey.get_public_key()).unwrap_or_default(),
        sign_count: 0,
        transports: Vec::new(),
        created_at,
        passkey_json: Some(passkey_json),
    })
}

/// Reconstruct a [`webauthn_rs::prelude::Passkey`] from a stored
/// [`crate::store::PasskeyCred`]. Returns [`Error::Passkey`] when the row
/// predates the `passkey_json` column (legacy credential that can no
/// longer drive a login and must be re-registered) or the blob fails to
/// deserialise.
pub fn cred_to_passkey(cred: &crate::store::PasskeyCred) -> Result<Passkey> {
    let blob = cred.passkey_json.as_deref().ok_or_else(|| {
        Error::Passkey(
            "stored credential has no serialised Passkey blob (legacy row); re-register the passkey"
                .to_string(),
        )
    })?;
    serde_json::from_str(blob)
        .map_err(|e| Error::Passkey(format!("decode stored Passkey blob: {e}")))
}

/// Apply a successful [`AuthenticationResult`] back onto the stored
/// [`webauthn_rs::prelude::Passkey`] (bumping its sign-count + backup
/// state) and return the re-serialised blob the caller persists via
/// [`UserStore::update_passkey_counter`]. Errors if the credential id
/// doesn't match the result.
pub fn apply_auth_update(
    passkey: &mut Passkey,
    result: &webauthn_rs::prelude::AuthenticationResult,
) -> Result<String> {
    if passkey.update_credential(result).is_none() {
        return Err(Error::Passkey(
            "authentication result credential id does not match stored passkey".to_string(),
        ));
    }
    serde_json::to_string(passkey)
        .map_err(|e| Error::Passkey(format!("re-serialise updated Passkey: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::types::{PasskeyCred, Session, User};
    use crate::store::{SessionStore, UserStore};
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Trivial in-memory user store for unit tests — no persistence,
    /// just enough to satisfy the trait so `PasskeyManager::new` works.
    struct MemUserStore(Mutex<HashMap<String, Vec<PasskeyCred>>>);

    #[async_trait::async_trait]
    impl UserStore for MemUserStore {
        async fn create_user(&self, _user: &User) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get_user_by_id(&self, _id: &str) -> anyhow::Result<Option<User>> {
            Ok(None)
        }
        async fn get_user_by_email(&self, _email: &str) -> anyhow::Result<Option<User>> {
            Ok(None)
        }
        async fn update_user(&self, _user: &User) -> anyhow::Result<()> {
            Ok(())
        }
        async fn set_password_hash(&self, _user_id: &str, _hash: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get_password_hash(&self, _user_id: &str) -> anyhow::Result<Option<String>> {
            Ok(None)
        }
        async fn list_passkeys(&self, user_id: &str) -> anyhow::Result<Vec<PasskeyCred>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(user_id)
                .cloned()
                .unwrap_or_default())
        }
        async fn add_passkey(&self, user_id: &str, cred: &PasskeyCred) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap()
                .entry(user_id.to_string())
                .or_default()
                .push(cred.clone());
            Ok(())
        }
        async fn remove_passkey(&self, _credential_id: &[u8]) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn get_passkey(
            &self,
            credential_id: &[u8],
        ) -> anyhow::Result<Option<(String, PasskeyCred)>> {
            let guard = self.0.lock().unwrap();
            for (uid, creds) in guard.iter() {
                if let Some(c) = creds.iter().find(|c| c.credential_id == credential_id) {
                    return Ok(Some((uid.clone(), c.clone())));
                }
            }
            Ok(None)
        }
        async fn update_passkey_counter(
            &self,
            credential_id: &[u8],
            sign_count: u32,
            passkey_json: &str,
        ) -> anyhow::Result<bool> {
            let mut guard = self.0.lock().unwrap();
            for creds in guard.values_mut() {
                if let Some(c) = creds.iter_mut().find(|c| c.credential_id == credential_id) {
                    c.sign_count = sign_count;
                    c.passkey_json = Some(passkey_json.to_string());
                    return Ok(true);
                }
            }
            Ok(false)
        }
        async fn link_upstream(
            &self,
            _user_id: &str,
            _provider: &str,
            _subject: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get_user_by_upstream(
            &self,
            _provider: &str,
            _subject: &str,
        ) -> anyhow::Result<Option<User>> {
            Ok(None)
        }
        async fn list_users(
            &self,
            _limit: i64,
            _offset: i64,
            _search: Option<&str>,
        ) -> anyhow::Result<Vec<User>> {
            Ok(vec![])
        }
        async fn count_users(&self, _search: Option<&str>) -> anyhow::Result<i64> {
            Ok(0)
        }
        async fn delete_user(&self, _id: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn get_tenant_name(&self, _tenant_id: &str) -> anyhow::Result<Option<String>> {
            Ok(None)
        }
        async fn set_tenant_name(&self, _tenant_id: &str, _name: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn list_upstream_for_user(
            &self,
            _user_id: &str,
        ) -> anyhow::Result<Vec<(String, String)>> {
            Ok(vec![])
        }
        async fn create_signup_invite(
            &self,
            _invite: &crate::store::SignupInvite,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn redeem_signup_invite(
            &self,
            _code_hash: &str,
            _user_id: &str,
            _now: f64,
        ) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn list_signup_invites(&self) -> anyhow::Result<Vec<crate::store::SignupInvite>> {
            Ok(vec![])
        }
        async fn create_signup_invite_within_quota(
            &self,
            _invite: &crate::store::SignupInvite,
            _limit: i64,
        ) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn get_signup_invite(
            &self,
            _code_hash: &str,
        ) -> anyhow::Result<Option<crate::store::SignupInvite>> {
            Ok(None)
        }
        async fn list_signup_invites_for_tenant(
            &self,
            _tenant_id: &str,
        ) -> anyhow::Result<Vec<crate::store::SignupInvite>> {
            Ok(vec![])
        }
        async fn revoke_signup_invite(
            &self,
            _tenant_id: &str,
            _code_hash: &str,
            _now: f64,
        ) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn mark_signup_invite_sent(
            &self,
            _tenant_id: &str,
            _code_hash: &str,
            _email: &str,
        ) -> anyhow::Result<bool> {
            Ok(false)
        }
    }

    #[allow(dead_code)]
    struct MemSessionStore(Mutex<HashMap<String, Session>>);
    #[async_trait::async_trait]
    impl SessionStore for MemSessionStore {
        async fn create(&self, s: &Session) -> anyhow::Result<()> {
            self.0.lock().unwrap().insert(s.id.clone(), s.clone());
            Ok(())
        }
        async fn get(&self, id: &str) -> anyhow::Result<Option<Session>> {
            Ok(self.0.lock().unwrap().get(id).cloned())
        }
        async fn delete(&self, id: &str) -> anyhow::Result<bool> {
            Ok(self.0.lock().unwrap().remove(id).is_some())
        }
        async fn list_for_user(&self, _u: &str) -> anyhow::Result<Vec<Session>> {
            Ok(vec![])
        }
        async fn delete_for_user(&self, _u: &str) -> anyhow::Result<u64> {
            Ok(0)
        }
        async fn purge_expired(&self, _n: f64) -> anyhow::Result<u64> {
            Ok(0)
        }
        async fn list_all(
            &self,
            _limit: i64,
            _offset: i64,
            _user_filter: Option<&str>,
        ) -> anyhow::Result<Vec<Session>> {
            Ok(vec![])
        }
        async fn count_all(&self, _user_filter: Option<&str>) -> anyhow::Result<i64> {
            Ok(0)
        }
    }

    /// These tests never reach the ceremony store.
    struct NoCeremonies;

    #[async_trait::async_trait]
    impl ceremony::PasskeyCeremonyStore for NoCeremonies {
        async fn insert(
            &self,
            _row: &ceremony::CeremonyRow,
            _limits: ceremony::CeremonyLimits,
        ) -> anyhow::Result<()> {
            anyhow::bail!("no ceremony store in this test")
        }
        async fn take(
            &self,
            _nonce_hash: &str,
            _now: f64,
        ) -> anyhow::Result<Option<ceremony::CeremonyRow>> {
            anyhow::bail!("no ceremony store in this test")
        }
    }

    fn manager() -> PasskeyManager {
        let cfg = PasskeyConfig {
            rp_id: "localhost".to_string(),
            rp_name: "Assay Test".to_string(),
            origin: Url::parse("http://localhost:3000").unwrap(),
        };
        let users: Arc<dyn UserStore> = Arc::new(MemUserStore(Mutex::new(HashMap::new())));
        PasskeyManager::new(cfg, users, Arc::new(NoCeremonies)).unwrap()
    }

    #[test]
    fn manager_construction_succeeds_for_localhost() {
        let m = manager();
        assert_eq!(m.config().rp_id, "localhost");
        assert_eq!(m.config().rp_name, "Assay Test");
    }

    #[tokio::test]
    async fn start_registration_emits_a_challenge_and_state() {
        let m = manager();
        let user_id = Uuid::new_v4();
        let (challenge, _state) = m
            .start_registration_discoverable(user_id, "alice@example.com", "Alice", None)
            .await
            .expect("start_registration");
        // The challenge struct exposes `public_key` — sanity-check the
        // user shape made it through.
        assert_eq!(challenge["publicKey"]["user"]["name"], "alice@example.com");
        assert_eq!(challenge["publicKey"]["user"]["displayName"], "Alice");
        assert_eq!(
            challenge["publicKey"]["authenticatorSelection"]["residentKey"],
            "preferred"
        );
    }

    #[tokio::test]
    async fn start_authentication_errors_when_no_passkeys() {
        let m = manager();
        let result = m.start_authentication("user_with_no_keys").await;
        assert!(matches!(result, Err(Error::Passkey(_))));
    }

    #[test]
    fn start_authentication_with_empty_list_errors() {
        let m = manager();
        let result = m.start_authentication_with(&[]);
        assert!(matches!(result, Err(Error::Passkey(_))));
    }
}
