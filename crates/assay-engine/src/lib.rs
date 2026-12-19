//! `assay-engine` — one static binary that replaces a Temporal +
//! Kratos + Hydra + Keto stack.
//!
//! `v0.2.0` is the umbrella release that turns the engine into a full
//! IdP + workflow runtime: the previously-empty [`auth`] feature now
//! pulls [`assay_auth`] in, mounting OIDC client + provider, passkey,
//! Argon2 password, JWT + JWKS rotation, biscuit capability tokens,
//! Zanzibar ReBAC, session + admin endpoints under `/auth`. The
//! dashboard panes that consume those routes (Users, Sessions, OIDC
//! clients, Upstream providers, Zanzibar, JWKS, Biscuit, Audit) light up
//! when the auth module is enabled in `engine.modules`.
//!
//! Composition is via [`axum::extract::FromRef`] over [`EngineState<S>`]
//! — workflow / auth / dashboard each contribute their own `Ctx` and
//! the parent state derives every sub-state extractor automatically. A
//! no-auth build (`--no-default-features --features
//! "backend-postgres,backend-sqlite"`) compiles identically to the
//! pre-v0.2.0 engine; an auth build composes the auth ctx if and only if
//! `engine.modules` shows `auth` enabled at boot.
//!
//! ## Module enablement model
//!
//! Three layers compose:
//!
//! 1. **Compile features (Cargo)** — decide whether the module's code
//!    is *linked* into the binary. `assay-engine`'s default compiles
//!    workflow + dashboard; opt into `auth` for the IdP.
//! 2. **`engine.modules` row (DB)** — decides whether the module is
//!    *active* at runtime. `name`, `enabled`, `version`, `config`. The
//!    boot path runs the module's migrations + mounts its routes + lets
//!    the dashboard render its panes only when `enabled = TRUE`.
//! 3. **`engine.toml` config** — decides how the active module is
//!    *configured* (issuer URL, session TTL, OIDC provider toggle,
//!    admin api-keys, …).
//!
//! See plan 12 § Architecture principle 1 (composition) and § principle
//! 8 (runtime/engine split). Migration notes for v0.1.x → v0.2.0 live
//! in `docs/migration-to-0.2.0.md`.

use std::sync::Arc;

pub mod config;
pub mod embedded;
pub mod engine_api;
pub mod files_config;
pub mod init;
pub mod login_config;
#[cfg(all(feature = "backend-postgres", feature = "backend-sqlite"))]
pub mod migrate;
pub mod server;
pub mod state;

pub use assay_auth as auth;
pub use assay_dashboard as dashboard;
pub use assay_domain as core;
pub use assay_workflow as workflow;

pub use config::{
    AuthConfig, AuthOidcMcpConfig, AuthOidcProviderConfig, AuthPasskeyConfig, AuthRecoveryConfig,
    AuthSessionConfig, AuthSmtpConfig, BackendConfig, DashboardConfig, EngineConfig, ServerConfig,
};
pub use state::{AdminApiKeys, EngineState};

/// Top-level entrypoint for the standalone `assay-engine` binary.
/// Picks the backend from config, composes engine via
/// [`embedded::build`], and serves forever on `cfg.server.bind_addr`.
///
/// For embedded use (composing engine into a parent binary's
/// router), call [`embedded::build`] directly.
pub async fn run(cfg: EngineConfig) -> anyhow::Result<()> {
    let bind_addr = cfg.server.bind_addr.clone();
    let engine = embedded::build(cfg).await?;
    server::bind_and_serve(&bind_addr, engine.router).await
}

/// What an operator account purge touches: the tenants the account owns
/// and the active agents in them.
#[cfg(all(feature = "auth-zanzibar", feature = "auth-oidc-provider"))]
pub struct PurgePlan {
    pub user_id: String,
    pub tenants: Vec<assay_auth::console::routes::deletion::account::TenantImpact>,
    pub in_progress: Vec<String>,
}

/// Operator purge of one account by email, bypassing the restore window.
/// Without `apply`, only reports what would go. `None` when no account
/// holds the email.
#[cfg(all(feature = "auth-zanzibar", feature = "auth-oidc-provider"))]
pub async fn purge_account_by_email(
    cfg: &EngineConfig,
    email: &str,
    apply: bool,
) -> anyhow::Result<Option<PurgePlan>> {
    use assay_auth::console::routes::deletion::account::{purge_account_now, purge_scope};
    let boot = init::EngineBoot::run(cfg).await?;
    let mail_on = boot.modules().iter().any(|m| m == "mail");
    #[cfg(not(feature = "mail"))]
    anyhow::ensure!(
        !mail_on,
        "the mail module is enabled but this build lacks it; its data would be left behind"
    );
    let ctx = match boot {
        #[cfg(feature = "backend-postgres")]
        init::EngineBoot::Postgres(b) => {
            let ctx = build_auth_ctx_pg(cfg, &b.pool).await?;
            #[cfg(feature = "mail")]
            if mail_on {
                assay_mail::api::delete::register_removal_hook(
                    &ctx,
                    std::sync::Arc::new(assay_mail::store::PostgresMailStore::new(b.pool.clone())),
                );
            }
            ctx
        }
        #[cfg(feature = "backend-sqlite")]
        init::EngineBoot::Sqlite(b) => {
            let ctx = build_auth_ctx_sqlite(cfg, &b.pool).await?;
            #[cfg(feature = "mail")]
            if mail_on {
                assay_mail::api::delete::register_removal_hook(
                    &ctx,
                    std::sync::Arc::new(assay_mail::store::SqliteMailStore::new(b.pool.clone())),
                );
            }
            ctx
        }
    };
    let Some(user) = ctx.users.get_user_by_email(email).await? else {
        return Ok(None);
    };
    let scope = purge_scope(&ctx, &user.id).await?;
    if apply {
        purge_account_now(&ctx, &user.id, false).await?;
    }
    Ok(Some(PurgePlan {
        user_id: user.id,
        tenants: scope.tenants,
        in_progress: scope.in_progress,
    }))
}

