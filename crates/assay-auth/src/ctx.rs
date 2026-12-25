//! Composed auth context — the value engine state holds for the auth
//! module.
//!
//! Phase 4 wires user/session stores and (when JWT is enabled) the
//! [`crate::jwt::JwtConfig`]. Later phases extend this with the
//! Zanzibar store and OIDC provider registry. The struct is `Clone`
//! because axum's `FromRef` model requires it.

use std::sync::Arc;

use crate::biscuit::BiscuitConfig;
use crate::store::{AgentIdentityStore, SessionStore, UserStore};

#[cfg(feature = "auth-recovery")]
use crate::recovery::PasswordRecovery;

#[cfg(feature = "auth-jwt")]
use crate::external_jwt::ExternalJwtIssuer;
#[cfg(feature = "auth-jwt")]
use crate::jwt::JwtConfig;
#[cfg(feature = "auth-oidc")]
use crate::oidc::OidcRegistry;
#[cfg(feature = "auth-oidc-provider")]
use crate::oidc_provider::OidcProviderConfig;
#[cfg(feature = "auth-passkey")]
use crate::passkey::PasskeyManager;
#[cfg(feature = "auth-zanzibar")]
use crate::zanzibar::ZanzibarStore;

/// Data another module stores about an agent.
#[async_trait::async_trait]
pub trait DataHook: Send + Sync {
    /// The agent with `did` in `tenant_id` was removed: drop what is kept
    /// for it.
    async fn agent_removed(&self, tenant_id: &str, did: &str) -> anyhow::Result<()>;

    /// The account `user_id`, whose DID was `did`, was purged: drop what is
    /// kept for it. Runs again if the purge is retried.
    async fn account_purged(&self, user_id: &str, did: &str) -> anyhow::Result<()>;
}

#[derive(Clone, Default)]
pub struct DataHooks(Arc<std::sync::RwLock<Vec<Arc<dyn DataHook>>>>);

impl DataHooks {
    pub fn register(&self, hook: Arc<dyn DataHook>) {
        self.0.write().unwrap_or_else(|e| e.into_inner()).push(hook);
    }

    pub async fn agent_removed(&self, tenant_id: &str, did: &str) -> anyhow::Result<()> {
        let hooks = self.0.read().unwrap_or_else(|e| e.into_inner()).clone();
        for h in hooks {
            h.agent_removed(tenant_id, did).await?;
        }
        Ok(())
    }

    pub async fn account_purged(&self, user_id: &str, did: &str) -> anyhow::Result<()> {
        let hooks = self.0.read().unwrap_or_else(|e| e.into_inner()).clone();
        for h in hooks {
            h.account_purged(user_id, did).await?;
        }
        Ok(())
    }
}

