use std::io::Read;
use std::process::ExitCode;

use serde_json::{Value, json};

use assay::agentid::{AgentIdClient, KeyPair, keygen as generate_keypair};

use crate::cli::GlobalOpts;
use crate::cli::output::print_record;

fn client(opts: &GlobalOpts) -> AgentIdClient {
    let mut client = AgentIdClient::new(opts.engine_url.clone());
    if let Some(key) = &opts.api_key {
        client = client.with_bearer(key.clone());
    }
    client
}

fn fail(message: String) -> ExitCode {
    eprintln!("error: {message}");
    ExitCode::FAILURE
}

fn emit(opts: &GlobalOpts, value: &Value) -> ExitCode {
    print_record(opts.output, value);
    ExitCode::SUCCESS
}

async fn emit_result(opts: &GlobalOpts, result: Result<Value, String>) -> ExitCode {
    match result {
        Ok(value) => emit(opts, &value),
        Err(message) => fail(message),
    }
}

fn keypair_json(kp: &KeyPair) -> Value {
    json!({
        "private_key": kp.private_key,
        "public_key": kp.public_key,
    })
}

fn write_keypair(out: &str, kp: &KeyPair) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&keypair_json(kp))
        .map_err(|e| format!("serialising keypair: {e}"))?;
    std::fs::write(out, format!("{text}\n")).map_err(|e| format!("writing keypair to {out}: {e}"))
}

pub fn keygen(out: Option<&str>) -> ExitCode {
    let kp = generate_keypair();
    match out {
        Some(path) => match write_keypair(path, &kp) {
            Ok(()) => {
                println!("keypair written to {path}");
                ExitCode::SUCCESS
            }
            Err(message) => fail(message),
        },
        None => {
            println!(
                "{}",
                serde_json::to_string_pretty(&keypair_json(&kp)).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
    }
}

fn resolve_key(key: Option<&str>, key_file: Option<&str>) -> Result<String, String> {
    if let Some(path) = key_file {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("reading key file {path}: {e}"))?;
        let parsed: Value =
            serde_json::from_str(&text).map_err(|e| format!("parsing key file {path}: {e}"))?;
        if let Some(privkey) = parsed.get("private_key").and_then(Value::as_str) {
            return Ok(privkey.to_string());
        }
        return Ok(text.trim().to_string());
    }
    match key {
        Some(k) => Ok(k.to_string()),
        None => Err("no key given: pass --key or --key-file".to_string()),
    }
}

fn read_body(body: &str) -> Result<String, String> {
    if body == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| format!("reading stdin: {e}"))?;
        Ok(text)
    } else if std::path::Path::new(body).exists() {
        std::fs::read_to_string(body).map_err(|e| format!("reading {body}: {e}"))
    } else {
        Ok(body.to_string())
    }
}

pub async fn blueprint_create(opts: &GlobalOpts, body: &str) -> ExitCode {
    let text = match read_body(body) {
        Ok(t) => t,
        Err(message) => return fail(message),
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => return fail(format!("invalid JSON body: {e}")),
    };
    emit_result(opts, client(opts).create_blueprint(&value).await).await
}

pub async fn blueprint_list(opts: &GlobalOpts) -> ExitCode {
    emit_result(opts, client(opts).list_blueprints().await).await
}

pub async fn stamp(
    opts: &GlobalOpts,
    blueprint_id: &str,
    name: &str,
    public_key: Option<&str>,
    out: Option<&str>,
) -> ExitCode {
    let public_key = match public_key {
        Some(p) => p.to_string(),
        None => {
            let kp = generate_keypair();
            match out {
                Some(path) => {
                    if let Err(message) = write_keypair(path, &kp) {
                        return fail(message);
                    }
                    eprintln!("keypair written to {path}");
                }
                None => {
                    eprintln!(
                        "generated keypair (save it, it cannot be recovered): {}",
                        serde_json::to_string_pretty(&keypair_json(&kp)).unwrap_or_default()
                    );
                }
            }
            kp.public_key.clone()
        }
    };
    emit_result(
        opts,
        client(opts)
            .stamp_instance(blueprint_id, name, &public_key)
            .await,
    )
    .await
}

pub async fn instance_list(opts: &GlobalOpts) -> ExitCode {
    emit_result(opts, client(opts).list_instances().await).await
}

pub async fn token(
    opts: &GlobalOpts,
    did: &str,
    key: Option<&str>,
    key_file: Option<&str>,
) -> ExitCode {
    let private_key = match resolve_key(key, key_file) {
        Ok(k) => k,
        Err(message) => return fail(message),
    };
    emit_result(opts, client(opts).exchange_token(did, &private_key).await).await
}