/// Map `[vault.sealing]` onto the vault crate's own policy type.
///
/// The engine owns the TOML shape; `assay-vault` owns what the shape
/// means. Keeping the translation here is what lets the vault crate stay
/// free of any dependency on engine config.
#[cfg(feature = "vault")]
fn vault_seal_policy(
    cfg: &config::VaultSealingConfig,
) -> anyhow::Result<assay_vault::crypto::SealPolicy> {
    use assay_vault::crypto::SealSource;

    // The named field a source needs, or an error naming what is
    // missing — an operator who picked a source and left its field blank
    // should be told which line to write, not handed a default.
    fn required<'a>(
        value: &'a Option<String>,
        source: &str,
        field: &str,
    ) -> anyhow::Result<&'a str> {
        value.as_deref().filter(|v| !v.is_empty()).ok_or_else(|| {
            anyhow::anyhow!(
                "[vault.sealing] source = \"{source}\" needs `{field}` to be set to a non-empty \
                 value"
            )
        })
    }

    // A field belonging to a source other than the selected one is
    // almost always a `source =` line somebody forgot. Ignoring it would
    // mean an operator who believes they configured a key file boots on
    // the environment variable instead — and, with the escape hatch also
    // set, straight into the plaintext KEK this whole path exists to
    // prevent. Refuse instead.
    for (field, present, owner) in [
        ("path", cfg.path.is_some(), "file"),
        ("value", cfg.value.is_some(), "value"),
        ("passphrase", cfg.passphrase.is_some(), "passphrase"),
        ("salt", cfg.salt.is_some(), "passphrase"),
    ] {
        if present && owner != cfg.source {
            anyhow::bail!(
                "[vault.sealing] sets `{field}`, which only `source = \"{owner}\"` reads, but \
                 source is \"{}\". Set `source` to the one you meant — booting on material you \
                 did not configure is how a vault ends up unsealed.",
                cfg.source
            );
        }
    }

    let source = match cfg.source.as_str() {
        "env" => SealSource::Env {
            var: cfg.var.clone(),
        },
        "file" => SealSource::File {
            path: required(&cfg.path, "file", "path")?.into(),
        },
        "value" => SealSource::Value {
            value: required(&cfg.value, "value", "value")?.to_string().into(),
        },
        "passphrase" => SealSource::Passphrase {
            passphrase: required(&cfg.passphrase, "passphrase", "passphrase")?
                .to_string()
                .into(),
            salt: required(&cfg.salt, "passphrase", "salt")?.to_string(),
        },
        other => anyhow::bail!(
            "[vault.sealing] source = \"{other}\" is not a source the engine knows; \
             use \"env\", \"file\", \"value\" or \"passphrase\""
        ),
    };

    Ok(assay_vault::crypto::SealPolicy {
        source: Some(source),
        allow_plaintext_kek: cfg.allow_plaintext_kek,
        allow_plaintext_migration: cfg.allow_plaintext_migration,
    })
}

/// What `/vault/sys/seal-status` reports for this boot. `Unseal` is
/// `#[non_exhaustive]`, so this asks the vault crate's own predicate
/// rather than matching the variants from outside it.
#[cfg(feature = "vault")]
fn seal_method(unseal: &assay_vault::crypto::Unseal) -> assay_vault::crypto::SealingMethod {
    if unseal.is_sealed() {
        assay_vault::crypto::SealingMethod::EnvKey
    } else {
        assay_vault::crypto::SealingMethod::Plaintext
    }
}

#[cfg(all(feature = "vault", feature = "backend-postgres"))]
struct PgAuditSink(assay_domain::engine::PgEngineSchema);

#[cfg(all(feature = "vault", feature = "backend-postgres"))]
#[async_trait::async_trait]
impl assay_vault::audit::Sink for PgAuditSink {
    fn name(&self) -> &str {
        "engine-audit"
    }
    fn filter(&self) -> &str {
        "vault.*"
    }
    async fn forward(
        &self,
        event: &assay_vault::audit::AuditEvent,
    ) -> assay_vault::error::Result<()> {
        let details = serde_json::json!({
            "fields": serde_json::to_value(&event.fields).unwrap_or(serde_json::Value::Null),
            "at": event.at,
        });
        self.0
            .audit(event.actor.as_deref(), &event.event, &details)
            .await
            .map_err(assay_vault::error::VaultError::Backend)
    }
}

#[cfg(all(feature = "vault", feature = "backend-sqlite"))]
struct SqliteAuditSink(assay_domain::engine::SqliteEngineSchema);

#[cfg(all(feature = "vault", feature = "backend-sqlite"))]
#[async_trait::async_trait]
impl assay_vault::audit::Sink for SqliteAuditSink {
    fn name(&self) -> &str {
        "engine-audit"
    }
    fn filter(&self) -> &str {
        "vault.*"
    }
    async fn forward(
        &self,
        event: &assay_vault::audit::AuditEvent,
    ) -> assay_vault::error::Result<()> {
        let details = serde_json::json!({
            "fields": serde_json::to_value(&event.fields).unwrap_or(serde_json::Value::Null),
            "at": event.at,
        });
        self.0
            .audit(event.actor.as_deref(), &event.event, &details)
            .await
            .map_err(assay_vault::error::VaultError::Backend)
    }
}

