//! Embedded-mode entrypoints for `assay-engine`.
//!
//! Use case: a parent binary wants to compose engine into its own
//! [`axum::Router`] rather than running engine standalone via
//! [`crate::run`].
//!
//! ```no_run
//! # async fn example() -> anyhow::Result<()> {
//! use assay_engine::embedded;
//! use assay_engine::config::EngineConfig;
//! use std::path::Path;
//!
//! let cfg = EngineConfig::from_file(Path::new("engine.toml"))?;
//! let engine = embedded::build(cfg).await?;
//! // Mount engine.router on parent's listener
//! // Use engine.pool for parent's queries (engine confines its
//! //   writes to its own schemas)
//! # let _ = engine;
//! # Ok(())
//! # }
//! ```
//!
//! The standalone [`crate::run`] is implemented as a thin wrapper
//! around [`build`] + a serve loop; standalone behaviour is unchanged.
//!
//! # Compared to the previous (now-closed) PR exposing four
//! # `pub fn build_*_ctx_*` helpers
//!
//! Embedded mode is a first-class concept here: one type, one
//! function, one symmetric `migrate` helper. Internal ctx-builders
//! (`build_auth_ctx_{pg,sqlite}`, `build_vault_ctx_{pg,sqlite}`)
//! stay `pub(crate)` — they are implementation details. Preconditions
//! that prevent operator lockout (no operator users + no admin
//! api-keys + no external issuers) are enforced inside [`build`] and
//! cannot be skipped.

use std::sync::Arc;

use assay_dashboard::{DashboardCtx, WhitelabelConfig};
use assay_domain::events::EngineEventBus;
use assay_workflow::{WorkflowCtx, WorkflowStore};

use crate::config::EngineConfig;
use crate::init::EngineBoot;
use crate::state::EngineState;

/// Engine composed for embedding into a parent binary. See module
/// docs.
///
/// Marked `#[non_exhaustive]` so future fields (graceful-shutdown
/// handle, metrics handle, …) can be added without breaking
/// downstream pattern-matching.
#[non_exhaustive]
pub struct EmbeddedEngine {
    /// Engine's [`axum::Router`]. Mount on parent's listener at root,
    /// or under a sub-path. URL surface includes:
    ///   - `/api/v1/engine/*` — engine + per-module APIs
    ///   - `/auth/*` — OIDC spec endpoints (when auth module enabled)
    ///   - `/api/v1/vault/*` — vault APIs (when vault module enabled)
    ///   - `/workflow/`, `/auth/console`, `/engine/console`,
    ///     `/vault/console` — assay-dashboard SPAs
    pub router: axum::Router,

    /// Backend-typed pool engine's modules use. Parent may share for
    /// its own queries; engine confines writes to its own schemas
    /// (`engine.*`, `workflow.*`, `auth.*`, `vault.*` on PG; per-
    /// module `.db` files on sqlite via ATTACH).
    pub pool: EmbeddedPool,

    /// This engine instance's `engine.instances` row id. Surface in
    /// parent's introspection endpoints if useful.
    pub instance_id: uuid::Uuid,

    /// Names of modules attached/enabled at boot. Mirrors
    /// `EngineState::modules` but cloned out so the parent doesn't
    /// need to keep an `Arc<EngineState>` around.
    pub modules: Vec<String>,

    /// `assay-engine` crate version.
    pub engine_version: &'static str,

    /// Composed auth context, when the auth module is enabled.
    /// Lets a composition root build module contexts (e.g. mail)
    /// that authenticate principals without owning the auth store.
    pub auth_ctx: Option<assay_auth::AuthCtx>,

    /// Event bus shared with the engine's modules.
    pub event_bus: Arc<dyn EngineEventBus>,
}

/// Backend-typed pool. Engine's internal code paths are backend-
/// specific (PG advisory locks, SQLite ATTACH for multi-module DB
/// files); we expose typed pools so downstream can dispatch on the
/// variant explicitly rather than guess.
///
/// Marked `#[non_exhaustive]` so future backends (e.g., MySQL) can
/// be added without breaking exhaustive matches.
#[non_exhaustive]
pub enum EmbeddedPool {
    #[cfg(feature = "backend-postgres")]
    Postgres(sqlx::PgPool),
    #[cfg(feature = "backend-sqlite")]
    Sqlite(sqlx::SqlitePool),
}