pub async fn did(opts: &GlobalOpts, tenant: &str, slug: &str) -> ExitCode {
    match client(opts).fetch_did(tenant, slug).await {
        Ok(text) => {
            println!("{}", text.trim_end());
            ExitCode::SUCCESS
        }
        Err(message) => fail(message),
    }
}

pub async fn sign_card(
    opts: &GlobalOpts,
    did: &str,
    key: Option<&str>,
    key_file: Option<&str>,
    tenant: &str,
    slug: &str,
) -> ExitCode {
    let private_key = match resolve_key(key, key_file) {
        Ok(k) => k,
        Err(message) => return fail(message),
    };
    emit_result(
        opts,
        client(opts)
            .sign_card(did, &private_key, tenant, slug)
            .await,
    )
    .await
}

pub async fn install(
    opts: &GlobalOpts,
    tenant: &str,
    slug: &str,
    plan: Option<&str>,
    limits: Option<&str>,
    billing_ref: Option<&str>,
) -> ExitCode {
    let limits = match limits {
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(v) => Some(v),
            Err(e) => return fail(format!("invalid --limits JSON: {e}")),
        },
        None => None,
    };
    emit_result(
        opts,
        client(opts)
            .install_service(tenant, slug, plan, limits, billing_ref)
            .await,
    )
    .await
}

pub async fn subscriptions(opts: &GlobalOpts) -> ExitCode {
    emit_result(opts, client(opts).subscriptions().await).await
}

pub struct ServeArgs {
    pub listen: String,
    pub secret_file: String,
    pub key_file: String,
    pub did: Option<String>,
    pub concurrency: usize,
    pub timeout: u64,
    pub text_input: bool,
    pub notify: bool,
    pub ack: Option<String>,
    pub record: Option<String>,
    pub preamble_file: Option<String>,
    pub cwd: Option<String>,
    pub command: Vec<String>,
}

fn home_path(path: &str) -> std::path::PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => std::path::PathBuf::from(home).join(rest),
        _ => std::path::PathBuf::from(path),
    }
}

fn serve_config(
    opts: &GlobalOpts,
    args: ServeArgs,
) -> Result<assay::agent_serve::ServeConfig, String> {
    if args.notify && args.ack.is_some() {
        return Err(
            "--ack answers on the agent's behalf; it cannot combine with --mode notify".into(),
        );
    }
    let cwd = match &args.cwd {
        Some(path) => Some(
            home_path(path)
                .canonicalize()
                .ok()
                .filter(|p| p.is_dir())
                .ok_or_else(|| format!("--cwd {path}: not a directory"))?,
        ),
        None => None,
    };
    let secret = std::fs::read_to_string(&args.secret_file)
        .map_err(|e| format!("reading secret file {}: {e}", args.secret_file))?
        .trim()
        .to_string();
    let key_text = std::fs::read_to_string(&args.key_file)
        .map_err(|e| format!("reading key file {}: {e}", args.key_file))?;
    let did = match args.did {
        Some(did) => did,
        None => serde_json::from_str::<Value>(&key_text)
            .ok()
            .and_then(|v| v.get("did").and_then(Value::as_str).map(str::to_string))
            .ok_or("the key file has no did; pass --did")?,
    };
    Ok(assay::agent_serve::ServeConfig {
        secret,
        engine_url: opts.engine_url.trim_end_matches('/').to_string(),
        did,
        private_key: resolve_key(None, Some(&args.key_file))?,
        command: args.command,
        concurrency: args.concurrency,
        timeout: std::time::Duration::from_secs(args.timeout),
        text_input: args.text_input,
        mode: if args.notify {
            assay::agent_serve::Mode::Notify
        } else {
            assay::agent_serve::Mode::Reply
        },
        extras: assay::agent_serve::ServeExtras {
            ack: args.ack,
            record: args.record.map(|p| home_path(&p)),
            preamble: match args.preamble_file {
                Some(path) => Some(
                    std::fs::read_to_string(&path)
                        .map_err(|e| format!("reading preamble file {path}: {e}"))?,
                ),
                None => None,
            },
            cwd,
        },
    })
}

pub async fn serve(opts: &GlobalOpts, args: ServeArgs) -> ExitCode {
    let listen = args.listen.clone();
    let cfg = match serve_config(opts, args) {
        Ok(cfg) => cfg,
        Err(message) => return fail(message),
    };
    eprintln!("assay agent serve: {} listening on {listen}", cfg.did);
    match assay::agent_serve::serve(&listen, cfg).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => fail(message),
    }
}