/// Build the vault context iff the runtime `engine.modules.vault.enabled`
/// row is TRUE. Loads the master KEK from `vault.kek_metadata` (or seeds
/// a fresh one on first boot) and composes the per-feature stores
/// against the same pool the rest of the engine uses.
#[cfg(all(feature = "vault", feature = "backend-postgres"))]
async fn build_vault_ctx_pg(
    sealing: &config::VaultSealingConfig,
    modules: &[String],
    pool: &sqlx::PgPool,
) -> anyhow::Result<Option<assay_vault::VaultCtx>> {
    if !modules.iter().any(|m| m == "vault") {
        return Ok(None);
    }
    // Resolved before the pool is touched: a deployment with no unseal
    // material should fail on its configuration, not halfway through
    // seeding a store.
    let unseal = vault_seal_policy(sealing)?.resolve()?;
    let kek = assay_vault::crypto::kek_store::load_or_init_postgres_sealed(pool, &unseal)
        .await
        .map_err(|e| anyhow::anyhow!("vault KEK bootstrap (pg): {e:#}"))?;
    // The `vault` umbrella feature on assay-vault implies vault-kv +
    // vault-transit, so the with_* methods are unconditionally
    // available here.
    let mut ctx = assay_vault::VaultCtx::new()
        .with_kek_method(kek, seal_method(&unseal))
        .with_audit_sinks(vec![std::sync::Arc::new(PgAuditSink(
            assay_domain::engine::PgEngineSchema::new(pool.clone()),
        ))])
        .with_kv(assay_vault::store::postgres::PgKvStore::new(pool.clone()))
        .with_byok(assay_vault::store::postgres::PgKvStore::new(pool.clone()))
        .with_transit(assay_vault::store::postgres::PgTransitStore::new(
            pool.clone(),
        ));
    #[cfg(feature = "vault-sealing-shamir")]
    {
        ctx = ctx.with_seal_store(assay_vault::store::postgres::PgSealStore::new(pool.clone()));
    }
    #[cfg(feature = "vault-collections")]
    {
        ctx = ctx
            .with_personal_vaults(assay_vault::store::postgres::PgPersonalVaultStore::new(
                pool.clone(),
            ))
            .with_collections(assay_vault::store::postgres::PgCollectionStore::new(
                pool.clone(),
            ))
            .with_items(assay_vault::store::postgres::PgItemStore::new(pool.clone()))
            .with_folders(assay_vault::store::postgres::PgFolderStore::new(
                pool.clone(),
            ));
    }
    #[cfg(feature = "vault-share")]
    {
        let kp = assay_vault::store::postgres::load_or_init_biscuit_root_postgres(pool)
            .await
            .map_err(|e| anyhow::anyhow!("vault biscuit root bootstrap (pg): {e}"))?;
        let revs = std::sync::Arc::new(assay_vault::store::postgres::PgRevocationStore::new(
            pool.clone(),
        ));
        let svc = assay_vault::share::ShareService::new(kp, revs);
        ctx = ctx.with_share(svc);
    }
    #[cfg(feature = "vault-dynamic-postgres")]
    {
        let leases = std::sync::Arc::new(assay_vault::store::postgres::PgLeaseStore::new(
            pool.clone(),
        ));
        let registry = assay_vault::dynamic::DynamicCredsRegistry::new();
        // Phase 5 default-config: registry is empty until an operator
        // configures providers via /dynamic/* admin routes (or in
        // future, engine.toml). The dispatcher returns NotFound for
        // unknown providers, which surfaces as 404 to the caller.
        let svc = assay_vault::dynamic::DynamicCredsService::new(registry, leases);
        ctx = ctx.with_dynamic(svc);
    }
    Ok(Some(ctx))
}

/// SQLite mirror of [`build_vault_ctx_pg`].
#[cfg(all(feature = "vault", feature = "backend-sqlite"))]
async fn build_vault_ctx_sqlite(
    sealing: &config::VaultSealingConfig,
    modules: &[String],
    pool: &sqlx::SqlitePool,
) -> anyhow::Result<Option<assay_vault::VaultCtx>> {
    if !modules.iter().any(|m| m == "vault") {
        return Ok(None);
    }
    let unseal = vault_seal_policy(sealing)?.resolve()?;
    let kek = assay_vault::crypto::kek_store::load_or_init_sqlite_sealed(pool, &unseal)
        .await
        .map_err(|e| anyhow::anyhow!("vault KEK bootstrap (sqlite): {e:#}"))?;
    let mut ctx = assay_vault::VaultCtx::new()
        .with_kek_method(kek, seal_method(&unseal))
        .with_audit_sinks(vec![std::sync::Arc::new(SqliteAuditSink(
            assay_domain::engine::SqliteEngineSchema::new(pool.clone()),
        ))])
        .with_kv(assay_vault::store::sqlite::SqliteKvStore::new(pool.clone()))
        .with_byok(assay_vault::store::sqlite::SqliteKvStore::new(pool.clone()))
        .with_transit(assay_vault::store::sqlite::SqliteTransitStore::new(
            pool.clone(),
        ));
    #[cfg(feature = "vault-sealing-shamir")]
    {
        ctx = ctx.with_seal_store(assay_vault::store::sqlite::SqliteSealStore::new(
            pool.clone(),
        ));
    }
    #[cfg(feature = "vault-collections")]
    {
        ctx = ctx
            .with_personal_vaults(assay_vault::store::sqlite::SqlitePersonalVaultStore::new(
                pool.clone(),
            ))
            .with_collections(assay_vault::store::sqlite::SqliteCollectionStore::new(
                pool.clone(),
            ))
            .with_items(assay_vault::store::sqlite::SqliteItemStore::new(
                pool.clone(),
            ))
            .with_folders(assay_vault::store::sqlite::SqliteFolderStore::new(
                pool.clone(),
            ));
    }
    #[cfg(feature = "vault-share")]
    {
        let kp = assay_vault::store::sqlite::load_or_init_biscuit_root_sqlite(pool)
            .await
            .map_err(|e| anyhow::anyhow!("vault biscuit root bootstrap (sqlite): {e}"))?;
        let revs = std::sync::Arc::new(assay_vault::store::sqlite::SqliteRevocationStore::new(
            pool.clone(),
        ));
        let svc = assay_vault::share::ShareService::new(kp, revs);
        ctx = ctx.with_share(svc);
    }
    #[cfg(feature = "vault-dynamic-postgres")]
    {
        let leases = std::sync::Arc::new(assay_vault::store::sqlite::SqliteLeaseStore::new(
            pool.clone(),
        ));
        let registry = assay_vault::dynamic::DynamicCredsRegistry::new();
        let svc = assay_vault::dynamic::DynamicCredsService::new(registry, leases);
        ctx = ctx.with_dynamic(svc);
    }
    Ok(Some(ctx))
}

#[cfg(all(feature = "auth-zanzibar", feature = "auth-oidc-provider"))]
async fn ensure_agentid_namespaces(
    zanzibar: &dyn assay_auth::zanzibar::ZanzibarStore,
) -> anyhow::Result<()> {
    let defined = assay_auth::console::routes::namespaces::ensure_namespaces(zanzibar)
        .await
        .map_err(|e| anyhow::anyhow!("agentid zanzibar namespaces: {e}"))?;
    if !defined.is_empty() {
        tracing::info!(?defined, "defined missing NeutronID zanzibar namespaces");
    }
    Ok(())
}

