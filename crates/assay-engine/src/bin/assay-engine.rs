//! Standalone assay-engine binary.
//!
//! Loads a TOML config, connects to the backend, runs migrations via
//! `{Postgres,Sqlite}Store::new` (which migrate on first connect), and
//! serves the composed router on the configured port.
//!
//! First-time setup is done from the assay-lua client — see
//! `examples/init/init.lua` for the canonical bootstrap script that
//! seeds Zanzibar namespaces, creates the admin user, and writes the
//! operator-grant tuples in one shot using `auth.admin_api_keys` as
//! the break-glass.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "assay-engine", version, about = "Assay workflow + auth engine")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Run the HTTP server from a TOML config file.
    Serve {
        /// Path to the TOML config file.
        #[arg(long, short, env = "ASSAY_ENGINE_CONFIG")]
        config: PathBuf,
    },
    /// Delete one account now: its owned tenants, agents, grants and
    /// sign-in methods, freeing the email for a new sign-up. Without
    /// `--yes`, prints what would go and exits 1.
    PurgeAccount {
        /// Path to the TOML config file.
        #[arg(long, short, env = "ASSAY_ENGINE_CONFIG")]
        config: PathBuf,
        /// Email of the account to delete.
        #[arg(long)]
        email: String,
        /// Delete for real.
        #[arg(long)]
        yes: bool,
    },
    /// Copy a stopped SQLite store into an empty Postgres one.
    #[cfg(all(feature = "backend-postgres", feature = "backend-sqlite"))]
    Migrate {
        /// SQLite data directory, as `sqlite:<dir>` or a bare path.
        #[arg(long)]
        from: String,
        /// Target Postgres URL, holding no engine data. Read it from
        /// DATABASE_URL to keep the password out of the process list.
        #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
        to: String,
        /// Print the plan and row counts; write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Operator actions on the large-file tier of a running engine.
    #[cfg(feature = "mail")]
    Files {
        #[command(subcommand)]
        action: FilesAction,
    },
}

#[cfg(feature = "mail")]
#[derive(clap::Subcommand, Debug)]
enum FilesAction {
    /// Rewrite the DB and bucket deployment markers and close the sweep
    /// breaker. The admin key is read from ASSAY_ENGINE_ADMIN_KEY only.
    RearmSweeps {
        /// Base URL of the running engine.
        #[arg(
            long,
            env = "ASSAY_ENGINE_URL",
            default_value = "http://127.0.0.1:3000"
        )]
        url: String,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    assay_domain::supervise::install_panic_hook();
    let cli = Cli::parse();

    match cli.command {
        Command::Serve { config } => {
            let cfg = match assay_engine::EngineConfig::from_file(&config) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("config error: {e:#}");
                    return ExitCode::from(2);
                }
            };
            init_tracing(&cfg.logging.level, &cfg.logging.format);
            tokio::select! {
                result = assay_engine::run(cfg) => {
                    if let Err(e) = result {
                        eprintln!("engine error: {e:#}");
                        return ExitCode::from(1);
                    }
                    ExitCode::SUCCESS
                }
                signal = shutdown_signal() => {
                    tracing::info!(target: "assay-engine", %signal, "shutting down");
                    ExitCode::SUCCESS
                }
            }
        }
        Command::PurgeAccount { config, email, yes } => purge_account(&config, &email, yes).await,
        #[cfg(all(feature = "backend-postgres", feature = "backend-sqlite"))]
        Command::Migrate { from, to, dry_run } => migrate(&from, &to, dry_run).await,
        #[cfg(feature = "mail")]
        Command::Files {
            action: FilesAction::RearmSweeps { url },
        } => rearm_sweeps(&url).await,
    }
}

