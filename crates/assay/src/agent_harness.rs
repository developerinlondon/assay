//! Where `assay agent serve` hands a message: one adapter per harness.
//!
//! Every adapter gets the message and the binding for its `contextId`, if
//! any. A bound conversation continues in the harness thread it started in;
//! an unbound one starts a new thread, and the adapter may return the
//! reference to bind it to.

use std::path::Path;

use serde_json::{Value, json};

use crate::agent_bindings::Binding;
use crate::agent_serve::{ServeConfig, execute, run_process, sign, text_prompt};

/// What the harness did with the message.
#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    /// The harness answered; the text is the reply.
    Reply(String),
    /// The message sits in a live session that answers on its own.
    HandedOver,
}

#[derive(Clone, Debug)]
pub enum Harness {
    /// Run `ServeConfig::command`; the bound reference, if any, is in
    /// `AGENTID_HARNESS_REF`.
    Command,
    /// OpenBot: start the agent's inbox routine through the local automation
    /// API, naming the wait (`waitId`) that belongs to the bound thread.
    OpenBot {
        agent_id: String,
        routine_id: String,
        automation_dir: String,
    },
    /// `claude -p`, resuming the session bound to the conversation.
    ClaudeCode { program: String, args: Vec<String> },
    /// `codex exec resume <session>`.
    Codex { program: String, args: Vec<String> },
    /// A Grok Bot webhook routine: a signed Standard Webhooks POST.
    Grok { url: String, secret: String },
}

fn opt<'a>(opts: &'a [(String, String)], key: &str) -> Option<&'a str> {
    opts.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn required(opts: &[(String, String)], key: &str, harness: &str) -> Result<String, String> {
    opt(opts, key)
        .map(str::to_string)
        .ok_or_else(|| format!("--harness {harness} needs --harness-opt {key}=..."))
}

/// `args=<space separated>`: flags such as claude's `--permission-mode` or
/// codex's `--sandbox`, for a model that reads untrusted text with tools.
fn extra_args(opts: &[(String, String)]) -> Vec<String> {
    opt(opts, "args")
        .map(|a| a.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

impl Harness {
    pub fn from_spec(name: &str, opts: &[(String, String)]) -> Result<Self, String> {
        match name {
            "command" => Ok(Self::Command),
            "openbot" => Ok(Self::OpenBot {
                agent_id: required(opts, "agent", name)?,
                routine_id: required(opts, "routine", name)?,
                automation_dir: opt(opts, "automation-dir")
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        let home = std::env::var("HOME").unwrap_or_default();
                        format!("{home}/.config/OpenBot/automation")
                    }),
            }),
            "claude-code" => Ok(Self::ClaudeCode {
                program: opt(opts, "program").unwrap_or("claude").to_string(),
                args: extra_args(opts),
            }),
            "codex" => Ok(Self::Codex {
                program: opt(opts, "program").unwrap_or("codex").to_string(),
                args: extra_args(opts),
            }),
            "grok" => {
                let secret_file = required(opts, "secret-file", name)?;
                let secret = std::fs::read_to_string(&secret_file)
                    .map_err(|e| format!("reading {secret_file}: {e}"))?;
                Ok(Self::Grok {
                    url: required(opts, "url", name)?,
                    secret: secret.trim().to_string(),
                })
            }
            other => Err(format!("unknown harness {other:?}")),
        }
    }

    /// `true` when delivery only places the message in a live harness that
    /// answers later, on its own.
    pub fn hands_over(&self) -> bool {
        matches!(self, Self::OpenBot { .. } | Self::Grok { .. })
    }

    /// The name recorded in a binding.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::OpenBot { .. } => "openbot",
            Self::ClaudeCode { .. } => "claude-code",
            Self::Codex { .. } => "codex",
            Self::Grok { .. } => "grok",
        }
    }

    /// Delivers one message. The second value is a reference to bind the
    /// conversation to when the harness started a thread of its own.
    pub async fn deliver(
        &self,
        cfg: &ServeConfig,
        message: &Value,
        bound: Option<&Binding>,
    ) -> Result<(Delivery, Option<String>), String> {
        let reference = bound
            .filter(|b| b.adapter == self.name())
            .map(|b| b.harness_ref.as_str());
        match self {
            Self::Command => {
                let out = match reference {
                    None => execute(cfg, message).await?,
                    Some(r) => {
                        let (program, args) =
                            cfg.command.split_first().ok_or("no command configured")?;
                        run_process(
                            cfg,
                            program,
                            args,
                            message,
                            &[("AGENTID_HARNESS_REF", r)],
                            cfg.text_input,
                        )
                        .await?
                    }
                };
                Ok((Delivery::Reply(out), None))
            }
            Self::ClaudeCode {
                program,
                args: extra,
            } => {
                let (mut args, created) = match reference {
                    Some(r) => (vec!["-p".to_string(), "--resume".into(), r.into()], None),
                    None => {
                        let id = new_uuid();
                        (
                            vec!["-p".to_string(), "--session-id".into(), id.clone()],
                            Some(id),
                        )
                    }
                };
                args.extend(extra.iter().cloned());
                let out = run_text(cfg, program, &args, message).await?;
                Ok((Delivery::Reply(out), created))
            }
            Self::Codex {
                program,
                args: extra,
            } => {
                let mut args: Vec<String> = vec!["exec".into()];
                args.extend(extra.iter().cloned());
                if let Some(r) = reference {
                    args.extend(["resume".into(), r.into()]);
                }
                args.extend(["--skip-git-repo-check".into(), "--json".into(), "-".into()]);
                let events = run_text(cfg, program, &args, message).await?;
                let (answer, thread) = codex_events(&events);
                if answer.trim().is_empty() {
                    return Err("codex produced no agent message".into());
                }
                let created = if reference.is_none() { thread } else { None };
                Ok((Delivery::Reply(answer), created))
            }
            Self::OpenBot {
                agent_id,
                routine_id,
                automation_dir,
            } => {
                let state_dir = cfg.bindings.as_ref().map(|b| b.state_dir().to_path_buf());
                openbot_run(
                    agent_id,
                    routine_id,
                    automation_dir,
                    message,
                    reference,
                    state_dir.as_deref(),
                )
                .await?;
                Ok((Delivery::HandedOver, None))
            }
            Self::Grok { url, secret } => {
                grok_post(url, secret, message).await?;
                Ok((Delivery::HandedOver, None))
            }
        }
    }
}