#[cfg(all(feature = "auth-zanzibar", not(feature = "auth-oidc-provider")))]
async fn ensure_agentid_namespaces(
    _: &dyn assay_auth::zanzibar::ZanzibarStore,
) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(feature = "backend-postgres")]
async fn build_auth_ctx_pg(
    cfg: &EngineConfig,
    pool: &sqlx::PgPool,
) -> anyhow::Result<assay_auth::AuthCtx> {
    use assay_auth::store::{PostgresSessionStore, PostgresUserStore};
    let users = PostgresUserStore::new(pool.clone()).into_dyn();
    let sessions = PostgresSessionStore::new(pool.clone()).into_dyn();
    cfg.auth.login.validate()?;
    #[cfg(feature = "auth-oidc-provider")]
    if cfg.auth.oidc_provider.enabled {
        validate_oidc_mount(cfg)?;
    }
    let mut ctx = assay_auth::AuthCtx::new(users.clone(), sessions).with_login_guard(
        cfg.auth.login.to_guard(
            cfg.auth
                .oidc_provider
                .mcp
                .as_ref()
                .and_then(|m| m.client_ip_header.as_deref()),
        ),
    );
    ctx = ctx.with_agent_identity(std::sync::Arc::new(
        assay_auth::store::PostgresAgentIdentityStore::new(pool.clone()),
    ));
    ctx = ctx.with_console(assay_auth::console::PostgresConsoleStore::new(pool.clone()).into_dyn());

    #[cfg(feature = "auth-recovery")]
    {
        ctx.notifier = notifier(cfg)?;
    }
    ctx.outbound = outbound(cfg)?;
    #[cfg(feature = "auth-recovery")]
    if let Some(options) = recovery_options(cfg)? {
        let store = Arc::new(assay_auth::recovery::PostgresRecoveryStore::new(
            pool.clone(),
        ));
        let mailer = Arc::new(assay_auth::recovery::SmtpRecoveryMailer::new(options.smtp)?);
        ctx = ctx.with_recovery(assay_auth::recovery::PasswordRecovery::new(
            store,
            mailer,
            options.recovery_url,
            options.token_ttl,
            options.request_cooldown,
        ));
    }

    ctx = with_signup(ctx, cfg)?;

    let biscuit = assay_auth::biscuit::load_or_init_postgres(pool)
        .await
        .map_err(|e| anyhow::anyhow!("biscuit root key (pg): {e}"))?;
    ctx = ctx.with_biscuit(biscuit);

    #[cfg(feature = "auth-jwt")]
    {
        let issuer = effective_issuer(cfg);
        let audience = jwt_audience(cfg);
        let jwt = assay_auth::jwt::JwtConfig::new(issuer.clone(), audience);
        if let Err(e) = jwt.load_from_postgres(pool).await {
            tracing::warn!(?e, "no JWKS rows yet; rotating to seed first key");
            jwt.rotate_postgres(pool)
                .await
                .map_err(|e| anyhow::anyhow!("seed JWKS (pg): {e}"))?;
        }
        if jwt.active_kid().is_none() {
            jwt.rotate_postgres(pool)
                .await
                .map_err(|e| anyhow::anyhow!("seed JWKS (pg): {e}"))?;
        }
        ctx = ctx.with_jwt(jwt);

        ctx = ctx.with_external_issuers(discover_external_issuers(cfg).await?);
    }

    #[cfg(feature = "auth-oidc")]
    {
        ctx = ctx.with_oidc(assay_auth::oidc::OidcRegistry::new());
    }

    #[cfg(feature = "auth-passkey")]
    if let Some(passkey_mgr) = build_passkey_manager(
        cfg,
        users.clone(),
        assay_auth::passkey::ceremony::PostgresCeremonyStore::new(pool.clone()).into_dyn(),
    ) {
        ctx = ctx.with_passkeys(passkey_mgr);
    }

    #[cfg(feature = "auth-zanzibar")]
    {
        let zanzibar: Arc<dyn assay_auth::zanzibar::ZanzibarStore> = Arc::new(
            assay_auth::zanzibar::PostgresZanzibarStore::new(pool.clone()),
        );
        ensure_agentid_namespaces(zanzibar.as_ref()).await?;
        ctx = ctx.with_zanzibar(zanzibar);
    }

    #[cfg(feature = "auth-oidc-provider")]
    if cfg.auth.oidc_provider.enabled {
        let issuer = oidc_issuer(cfg);
        let public_url = oidc_public_url(cfg)?;
        let provider = assay_auth::oidc_provider::OidcProviderConfig::new(
            issuer,
            public_url,
            assay_auth::oidc_provider::PostgresOidcClientStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::PostgresOidcUpstreamStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::PostgresOidcCodeStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::PostgresOidcRefreshStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::PostgresOidcSessionStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::PostgresOidcConsentStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::PostgresOidcUpstreamStateStore::new(pool.clone()).into_dyn(),
        )
        .with_jwks_source(assay_auth::oidc_provider::JwksSource::Postgres(
            pool.clone(),
        ))
        .with_auto_provision(cfg.auth.oidc_provider.auto_provision)
        .with_upstream_signup_invite_required(
            cfg.auth.oidc_provider.upstream_signup_invite_required,
        )
        .with_allowed_return_origins(cfg.auth.oidc_provider.allowed_return_origins.clone());
        if let Some(m) = &cfg.auth.oidc_provider.mcp {
            m.validate(&jwt_audience(cfg))?;
        }
        let provider = match &cfg.auth.oidc_provider.mcp {
            Some(m) => provider.with_mcp(assay_auth::oidc_provider::mcp::McpProvider::new(
                m.to_provider_config(),
                assay_auth::oidc_provider::mcp::PostgresMcpStore::new(pool.clone()).into_dyn(),
            )),
            None => provider,
        };
        if provider.mcp.is_some() {
            spawn_mcp_sweep(provider.clone());
        }
        ctx = ctx.with_oidc_provider(provider);

        if let (Some(registry), Some(provider)) = (&ctx.oidc, &ctx.oidc_provider) {
            match provider.upstream.list().await {
                Ok(rows) => {
                    for row in rows {
                        assay_auth::oidc_provider::sync_upstream_to_registry(
                            registry,
                            &row,
                            &provider.public_url,
                        )
                        .await;
                    }
                }
                Err(e) => {
                    tracing::warn!("failed to list upstream providers at boot: {e}");
                }
            }
        }
    }

    migrate_human_subjects(&ctx).await?;
    spawn_tenant_purge(ctx.clone());
    Ok(ctx)
}