#[derive(Clone)]
#[non_exhaustive]
pub struct AuthCtx {
    organisation_only: bool,
    /// Authoritative user record store. Carries password hashes,
    /// upstream-provider links, and passkeys.
    pub users: Arc<dyn UserStore>,
    /// Session record store — opaque session id + CSRF token + expiry.
    pub sessions: Arc<dyn SessionStore>,
    /// Failed password logins, per account and per client address.
    #[cfg(feature = "auth-session")]
    pub login_guard: Arc<crate::session::login_guard::LoginGuard>,
    /// Agent identity store (blueprints/instances). Optional.
    pub agent_identity: Option<Arc<dyn AgentIdentityStore>>,
    /// Tenant console state: groups, grant requests, personal access
    /// tokens, tenant audit, agent last-seen. Optional; console routes
    /// answer 503 without it.
    pub console: Option<Arc<dyn crate::console::ConsoleStore>>,
    /// Email sender for member notifications; `None` sends nothing.
    pub notifier: Option<Arc<dyn crate::console::notify::Notifier>>,
    /// URL guard and sealing key for the audit export sink.
    pub outbound: Option<Arc<crate::outbound::Outbound>>,
    /// Modules holding per-agent or per-account data (messages) register
    /// here; removal and erasure call every hook. Shared by every clone.
    pub data_hooks: DataHooks,
    /// Optional vault-backed profile reader for recovery bundles.
    /// Wired by the engine when the vault module is present.
    pub recovery_profile: Option<Arc<dyn crate::store::RecoveryProfileReader>>,
    /// Mails sign-up invite codes. Optional; the send route answers 503
    /// without it.
    pub invite_mailer: Option<Arc<dyn crate::signup::InviteMailer>>,
    /// Page an invite email links to, `?code=` appended.
    pub signup_url: Option<String>,
    /// Services every new Org is subscribed to at sign-up.
    pub signup_services: Vec<crate::signup::SignupService>,
    #[cfg(feature = "auth-recovery")]
    pub recovery: Option<PasswordRecovery>,
    /// Biscuit capability-token issuer + verifier. Foundational
    /// (always present): wraps the active root keypair loaded from
    /// `auth.biscuit_root_keys` (or generated on first boot). Used for
    /// share links, delegated upload caps, worker capability tokens,
    /// edge auth, and any flow that wants offline-verifiable bearer
    /// tokens. See [`crate::biscuit::BiscuitConfig`].
    pub biscuit: BiscuitConfig,
    /// JWT issuance/verification configuration. Active key + history;
    /// see [`crate::jwt::JwtConfig`]. Present only when the
    /// `auth-jwt` feature is enabled.
    #[cfg(feature = "auth-jwt")]
    pub jwt: Option<JwtConfig>,
    /// External OIDC issuers trusted to mint JWTs the engine accepts
    /// pass-through. Empty by default; populated by engine boot from
    /// `[[auth.external_issuers]]` blocks in `engine.toml` via the
    /// [`AuthCtx::with_external_issuers`] builder. See
    /// [`crate::external_jwt::ExternalJwtIssuer`] for the verifier
    /// shape. When non-empty, the engine boots without requiring
    /// operator users / `admin_api_keys` — pass-through tokens are
    /// considered sufficient identity proof.
    ///
    /// `Arc<[T]>` so cloning `AuthCtx` (which axum's `FromRef` does
    /// per request that extracts it) bumps a single refcount instead
    /// of allocating a fresh `Vec`. Each `ExternalJwtIssuer` already
    /// owns its mutable state (the JWKS) behind its own `Arc<RwLock>`,
    /// so the inner type doesn't need an extra `Arc` wrap.
    ///
    /// Field is private so future entries (per-issuer policy, claim
    /// mappers, etc.) can be added without breaking downstream
    /// construction. Read via [`AuthCtx::external_issuers`].
    #[cfg(feature = "auth-jwt")]
    external_issuers: Arc<[ExternalJwtIssuer]>,
    /// Slug-keyed registry of discovered upstream OIDC providers.
    /// Engine boot constructs an empty registry; admin CRUD (or seed
    /// config) populates it. See [`crate::oidc::OidcRegistry`].
    #[cfg(feature = "auth-oidc")]
    pub oidc: Option<OidcRegistry>,
    /// WebAuthn / passkey manager. Wraps a single
    /// [`webauthn_rs::Webauthn`] built from the operator's RP config.
    /// See [`crate::passkey::PasskeyManager`].
    #[cfg(feature = "auth-passkey")]
    pub passkeys: Option<PasskeyManager>,
    /// Zanzibar / ReBAC permission store. Optional — engine boot wires
    /// the appropriate backend (Postgres / SQLite) once the auth schema
    /// migration has run. See [`crate::zanzibar::ZanzibarStore`] for
    /// the trait surface; full Keto/SpiceDB feature parity (recursive
    /// CTE walk, expand, lookup_*) lives behind it.
    #[cfg(feature = "auth-zanzibar")]
    pub zanzibar: Option<Arc<dyn ZanzibarStore>>,
    /// Full OIDC provider — discovery, JWKS, /authorize, /token,
    /// /userinfo, /revoke, /introspect, federation. Optional because a
    /// deployment may use assay-engine purely as an OIDC client; engine
    /// boot constructs the config once the V4 migration has run and
    /// the upstream provider rows are loaded into the registry.
    #[cfg(feature = "auth-oidc-provider")]
    pub oidc_provider: Option<OidcProviderConfig>,
}

impl AuthCtx {
    /// Construct a context from the bare minimum required by phase 4 —
    /// user and session stores. Biscuit is initialised with an
    /// ephemeral keypair (no DB row) so unit tests + downstream callers
    /// that don't run engine boot can still construct an [`AuthCtx`].
    /// Engine boot replaces the biscuit field via
    /// [`AuthCtx::with_biscuit`] once the persistent root key has been
    /// loaded from `auth.biscuit_root_keys`.
    pub fn new(users: Arc<dyn UserStore>, sessions: Arc<dyn SessionStore>) -> Self {
        Self {
            users,
            sessions,
            #[cfg(feature = "auth-session")]
            login_guard: Arc::default(),
            agent_identity: None,
            console: None,
            notifier: None,
            outbound: None,
            data_hooks: DataHooks::default(),
            recovery_profile: None,
            invite_mailer: None,
            signup_url: None,
            organisation_only: false,
            signup_services: Vec::new(),
            #[cfg(feature = "auth-recovery")]
            recovery: None,
            biscuit: BiscuitConfig::generate_ephemeral(),
            #[cfg(feature = "auth-jwt")]
            jwt: None,
            #[cfg(feature = "auth-jwt")]
            external_issuers: Arc::from([]),
            #[cfg(feature = "auth-oidc")]
            oidc: None,
            #[cfg(feature = "auth-passkey")]
            passkeys: None,
            #[cfg(feature = "auth-zanzibar")]
            zanzibar: None,
            #[cfg(feature = "auth-oidc-provider")]
            oidc_provider: None,
        }
    }