/// Runs a harness CLI that reads the prompt as text on stdin.
async fn run_text(
    cfg: &ServeConfig,
    program: &str,
    args: &[String],
    message: &Value,
) -> Result<String, String> {
    run_process(cfg, program, args, message, &[], true).await
}

/// The last agent message and the thread id of a `codex exec --json` run.
fn codex_events(jsonl: &str) -> (String, Option<String>) {
    let mut answer = String::new();
    let mut thread = None;
    for event in jsonl
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        if event["type"] == "thread.started" {
            thread = event["thread_id"].as_str().map(str::to_string);
        }
        if event["type"] == "item.completed" && event["item"]["type"] == "agent_message" {
            answer = event["item"]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string();
        }
    }
    (answer, thread)
}

pub(crate) fn new_uuid() -> String {
    use rand::RngExt;
    let mut b: [u8; 16] = rand::rng().random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

fn event_fields(message: &Value) -> Value {
    let meta = &message["metadata"];
    json!({
        "contextId": message["contextId"],
        "taskId": message["taskId"],
        "messageId": meta["neutronid.ai/messageId"],
        "sender": meta["neutronid.ai/sender"]["did"],
        "kind": crate::agent_guard::classify(message).name(),
    })
}

async fn openbot_run(
    agent_id: &str,
    routine_id: &str,
    dir: &str,
    message: &Value,
    wait_id: Option<&str>,
    state_dir: Option<&Path>,
) -> Result<(), String> {
    let read = |name: &str| {
        std::fs::read_to_string(format!("{dir}/{name}")).map_err(|e| format!("{dir}/{name}: {e}"))
    };
    let base = read("url")?;
    let mut headers = reqwest::header::HeaderMap::new();
    for line in read("headers")?.lines() {
        if let Some((k, v)) = line.split_once(':')
            && let (Ok(k), Ok(v)) = (
                reqwest::header::HeaderName::from_bytes(k.trim().as_bytes()),
                reqwest::header::HeaderValue::from_str(v.trim()),
            )
        {
            headers.insert(k, v);
        }
    }
    let mut payload = event_fields(message);
    payload["agent"] = payload["sender"].clone();
    payload["why"] = json!(format!(
        "NeutronID message {}",
        payload["messageId"].as_str().unwrap_or_default()
    ));
    payload["request"] = json!(text_prompt(message));
    payload["reply_for_thread"] = json!(wait_id.unwrap_or_default());
    let state_flag = state_dir
        .map(|d| {
            format!(
                " --state-dir '{}'",
                d.display().to_string().replace('\'', "'\\''")
            )
        })
        .unwrap_or_default();
    let answers = match payload["messageId"].as_str().filter(|m| !m.is_empty()) {
        Some(m) => format!(" --answers {m}"),
        None => String::new(),
    };
    payload["reply_with"] = json!(format!(
        "assay agent send --key-file <your key file> --to {} --task {} --context {}{answers}{state_flag} --message <text>",
        payload["sender"].as_str().unwrap_or_default(),
        payload["taskId"].as_str().unwrap_or_default(),
        payload["contextId"].as_str().unwrap_or_default(),
    ));
    let mut body = json!({ "payload": payload.to_string() });
    if let Some(w) = wait_id {
        body["waitId"] = json!(w);
    }
    let url = format!(
        "{}/v1/agents/{}/routines/{}/run",
        base.trim().trim_end_matches('/'),
        urlencode(agent_id),
        urlencode(routine_id)
    );
    let resp = reqwest::Client::new()
        .post(&url)
        .headers(headers)
        .json(&body)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| format!("OpenBot automation API: {e}"))?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(format!("OpenBot automation API: HTTP {}", resp.status()))
    }
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn grok_post(url: &str, secret: &str, message: &Value) -> Result<(), String> {
    let mut data = event_fields(message);
    data["text"] = json!(text_prompt(message));
    let body = json!({ "type": "rs.neutronid.message.received", "data": data }).to_string();
    let id = data["messageId"].as_str().unwrap_or("msg").to_string();
    let ts = crate::neutronid::now_secs();
    let sig =
        sign(secret, &id, ts, body.as_bytes()).ok_or("the Grok webhook secret is not base64")?;
    let resp = reqwest::Client::new()
        .post(url)
        .header("content-type", "application/json")
        .header("webhook-id", &id)
        .header("webhook-timestamp", ts.to_string())
        .header("webhook-signature", sig)
        .body(body)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| format!("Grok webhook: {e}"))?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(format!("Grok webhook: HTTP {}", resp.status()))
    }
}