#[cfg(feature = "backend-sqlite")]
async fn build_auth_ctx_sqlite(
    cfg: &EngineConfig,
    pool: &sqlx::SqlitePool,
) -> anyhow::Result<assay_auth::AuthCtx> {
    use assay_auth::store::{SqliteSessionStore, SqliteUserStore};
    let users = SqliteUserStore::new(pool.clone()).into_dyn();
    let sessions = SqliteSessionStore::new(pool.clone()).into_dyn();
    cfg.auth.login.validate()?;
    #[cfg(feature = "auth-oidc-provider")]
    if cfg.auth.oidc_provider.enabled {
        validate_oidc_mount(cfg)?;
    }
    let mut ctx = assay_auth::AuthCtx::new(users.clone(), sessions).with_login_guard(
        cfg.auth.login.to_guard(
            cfg.auth
                .oidc_provider
                .mcp
                .as_ref()
                .and_then(|m| m.client_ip_header.as_deref()),
        ),
    );
    ctx = ctx.with_agent_identity(std::sync::Arc::new(
        assay_auth::store::SqliteAgentIdentityStore::new(pool.clone()),
    ));
    ctx = ctx.with_console(assay_auth::console::SqliteConsoleStore::new(pool.clone()).into_dyn());

    #[cfg(feature = "auth-recovery")]
    {
        ctx.notifier = notifier(cfg)?;
    }
    ctx.outbound = outbound(cfg)?;
    #[cfg(feature = "auth-recovery")]
    if let Some(options) = recovery_options(cfg)? {
        let store = Arc::new(assay_auth::recovery::SqliteRecoveryStore::new(pool.clone()));
        let mailer = Arc::new(assay_auth::recovery::SmtpRecoveryMailer::new(options.smtp)?);
        ctx = ctx.with_recovery(assay_auth::recovery::PasswordRecovery::new(
            store,
            mailer,
            options.recovery_url,
            options.token_ttl,
            options.request_cooldown,
        ));
    }

    ctx = with_signup(ctx, cfg)?;

    let biscuit = assay_auth::biscuit::load_or_init_sqlite(pool)
        .await
        .map_err(|e| anyhow::anyhow!("biscuit root key (sqlite): {e}"))?;
    ctx = ctx.with_biscuit(biscuit);

    #[cfg(feature = "auth-jwt")]
    {
        let issuer = effective_issuer(cfg);
        let audience = jwt_audience(cfg);
        let jwt = assay_auth::jwt::JwtConfig::new(issuer.clone(), audience);
        if let Err(e) = jwt.load_from_sqlite(pool).await {
            tracing::warn!(?e, "no JWKS rows yet; rotating to seed first key");
            jwt.rotate_sqlite(pool)
                .await
                .map_err(|e| anyhow::anyhow!("seed JWKS (sqlite): {e}"))?;
        }
        if jwt.active_kid().is_none() {
            jwt.rotate_sqlite(pool)
                .await
                .map_err(|e| anyhow::anyhow!("seed JWKS (sqlite): {e}"))?;
        }
        ctx = ctx.with_jwt(jwt);

        ctx = ctx.with_external_issuers(discover_external_issuers(cfg).await?);
    }

    #[cfg(feature = "auth-oidc")]
    {
        ctx = ctx.with_oidc(assay_auth::oidc::OidcRegistry::new());
    }

    #[cfg(feature = "auth-passkey")]
    if let Some(passkey_mgr) = build_passkey_manager(
        cfg,
        users.clone(),
        assay_auth::passkey::ceremony::SqliteCeremonyStore::new(pool.clone()).into_dyn(),
    ) {
        ctx = ctx.with_passkeys(passkey_mgr);
    }

    #[cfg(feature = "auth-zanzibar")]
    {
        let zanzibar: Arc<dyn assay_auth::zanzibar::ZanzibarStore> =
            Arc::new(assay_auth::zanzibar::SqliteZanzibarStore::new(pool.clone()));
        ensure_agentid_namespaces(zanzibar.as_ref()).await?;
        ctx = ctx.with_zanzibar(zanzibar);
    }

    #[cfg(feature = "auth-oidc-provider")]
    if cfg.auth.oidc_provider.enabled {
        let issuer = oidc_issuer(cfg);
        let public_url = oidc_public_url(cfg)?;
        let provider = assay_auth::oidc_provider::OidcProviderConfig::new(
            issuer,
            public_url,
            assay_auth::oidc_provider::SqliteOidcClientStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::SqliteOidcUpstreamStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::SqliteOidcCodeStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::SqliteOidcRefreshStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::SqliteOidcSessionStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::SqliteOidcConsentStore::new(pool.clone()).into_dyn(),
            assay_auth::oidc_provider::SqliteOidcUpstreamStateStore::new(pool.clone()).into_dyn(),
        )
        .with_jwks_source(assay_auth::oidc_provider::JwksSource::Sqlite(pool.clone()))
        .with_auto_provision(cfg.auth.oidc_provider.auto_provision)
        .with_upstream_signup_invite_required(
            cfg.auth.oidc_provider.upstream_signup_invite_required,
        )
        .with_allowed_return_origins(cfg.auth.oidc_provider.allowed_return_origins.clone());
        if let Some(m) = &cfg.auth.oidc_provider.mcp {
            m.validate(&jwt_audience(cfg))?;
        }
        let provider = match &cfg.auth.oidc_provider.mcp {
            Some(m) => provider.with_mcp(assay_auth::oidc_provider::mcp::McpProvider::new(
                m.to_provider_config(),
                assay_auth::oidc_provider::mcp::SqliteMcpStore::new(pool.clone()).into_dyn(),
            )),
            None => provider,
        };
        if provider.mcp.is_some() {
            spawn_mcp_sweep(provider.clone());
        }
        ctx = ctx.with_oidc_provider(provider);

        if let (Some(registry), Some(provider)) = (&ctx.oidc, &ctx.oidc_provider) {
            match provider.upstream.list().await {
                Ok(rows) => {
                    for row in rows {
                        assay_auth::oidc_provider::sync_upstream_to_registry(
                            registry,
                            &row,
                            &provider.public_url,
                        )
                        .await;
                    }
                }
                Err(e) => {
                    tracing::warn!("failed to list upstream providers at boot: {e}");
                }
            }
        }
    }

    migrate_human_subjects(&ctx).await?;
    spawn_tenant_purge(ctx.clone());
    Ok(ctx)
}

/// Discover each configured external OIDC issuer once at boot and
/// hand back ready-to-use verifiers. Each verifier owns a background
/// task that refreshes its JWKS on the configured interval.
///
/// Errors here are fatal — if Hydra (or whichever IdP) is unreachable
/// at boot the engine shouldn't pretend it can validate tokens. The
/// alternative (silently degrading to "no external issuer trusted")
/// would surface as 401s and look like a session bug.
#[cfg(feature = "auth-jwt")]
async fn discover_external_issuers(
    cfg: &EngineConfig,
) -> anyhow::Result<Vec<assay_auth::external_jwt::ExternalJwtIssuer>> {
    let entries = cfg.auth.external_issuers();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let verifier = assay_auth::external_jwt::ExternalJwtIssuer::discover(
            entry.issuer_url.clone(),
            entry.audience.clone(),
            entry.jwks_refresh_secs,
        )
        .await
        .map_err(|e| anyhow::anyhow!("discover external issuer `{}`: {e}", entry.issuer_url))?;
        tracing::info!(
            target: "assay-engine",
            issuer = %entry.issuer_url,
            audience = ?entry.audience,
            "trusted external OIDC issuer for JWT pass-through"
        );
        out.push(verifier);
    }
    Ok(out)
}