    /// Failed-login limits and how the caller's address is found.
    #[cfg(feature = "auth-session")]
    pub fn with_login_guard(mut self, guard: crate::session::login_guard::LoginGuard) -> Self {
        self.login_guard = Arc::new(guard);
        self
    }

    #[cfg(feature = "auth-recovery")]
    pub fn with_recovery(mut self, recovery: PasswordRecovery) -> Self {
        self.recovery = Some(recovery);
        self
    }

    /// Replace the JWT configuration. Used by engine boot once the
    /// JWKS keys have been loaded from `auth.jwks_keys`.
    #[cfg(feature = "auth-jwt")]
    pub fn with_jwt(mut self, jwt: JwtConfig) -> Self {
        self.jwt = Some(jwt);
        self
    }

    /// Replace the external-issuer list. Used by engine boot after
    /// each issuer's discovery + initial JWKS fetch completes. The
    /// `Vec` is consumed and stored as `Arc<[T]>` so subsequent
    /// `AuthCtx` clones share the same slice via refcount.
    #[cfg(feature = "auth-jwt")]
    pub fn with_external_issuers(mut self, issuers: Vec<ExternalJwtIssuer>) -> Self {
        self.external_issuers = issuers.into();
        self
    }

    /// Read access to the configured external issuers. Used by the
    /// auth gate's JWT pass-through fallthrough.
    #[cfg(feature = "auth-jwt")]
    pub fn external_issuers(&self) -> &[ExternalJwtIssuer] {
        &self.external_issuers
    }

    /// Replace the OIDC registry. Engine boot creates an empty registry
    /// for unconfigured deployments; once admin CRUD lands, the same
    /// builder runs after the seed providers are loaded.
    #[cfg(feature = "auth-oidc")]
    pub fn with_oidc(mut self, oidc: OidcRegistry) -> Self {
        self.oidc = Some(oidc);
        self
    }

    /// Replace the passkey manager. Optional — the manager owns a live
    /// [`webauthn_rs::Webauthn`] built from the engine's RP config and
    /// is only constructible when that config is present.
    #[cfg(feature = "auth-passkey")]
    pub fn with_passkeys(mut self, passkeys: PasskeyManager) -> Self {
        self.passkeys = Some(passkeys);
        self
    }

    /// Replace the biscuit configuration. Engine boot loads the active
    /// root key from `auth.biscuit_root_keys` (or generates one on
    /// first boot) and feeds the result here.
    pub fn with_biscuit(mut self, biscuit: BiscuitConfig) -> Self {
        self.biscuit = biscuit;
        self
    }

    /// Replace the Zanzibar store. Engine boot constructs the
    /// appropriate backend impl after the auth schema migration runs;
    /// see `crates/assay-engine/src/init.rs`. Phase 6 only wires the
    /// builder + the migration; full AuthCtx composition happens in
    /// phase 8 alongside HTTP route mounting.
    #[cfg(feature = "auth-zanzibar")]
    pub fn with_zanzibar(mut self, zanzibar: Arc<dyn ZanzibarStore>) -> Self {
        self.zanzibar = Some(zanzibar);
        self
    }

    /// Replace the OIDC provider configuration. Engine boot constructs
    /// the appropriate stores (PG / SQLite) after the V4 auth schema
    /// migration runs; see `crates/assay-engine/src/init.rs`.
    /// only wires the builder + the migrations + the placeholder
    /// router; phase 8 weaves the resolved AuthCtx into the actual
    /// `/authorize` and `/token` HTTP handlers.
    #[cfg(feature = "auth-oidc-provider")]
    pub fn with_oidc_provider(mut self, oidc_provider: OidcProviderConfig) -> Self {
        self.oidc_provider = Some(oidc_provider);
        self
    }

    pub fn with_agent_identity(mut self, store: Arc<dyn AgentIdentityStore>) -> Self {
        self.agent_identity = Some(store);
        self
    }

    /// Require explicit organisations for workspace operations and consent.
    pub fn with_organisation_only(mut self, enabled: bool) -> Self {
        self.organisation_only = enabled;
        self
    }

    pub fn organisation_only(&self) -> bool {
        self.organisation_only
    }

    pub(crate) fn permits_org(&self, id: &str) -> bool {
        !self.organisation_only || id.starts_with(crate::console::orgs::ORG_PREFIX)
    }

    pub fn with_console(mut self, store: Arc<dyn crate::console::ConsoleStore>) -> Self {
        self.console = Some(store);
        self
    }

    pub fn with_signup(
        mut self,
        mailer: Option<Arc<dyn crate::signup::InviteMailer>>,
        signup_url: String,
        services: Vec<crate::signup::SignupService>,
    ) -> Self {
        self.invite_mailer = mailer;
        self.signup_url = Some(signup_url);
        self.signup_services = services;
        self
    }

    pub fn with_recovery_profile(
        mut self,
        reader: Arc<dyn crate::store::RecoveryProfileReader>,
    ) -> Self {
        self.recovery_profile = Some(reader);
        self
    }
}