/// Build engine for embedding. Internally:
///
///   1. Open pool against `cfg.backend` via [`EngineBoot::run`]
///      (which also runs engine + per-module schema migrations).
///   2. Bootstrap module contexts (auth, vault, workflow).
///   3. **Enforce preconditions** — refuse to start when auth is on
///      and the deployment has no operator users, no admin api-keys,
///      and no external OIDC issuers (would lock the operator out).
///   4. Compose [`axum::Router`] via [`crate::server::build_app`].
///   5. Spawn engine's background tasks (events outbox cleanup;
///      module-specific schedulers spawn during ctx construction).
///
/// Returns `Err` on any of: pool-open failure, migration failure,
/// ctx-build failure, precondition failure. The `Err` carries a
/// helpful operator-facing message when the cause is configuration.
pub async fn build(cfg: EngineConfig) -> anyhow::Result<EmbeddedEngine> {
    build_excluding(cfg, &[]).await
}

/// Like [`build`], but modules named in `exclude` are not attached
/// at boot (no context built, no routes mounted). Lets a
/// composition root serve a module's surface itself — e.g. the
/// mail API on a product-owned store — instead of duplicating it.
pub async fn build_excluding(
    cfg: EngineConfig,
    exclude: &[&str],
) -> anyhow::Result<EmbeddedEngine> {
    let boot = EngineBoot::run(&cfg).await?;
    match boot {
        #[cfg(feature = "backend-postgres")]
        EngineBoot::Postgres(mut b) => {
            b.modules.retain(|m| !exclude.contains(&m.as_str()));
            build_pg(cfg, b).await
        }
        #[cfg(feature = "backend-sqlite")]
        EngineBoot::Sqlite(mut b) => {
            b.modules.retain(|m| !exclude.contains(&m.as_str()));
            build_sqlite(cfg, b).await
        }
    }
}

#[cfg(feature = "backend-postgres")]
#[cfg(feature = "vault")]
struct VaultRecoveryProfileReader {
    kv: assay_vault::KvService<assay_vault::ctx::DynKvStore>,
}

#[cfg(feature = "vault")]
#[async_trait::async_trait]
impl assay_auth::store::RecoveryProfileReader for VaultRecoveryProfileReader {
    async fn read_profile(
        &self,
        realm: &str,
        instance_id: &str,
    ) -> Result<Option<String>, assay_auth::store::ProfileReadError> {
        use assay_auth::store::ProfileReadError;
        let path = assay_auth::agent_identity::profile_path(instance_id);
        match self.kv.get_for_tenant(realm, &path, None).await {
            Ok(read) => Ok(Some(String::from_utf8_lossy(&read.plaintext).into_owned())),
            Err(assay_vault::VaultError::NotFound) => Ok(None),
            Err(assay_vault::VaultError::Sealed) => Err(ProfileReadError::Sealed),
            Err(e) => Err(ProfileReadError::Backend(anyhow::anyhow!("{e}"))),
        }
    }
}

async fn build_pg(cfg: EngineConfig, b: crate::init::PgBoot) -> anyhow::Result<EmbeddedEngine> {
    let store = assay_workflow::PostgresStore::from_pool(b.pool.clone())
        .await
        .map_err(|e| anyhow::anyhow!("workflow store (pg): {e}"))?;
    let auth_ctx = crate::build_auth_ctx_pg(&cfg, &b.pool).await?;
    #[cfg(feature = "vault")]
    let vault_ctx = crate::build_vault_ctx_pg(&cfg.vault.sealing, &b.modules, &b.pool).await?;
    #[cfg(not(feature = "vault"))]
    let vault_ctx: Option<()> = None;

    #[cfg(feature = "vault")]
    let auth_ctx =
        match &vault_ctx {
            Some(vault_ctx) => match &vault_ctx.kv {
                Some(kv) => auth_ctx.with_recovery_profile(std::sync::Arc::new(
                    VaultRecoveryProfileReader { kv: kv.clone() },
                )),
                None => auth_ctx,
            },
            None => auth_ctx,
        };

    #[cfg(feature = "mail")]
    let mail_ctx = build_mail_ctx(
        &cfg,
        &b.modules,
        std::sync::Arc::new(assay_mail::store::PostgresMailStore::new(b.pool.clone())),
        &b.bus,
        &auth_ctx,
    )?;

    compose(
        cfg,
        store,
        b.bus,
        b.modules,
        b.instance_id,
        Some(auth_ctx),
        vault_ctx,
        #[cfg(feature = "mail")]
        mail_ctx,
        EmbeddedPool::Postgres(b.pool),
    )
    .await
}