/// Issuer for JWTs minted via the `auth-jwt` module. Defaults to
/// `<auth.public_url>/auth` when unset, matching where the auth
/// router is mounted.
#[cfg(feature = "auth-zanzibar")]
async fn migrate_human_subjects(ctx: &assay_auth::AuthCtx) -> anyhow::Result<()> {
    let n = assay_auth::principal::migrate_human_subjects(ctx)
        .await
        .map_err(|e| anyhow::anyhow!("rewrite human DID tuples: {e}"))?;
    tracing::info!(
        rewritten = n,
        "zanzibar tuples naming a human by DID rewritten to user subjects"
    );
    Ok(())
}

#[cfg(not(feature = "auth-zanzibar"))]
async fn migrate_human_subjects(_: &assay_auth::AuthCtx) -> anyhow::Result<()> {
    Ok(())
}

/// Tenants past their deletion grace period are purged on a timer.
#[cfg(all(feature = "auth-zanzibar", feature = "auth-oidc-provider"))]
fn spawn_tenant_purge(ctx: assay_auth::AuthCtx) {
    let sweep_ctx = ctx.clone();
    assay_domain::supervise::spawn_supervised("tenant-purge", move || {
        let ctx = ctx.clone();
        async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
            loop {
                tick.tick().await;
                match assay_auth::console::routes::tenant::danger::purge_due(&ctx).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(purged = n, "purged deleted tenants"),
                    Err(e) => tracing::warn!(error = %e, "tenant purge"),
                }
                match assay_auth::console::routes::deletion::account::purge_due(&ctx).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(purged = n, "purged deleted accounts"),
                    Err(e) => tracing::warn!(error = %e, "account purge"),
                }
                match assay_auth::console::routes::deletion::agent::retry_cleanup(&ctx).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(cleaned = n, "cleaned up removed agents' data"),
                    Err(e) => tracing::warn!(error = %e, "removed agent cleanup"),
                }
            }
        }
    });
    assay_domain::supervise::spawn_supervised("grant-sweep", move || {
        let ctx = sweep_ctx.clone();
        async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            let mut rounds: u64 = 0;
            loop {
                tick.tick().await;
                rounds += 1;
                if let Err(e) = assay_auth::console::routes::grant_flows::sweep_expired(&ctx).await
                {
                    tracing::warn!(error = %e, "expired grant sweep");
                }
                if let Err(e) = assay_auth::console::governance::sink::sink_pass(&ctx).await {
                    tracing::warn!(error = %e, "audit sink");
                }
                if rounds % 60 == 1
                    && let Err(e) =
                        assay_auth::console::governance::retention::retention_pass(&ctx).await
                {
                    tracing::warn!(error = %e, "audit retention");
                }
            }
        }
    });
}

#[cfg(not(all(feature = "auth-zanzibar", feature = "auth-oidc-provider")))]
fn spawn_tenant_purge(_: assay_auth::AuthCtx) {}

/// Expired dynamic registrations and device codes are deleted here, not only
/// on `/register`, so they cannot pile up when registration is off.
#[cfg(feature = "auth-oidc-provider")]
fn spawn_mcp_sweep(provider: assay_auth::oidc_provider::OidcProviderConfig) {
    assay_domain::supervise::spawn_supervised("mcp-registration-sweep", move || {
        let provider = provider.clone();
        async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(600));
            loop {
                tick.tick().await;
                if let Err(e) = assay_auth::oidc_provider::mcp::sweep_expired(
                    &provider,
                    assay_auth::oidc_provider::mcp::registration::SWEEP_BATCH,
                )
                .await
                {
                    tracing::warn!(error = %e, "mcp registration sweep");
                }
            }
        }
    });
}

/// Audience the engine's own JWT check enforces: configured, else the issuer.
fn jwt_audience(cfg: &EngineConfig) -> Vec<String> {
    if cfg.auth.audience.is_empty() {
        vec![effective_issuer(cfg)]
    } else {
        cfg.auth.audience.clone()
    }
}

/// The mount must be plain path characters, and the issuer the OIDC
/// provider advertises must sit exactly at that mount, or discovery would
/// point at routes that do not exist.
fn validate_oidc_mount(cfg: &EngineConfig) -> anyhow::Result<()> {
    if let Some(m) = cfg.auth.oidc_mount.as_deref() {
        let plain = m
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-'));
        let trimmed = m.trim_matches('/');
        if !plain || (!trimmed.is_empty() && trimmed.split('/').any(str::is_empty)) {
            anyhow::bail!("auth.oidc_mount {m:?} may hold only letters, digits, '_', '-' and '/'");
        }
    }
    let issuer = oidc_issuer(cfg);
    let path = url::Url::parse(&issuer)
        .map_err(|e| anyhow::anyhow!("oidc issuer {issuer:?}: {e}"))?
        .path()
        .trim_end_matches('/')
        .to_string();
    if path != cfg.auth.oidc_mount() {
        anyhow::bail!(
            "oidc issuer {issuer:?} has path {path:?} but auth.oidc_mount serves the spec \
             endpoints at {:?}; set auth.oidc_mount to match or drop the explicit issuer",
            cfg.auth.oidc_mount()
        );
    }
    Ok(())
}

fn effective_issuer(cfg: &EngineConfig) -> String {
    if let Some(issuer) = &cfg.auth.issuer {
        return issuer.clone();
    }
    let base = auth_public_url(cfg).trim_end_matches('/');
    format!("{base}{}", cfg.auth.oidc_mount())
}

fn auth_public_url(cfg: &EngineConfig) -> &str {
    cfg.auth
        .public_url
        .as_deref()
        .unwrap_or(&cfg.server.public_url)
}

/// Issuer the OIDC provider advertises in its discovery doc + the `iss`
/// claim of every issued id_token. Defaults to the parent
/// [`effective_issuer`] when no override is set.
fn oidc_issuer(cfg: &EngineConfig) -> String {
    cfg.auth
        .oidc_provider
        .issuer_override
        .clone()
        .unwrap_or_else(|| effective_issuer(cfg))
}