async fn purge_account(config: &std::path::Path, email: &str, yes: bool) -> ExitCode {
    let cfg = match assay_engine::EngineConfig::from_file(config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config error: {e:#}");
            return ExitCode::from(2);
        }
    };
    init_tracing(&cfg.logging.level, &cfg.logging.format);
    #[cfg(all(feature = "auth-zanzibar", feature = "auth-oidc-provider"))]
    {
        match assay_engine::purge_account_by_email(&cfg, email, yes).await {
            Ok(None) => {
                eprintln!("no account holds {email}");
                ExitCode::from(1)
            }
            Ok(Some(plan)) => {
                println!(
                    "account {}: {} tenant(s) owned alone",
                    plan.user_id,
                    plan.tenants.len()
                );
                for t in &plan.tenants {
                    println!(
                        "  tenant {}: {} active agent(s), {} other member(s), {} active subscriber(s)",
                        t.tenant_id, t.active_agents, t.other_members, t.active_subscribers
                    );
                }
                for t in &plan.in_progress {
                    println!("  tenant {t}: skipped, a purge is already running on it");
                }
                if yes {
                    println!("purged; {email} can sign up again");
                    ExitCode::SUCCESS
                } else {
                    eprintln!("nothing deleted; rerun with --yes");
                    ExitCode::from(1)
                }
            }
            Err(e) => {
                eprintln!("purge failed: {e:#}");
                ExitCode::from(1)
            }
        }
    }
    #[cfg(not(all(feature = "auth-zanzibar", feature = "auth-oidc-provider")))]
    {
        let _ = (email, yes);
        eprintln!("this build lacks the auth console features");
        ExitCode::from(1)
    }
}

/// SIGTERM or SIGINT, whichever comes first.
///
/// In a container the engine is PID 1, and the kernel delivers no signal to
/// PID 1 that it has not installed a handler for. Without this, the
/// orchestrator's SIGTERM is dropped and every stop waits out the whole
/// grace period for the SIGKILL.
async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => tokio::select! {
                _ = term.recv() => "SIGTERM",
                _ = tokio::signal::ctrl_c() => "SIGINT",
            },
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                "SIGINT"
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "SIGINT"
    }
}

#[cfg(all(feature = "backend-postgres", feature = "backend-sqlite"))]
async fn migrate(from: &str, to: &str, dry_run: bool) -> ExitCode {
    use assay_engine::migrate::{Plan, parse_source, parse_target};

    // The report is the output; sqlx logs every `IF NOT EXISTS` notice
    // the schema bootstrap raises, which is noise around it.
    init_tracing("info,sqlx=warn", "pretty");
    let plan = match (parse_source(from), parse_target(to)) {
        (Ok(source_dir), Ok(target_url)) => Plan {
            source_dir,
            target_url,
            dry_run,
        },
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("migrate: {e:#}");
            return ExitCode::from(2);
        }
    };
    match assay_engine::migrate::run_verified(plan).await {
        Ok(report) => {
            print!("{}", report.render());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("migrate failed: {e:#}");
            ExitCode::from(1)
        }
    }
}

fn init_tracing(level: &str, format: &str) {
    use tracing_subscriber::{EnvFilter, fmt};

    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(level))
        .unwrap_or_else(|_| EnvFilter::new("info"));

    let builder = fmt().with_env_filter(filter);
    match format {
        "json" => builder.json().init(),
        _ => builder.init(),
    }
}

#[cfg(feature = "mail")]
async fn rearm_sweeps(url: &str) -> ExitCode {
    let Ok(key) = std::env::var("ASSAY_ENGINE_ADMIN_KEY") else {
        eprintln!("files rearm-sweeps: set ASSAY_ENGINE_ADMIN_KEY");
        return ExitCode::from(2);
    };
    let endpoint = format!(
        "{}/api/v1/engine/messages/admin/files/rearm-sweeps",
        url.trim_end_matches('/')
    );
    let sent = reqwest::Client::new()
        .post(&endpoint)
        .bearer_auth(key)
        .send()
        .await;
    match sent {
        Ok(r) if r.status().is_success() => {
            println!("sweeps re-armed");
            ExitCode::SUCCESS
        }
        Ok(r) => {
            eprintln!(
                "files rearm-sweeps: {} {}",
                r.status(),
                r.text().await.unwrap_or_default()
            );
            ExitCode::from(1)
        }
        Err(e) => {
            eprintln!("files rearm-sweeps: {e}");
            ExitCode::from(1)
        }
    }
}