#[cfg(feature = "backend-sqlite")]
async fn build_sqlite(
    cfg: EngineConfig,
    b: crate::init::SqliteBoot,
) -> anyhow::Result<EmbeddedEngine> {
    let store = assay_workflow::SqliteStore::from_attached_pool(b.pool.clone())
        .await
        .map_err(|e| anyhow::anyhow!("workflow store (sqlite): {e}"))?;
    let auth_ctx = crate::build_auth_ctx_sqlite(&cfg, &b.pool).await?;
    #[cfg(feature = "vault")]
    let vault_ctx = crate::build_vault_ctx_sqlite(&cfg.vault.sealing, &b.modules, &b.pool).await?;
    #[cfg(not(feature = "vault"))]
    let vault_ctx: Option<()> = None;

    #[cfg(feature = "vault")]
    let auth_ctx =
        match &vault_ctx {
            Some(vault_ctx) => match &vault_ctx.kv {
                Some(kv) => auth_ctx.with_recovery_profile(std::sync::Arc::new(
                    VaultRecoveryProfileReader { kv: kv.clone() },
                )),
                None => auth_ctx,
            },
            None => auth_ctx,
        };

    #[cfg(feature = "mail")]
    let mail_ctx = build_mail_ctx(
        &cfg,
        &b.modules,
        std::sync::Arc::new(assay_mail::store::SqliteMailStore::new(b.pool.clone())),
        &b.bus,
        &auth_ctx,
    )?;

    compose(
        cfg,
        store,
        b.bus,
        b.modules,
        b.instance_id,
        Some(auth_ctx),
        vault_ctx,
        #[cfg(feature = "mail")]
        mail_ctx,
        EmbeddedPool::Sqlite(b.pool),
    )
    .await
}

/// Messages context, present only when the `mail` module row is enabled.
/// A delivery key that is configured but unreadable stops the boot.
#[cfg(feature = "mail")]
fn build_mail_ctx(
    cfg: &crate::config::EngineConfig,
    modules: &[String],
    store: std::sync::Arc<dyn assay_mail::store::MailStore>,
    bus: &Arc<dyn EngineEventBus>,
    auth: &assay_auth::AuthCtx,
) -> anyhow::Result<Option<assay_mail::MailCtx>> {
    if !modules.iter().any(|m| m == "mail") {
        return Ok(None);
    }
    let m = &cfg.messages;
    let limits = assay_mail::MailLimits {
        max_body_bytes: m.max_body_bytes,
        max_message_bytes: m.max_message_bytes,
        max_inline_part_bytes: m.max_inline_part_bytes,
        max_parts: m.max_parts,
        max_file_bytes: m.max_file_bytes,
        tenant_blob_quota_bytes: m.tenant_blob_quota_bytes,
        unreferenced_blob_ttl_secs: m.unreferenced_blob_ttl_secs,
        a2a_blocking_wait_secs: m.a2a_blocking_wait_secs,
        hop_cap: m.hop_cap,
        rate_limit_per_pair: m.rate_limit_per_pair,
        rate_limit_per_instance: m.rate_limit_per_instance,
        rate_window_secs: m.rate_window_secs,
        default_ttl_secs: m.default_ttl_secs,
        max_page_size: m.max_page_size,
        purge_grace_secs: m.purge_grace_secs,
        audit_retention_secs: m.audit_retention_secs,
        purge_interval_secs: m.purge_interval_secs,
        ..assay_mail::MailLimits::default()
    };
    let mut ctx = assay_mail::MailCtx::new(store, Arc::clone(bus), limits)
        .with_public_base(m.public_url.as_deref().unwrap_or(&cfg.server.public_url))
        .with_auth(auth.clone())
        .with_allowed_origins(&cfg.auth.cors_allowed_origins)
        .with_files(m.files.build()?);
    ctx.files.cfg.check_base(ctx.base())?;
    if let Some(key) = m.delivery_key()? {
        let mut secrets = assay_mail::outbound::SecretBox::from_encoded(&key)?;
        for previous in m.previous_delivery_keys()? {
            secrets = secrets.with_previous_encoded(&previous)?;
        }
        let guard = assay_mail::outbound::Guard::new(&m.outbound_allow_origins);
        ctx = ctx.with_delivery(assay_mail::DeliveryCtx::new(secrets, guard));
    }
    assay_mail::spawn_maintenance(&ctx);
    assay_mail::spawn_delivery(&ctx);
    Ok(Some(ctx))
}