/// Parse the canonical auth origin as a `url::Url`. Used by passkey RP setup
/// (which wants the bare origin) — not by the OIDC provider, which
/// needs the issuer URL (with `/auth`); see [`oidc_public_url`].
fn parse_auth_public_url(cfg: &EngineConfig) -> anyhow::Result<url::Url> {
    let public_url = auth_public_url(cfg);
    url::Url::parse(public_url).map_err(|e| anyhow::anyhow!("auth.public_url {public_url:?}: {e}"))
}

fn with_signup(
    ctx: assay_auth::AuthCtx,
    cfg: &EngineConfig,
) -> anyhow::Result<assay_auth::AuthCtx> {
    #[cfg(feature = "auth-recovery")]
    let mailer: Option<Arc<dyn assay_auth::signup::InviteMailer>> = match &cfg.auth.recovery.smtp {
        Some(smtp) => Some(Arc::new(assay_auth::recovery::SmtpRecoveryMailer::new(
            assay_auth::recovery::SmtpRecoverySettings {
                host: smtp.host.clone(),
                port: smtp.port,
                username: smtp.username.clone(),
                password: smtp.password.clone(),
                from: smtp.from.clone(),
                starttls: smtp.starttls,
            },
        )?)),
        None => None,
    };
    #[cfg(not(feature = "auth-recovery"))]
    let mailer = None;
    let url = cfg
        .auth
        .signup
        .url
        .clone()
        .unwrap_or_else(|| "https://neutronid.ai/signup".to_string());
    let services = cfg
        .auth
        .signup
        .services
        .iter()
        .map(|s| assay_auth::signup::SignupService {
            tenant: s.tenant.clone(),
            slug: s.slug.clone(),
        })
        .collect();
    Ok(ctx.with_signup(mailer, url, services))
}

struct RecoveryOptions {
    smtp: assay_auth::recovery::SmtpRecoverySettings,
    recovery_url: url::Url,
    token_ttl: std::time::Duration,
    request_cooldown: std::time::Duration,
}

impl std::fmt::Debug for RecoveryOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RecoveryOptions")
            .field("recovery_url", &self.recovery_url)
            .field("token_ttl", &self.token_ttl)
            .field("request_cooldown", &self.request_cooldown)
            .finish_non_exhaustive()
    }
}

/// Guard and sealing key for the audit export sink: the same delivery key
/// and allow-list as message delivery.
fn outbound(cfg: &EngineConfig) -> anyhow::Result<Option<Arc<assay_auth::outbound::Outbound>>> {
    let m = &cfg.messages;
    let Some(key) = m.delivery_key()? else {
        return Ok(None);
    };
    let mut secrets = assay_auth::outbound::SecretBox::from_encoded(&key)?;
    for previous in m.previous_delivery_keys()? {
        secrets = secrets.with_previous_encoded(&previous)?;
    }
    let guard = assay_auth::outbound::Guard::new(&m.outbound_allow_origins);
    Ok(Some(Arc::new(assay_auth::outbound::Outbound {
        guard,
        secrets,
    })))
}

/// Member notification email shares the recovery relay and sender. It is
/// on whenever `auth.recovery.smtp` is set, with or without recovery.
#[cfg(feature = "auth-recovery")]
fn notifier(
    cfg: &EngineConfig,
) -> anyhow::Result<Option<Arc<dyn assay_auth::console::notify::Notifier>>> {
    let Some(smtp) = cfg.auth.recovery.smtp.as_ref() else {
        return Ok(None);
    };
    let mailer = assay_auth::recovery::SmtpRecoveryMailer::new(smtp_settings(smtp))?;
    Ok(Some(Arc::new(mailer)))
}

#[cfg(feature = "auth-recovery")]
fn smtp_settings(
    smtp: &crate::config::AuthSmtpConfig,
) -> assay_auth::recovery::SmtpRecoverySettings {
    assay_auth::recovery::SmtpRecoverySettings {
        host: smtp.host.clone(),
        port: smtp.port,
        username: smtp.username.clone(),
        password: smtp.password.clone(),
        from: smtp.from.clone(),
        starttls: smtp.starttls,
    }
}

fn recovery_options(cfg: &EngineConfig) -> anyhow::Result<Option<RecoveryOptions>> {
    if !cfg.auth.recovery.enabled {
        return Ok(None);
    }
    let smtp = cfg.auth.recovery.smtp.as_ref().ok_or_else(|| {
        anyhow::anyhow!("auth.recovery.smtp is required when recovery is enabled")
    })?;
    let recovery_url = parse_auth_public_url(cfg)?
        .join("auth/recovery")
        .map_err(|error| anyhow::anyhow!("build auth recovery URL: {error}"))?;
    Ok(Some(RecoveryOptions {
        smtp: smtp_settings(smtp),
        recovery_url,
        token_ttl: std::time::Duration::from_secs(cfg.auth.recovery.token_ttl_seconds),
        request_cooldown: std::time::Duration::from_secs(
            cfg.auth.recovery.request_cooldown_seconds,
        ),
    }))
}

/// Base URL the OIDC provider exposes its endpoints at — same as
/// [`oidc_issuer`] (which already accounts for the `/auth` mount
/// prefix), parsed as a `url::Url`. Passed into `OidcProviderConfig`
/// so `upstream_callback_url(...)` produces an absolute URI that
/// matches the actual handler path.
fn oidc_public_url(cfg: &EngineConfig) -> anyhow::Result<url::Url> {
    let issuer = oidc_issuer(cfg);
    url::Url::parse(&issuer).map_err(|e| anyhow::anyhow!("oidc issuer {issuer:?}: {e}"))
}