/// Common composition step shared between PG + SQLite paths.
///
/// Mirrors the body of the previous private `run_with_store` (now
/// removed) minus the final `server::serve` call: builds the Lua-
/// VM-equivalent state container, spawns the engine_events cleanup
/// task, and constructs the [`axum::Router`]. The caller (this
/// module's `build`, or the standalone `run` wrapper) decides what
/// to do with the resulting router.
//
// 8 args (1 over clippy's default limit) — splitting them into a
// struct just to placate the lint adds boilerplate without making
// the call sites clearer (each call site is a single-use match
// arm). Allow the lint here.
#[allow(clippy::too_many_arguments)]
async fn compose<S: WorkflowStore + Clone + 'static>(
    cfg: EngineConfig,
    store: S,
    bus: Arc<dyn EngineEventBus>,
    modules: Vec<String>,
    instance_id: uuid::Uuid,
    auth_ctx: Option<assay_auth::AuthCtx>,
    #[cfg(feature = "vault")] vault_ctx: Option<assay_vault::VaultCtx>,
    #[cfg(not(feature = "vault"))] _vault_ctx: Option<()>,
    #[cfg(feature = "mail")] mail_ctx: Option<assay_mail::MailCtx>,
    pool: EmbeddedPool,
) -> anyhow::Result<EmbeddedEngine> {
    // Precondition: refuse to start when auth is on and no operator
    // user / api-key / external issuer is configured. Same logic as
    // the previous run_with_store, lifted unchanged.
    if let Some(auth) = auth_ctx.as_ref() {
        let user_count = auth
            .users
            .count_users(None)
            .await
            .map_err(|e| anyhow::anyhow!("count auth.users: {e}"))?;
        if user_count == 0
            && cfg.auth.admin_api_keys.is_empty()
            && cfg.auth.external_issuers().is_empty()
        {
            anyhow::bail!(
                "engine refuses to start: no operator users exist, \
                 `auth.admin_api_keys` is empty, and no external issuers \
                 are configured. Either run `assay-engine bootstrap-admin \
                 --email <e> --password <p>` to seed the first user, add \
                 at least one entry to `auth.admin_api_keys` in \
                 engine.toml as a break-glass, or configure \
                 `[[auth.external_issuers]]` with an upstream OIDC \
                 provider (e.g. Hydra) that mints the JWTs your callers \
                 forward."
            );
        }
    }

    let workflow_ctx: Arc<WorkflowCtx<S>> =
        crate::server::build_workflow_ctx_with_bus(store, Arc::clone(&bus));

    // Hourly sweep of the engine_events outbox. Detached — the handle
    // lives for the process lifetime; nothing to await for clean
    // shutdown (prune is idempotent, missed tick is fine).
    let cleanup_bus = Arc::clone(&bus);
    let events_ttl_secs = cfg.engine_events_ttl_secs;
    assay_domain::supervise::spawn_supervised("engine-events-cleanup", move || {
        assay_workflow::events_cleanup::run_events_cleanup(
            Arc::clone(&cleanup_bus),
            std::time::Duration::from_secs(3600),
            events_ttl_secs,
        )
    });

    let whitelabel = Arc::new(WhitelabelConfig::from_env());
    let asset_version = env!("CARGO_PKG_VERSION").to_string();
    let dashboard_ctx = Arc::new(DashboardCtx::new(whitelabel, asset_version));
    let admin_api_keys = Arc::new(cfg.auth.admin_api_keys.clone());
    let started_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let engine_config = Arc::new(cfg);

    let state = EngineState {
        workflow: workflow_ctx,
        dashboard: dashboard_ctx,
        auth: auth_ctx.clone(),
        #[cfg(feature = "vault")]
        vault: vault_ctx,
        #[cfg(feature = "mail")]
        mail: mail_ctx,
        admin_api_keys,
        modules: Arc::new(modules.clone()),
        instance_id,
        engine_version: env!("CARGO_PKG_VERSION"),
        started_at,
        engine_config,
    };

    let router = crate::server::build_app(state);

    Ok(EmbeddedEngine {
        router,
        pool,
        instance_id,
        modules,
        engine_version: env!("CARGO_PKG_VERSION"),
        auth_ctx,
        event_bus: Arc::clone(&bus),
    })
}

/// Run engine + per-module schema migrations against the configured
/// backend. No runtime state is built, no background tasks are
/// spawned. Idempotent — calling on an up-to-date schema is a no-op.
///
/// Used by parent binaries that want a `migrate` subcommand without
/// booting workflow scheduler / vault unseal / etc. Equivalent to
/// `EngineBoot::run(cfg).await?;` with a more discoverable name.
pub async fn migrate(cfg: &EngineConfig) -> anyhow::Result<()> {
    let _boot = EngineBoot::run(cfg).await?;
    Ok(())
}