/// Build a passkey manager from `auth.passkey` config. Returns `None`
/// when the public_url isn't parseable as a URL with a host (passkeys
/// require an origin) — we log + skip rather than fail boot.
#[cfg(feature = "auth-passkey")]
fn build_passkey_manager(
    cfg: &EngineConfig,
    users: Arc<dyn assay_auth::store::UserStore>,
    ceremonies: Arc<dyn assay_auth::passkey::ceremony::PasskeyCeremonyStore>,
) -> Option<assay_auth::passkey::PasskeyManager> {
    let url = match parse_auth_public_url(cfg) {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(?e, "passkeys disabled — bad public_url");
            return None;
        }
    };
    let host = match url.host_str() {
        Some(h) => h.to_string(),
        None => {
            tracing::warn!("passkeys disabled — public_url has no host");
            return None;
        }
    };
    let pk_cfg = assay_auth::passkey::PasskeyConfig {
        rp_id: cfg.auth.passkey.rp_id.clone().unwrap_or(host),
        rp_name: cfg
            .auth
            .passkey
            .rp_name
            .clone()
            .unwrap_or_else(|| "Assay".to_string()),
        origin: url,
    };
    let extra_origins: Vec<url::Url> = cfg
        .auth
        .passkey
        .allowed_origins
        .iter()
        .filter_map(|o| match url::Url::parse(o) {
            Ok(u) => Some(u),
            Err(e) => {
                tracing::warn!(origin = %o, ?e, "ignoring bad auth.passkey.allowed_origins entry");
                None
            }
        })
        .collect();
    match assay_auth::passkey::PasskeyManager::new_with_origins(
        pk_cfg,
        &extra_origins,
        users,
        ceremonies,
    ) {
        Ok(m) => Some(m),
        Err(e) => {
            tracing::warn!(?e, "passkeys disabled — manager construction failed");
            None
        }
    }
}

#[cfg(test)]
mod public_url_tests {
    use super::*;

    fn config(server_public_url: &str, auth_public_url: Option<&str>) -> EngineConfig {
        let auth_public_url = auth_public_url
            .map(|url| format!("public_url = \"{url}\""))
            .unwrap_or_default();
        toml::from_str(&format!(
            r#"
[server]
bind_addr = "127.0.0.1:3000"
public_url = "{server_public_url}"

[backend]
type = "sqlite"
data_dir = ":memory:"

[auth]
{auth_public_url}
"#
        ))
        .expect("valid engine config")
    }

    #[test]
    fn auth_origin_defaults_to_engine_public_url() {
        let cfg = config("https://engine.example.com", None);

        assert_eq!(effective_issuer(&cfg), "https://engine.example.com/auth");
        assert_eq!(
            parse_auth_public_url(&cfg).unwrap().as_str(),
            "https://engine.example.com/"
        );
    }

    #[test]
    fn auth_origin_override_drives_default_issuer_and_passkey_origin() {
        let cfg = config(
            "https://engine.example.com",
            Some("https://auth.example.com"),
        );

        assert_eq!(effective_issuer(&cfg), "https://auth.example.com/auth");
        assert_eq!(
            parse_auth_public_url(&cfg).unwrap().as_str(),
            "https://auth.example.com/"
        );
    }

    #[test]
    fn oidc_mount_defaults_to_auth_and_empty_serves_the_bare_origin() {
        let mut cfg = config(
            "https://engine.example.com",
            Some("https://auth.example.com"),
        );
        assert_eq!(cfg.auth.oidc_mount(), "/auth");
        assert_eq!(effective_issuer(&cfg), "https://auth.example.com/auth");

        for root in ["", "/"] {
            cfg.auth.oidc_mount = Some(root.to_string());
            assert_eq!(cfg.auth.oidc_mount(), "");
            assert_eq!(effective_issuer(&cfg), "https://auth.example.com");
            assert_eq!(oidc_public_url(&cfg).unwrap().path(), "/");
        }

        cfg.auth.oidc_mount = Some("oidc/".to_string());
        assert_eq!(cfg.auth.oidc_mount(), "/oidc");
        assert_eq!(effective_issuer(&cfg), "https://auth.example.com/oidc");
    }

    #[test]
    fn oidc_mount_and_issuer_must_agree() {
        let mut cfg = config(
            "https://engine.example.com",
            Some("https://auth.example.com"),
        );
        assert!(validate_oidc_mount(&cfg).is_ok());
        cfg.auth.oidc_mount = Some(String::new());
        assert!(validate_oidc_mount(&cfg).is_ok());
        cfg.auth.issuer = Some("https://auth.example.com/auth".to_string());
        assert!(
            validate_oidc_mount(&cfg).is_err(),
            "issuer path /auth, mount root"
        );
        cfg.auth.issuer = None;
        for bad in ["/a b", "/../x", "/a?b", "/a//b", "/é"] {
            cfg.auth.oidc_mount = Some(bad.to_string());
            assert!(validate_oidc_mount(&cfg).is_err(), "{bad}");
        }
    }

    #[test]
    fn explicit_issuer_takes_precedence_over_auth_origin() {
        let mut cfg = config(
            "https://engine.example.com",
            Some("https://auth.example.com"),
        );
        cfg.auth.issuer = Some("https://issuer.example.net/oauth".to_string());

        assert_eq!(effective_issuer(&cfg), "https://issuer.example.net/oauth");
    }

    #[test]
    fn invalid_auth_origin_is_rejected() {
        let cfg = config("https://engine.example.com", Some("not a URL"));

        let error = parse_auth_public_url(&cfg).unwrap_err();
        assert!(error.to_string().contains("auth.public_url"));
    }

    #[test]
    fn enabled_password_recovery_requires_smtp_configuration() {
        let mut cfg = config(
            "https://engine.example.com",
            Some("https://auth.example.com"),
        );
        cfg.auth.recovery.enabled = true;

        let error = recovery_options(&cfg).unwrap_err();
        assert!(error.to_string().contains("auth.recovery.smtp"));
    }

    #[test]
    fn password_recovery_uses_auth_origin_and_configured_limits() {
        let mut cfg = config(
            "https://engine.example.com",
            Some("https://auth.example.com"),
        );
        cfg.auth.recovery.enabled = true;
        cfg.auth.recovery.token_ttl_seconds = 1200;
        cfg.auth.recovery.request_cooldown_seconds = 90;
        cfg.auth.recovery.smtp = Some(crate::config::AuthSmtpConfig {
            host: "smtp.example.com".to_string(),
            port: 587,
            username: "mailer".to_string(),
            password: "secret".to_string(),
            from: "Example Auth <noreply@example.com>".to_string(),
            starttls: true,
        });

        let options = recovery_options(&cfg).unwrap().unwrap();
        assert_eq!(
            options.recovery_url.as_str(),
            "https://auth.example.com/auth/recovery"
        );
        assert_eq!(options.token_ttl, std::time::Duration::from_secs(1200));
        assert_eq!(options.request_cooldown, std::time::Duration::from_secs(90));
    }
}

// `run_with_store` (the previous private composition helper) is gone.
// Its body lives in `embedded::compose` (this module's `embedded` sibling),
// minus the final `server::serve` call. `pub async fn run` above
// composes the engine via `embedded::build` and then binds + serves
// the resulting `axum::Router` via `server::bind_and_serve`.
