use std::path::PathBuf;

use clap::{Parser, Subcommand};

use assay::install;

use crate::cli;

/// Assay — lightweight Lua scripting runtime for deployment verification.
///
/// Run with a subcommand, or pass a file directly for auto-detection:
///   assay run script.lua     Explicit run
///   assay script.lua         Auto-detect by extension (backward compat)
///   assay checks.yaml        YAML check orchestration
#[derive(Parser, Debug)]
#[command(name = "assay", version, about, args_conflicts_with_subcommands = true)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Option<Commands>,

    /// Path to a .yaml config or .lua script.
    pub(crate) file: Option<PathBuf>,

    /// Enable verbose logging (sets RUST_LOG=debug).
    #[arg(short, long, global = true)]
    pub(crate) verbose: bool,

    /// Read-only mode: mutating builtins (shell, process, fs writes,
    /// http writes, ...) raise errors instead of executing.
    /// ASSAY_READONLY=1 activates the same mode.
    #[arg(long, global = true)]
    pub(crate) readonly: bool,

    /// Approval mode: mutating builtins suspend for per-operation human
    /// approval via the resume flow instead of executing.
    /// ASSAY_APPROVAL=1 activates the same mode. Takes precedence over
    /// --readonly.
    #[arg(long, global = true)]
    pub(crate) approval_mode: bool,
}

#[derive(Subcommand, Debug)]
pub(crate) enum Commands {
    /// Search for modules matching a query
    Context {
        /// Search query string
        query: String,
        /// Maximum results to show
        #[arg(short, long, default_value = "5")]
        limit: usize,
        /// Omit the built-in functions reference from the output
        #[arg(long)]
        no_builtins: bool,
    },
    /// Execute a Lua script inline or from file
    Exec {
        /// Evaluate Lua code directly
        #[arg(short = 'e', long = "eval")]
        eval: Option<String>,
        /// Lua script file to execute
        file: Option<PathBuf>,
    },
    /// List all available modules
    Modules {
        /// Emit full module metadata as JSON instead of the table
        #[arg(long)]
        json: bool,
    },
    /// Run a file (yaml or lua)
    Run {
        /// Path to .yaml or .lua file
        file: PathBuf,
        #[arg(long, value_parser = ["tool", "script"])]
        mode: Option<String>,
        #[arg(long, default_value = "20")]
        timeout: Option<u64>,
        /// Positional arguments passed through to the Lua script as the
        /// `arg` global (a 1-indexed array, mirroring `lua` and `luajit`).
        /// Use `--` to separate them from `assay run`'s own flags:
        /// `assay run script.lua -- --email a@b.c --password hunter2`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        script_args: Vec<String>,
    },
    Resume {
        #[arg(long)]
        token: String,
        #[arg(long, value_parser = ["yes", "no"])]
        approve: String,
        #[arg(long, default_value = "3600")]
        resume_ttl: Option<u64>,
        /// Identity of whoever authorized this decision, recorded for
        /// audit in the resume state and echoed in the result envelope.
        #[arg(long)]
        approver: Option<String>,
    },
    /// Manage workflows
    Workflow {
        #[command(flatten)]
        global: CliEngineOpts,
        #[command(subcommand)]
        command: WorkflowCommands,
    },
    /// Manage schedules
    Schedule {
        #[command(flatten)]
        global: CliEngineOpts,
        #[command(subcommand)]
        command: ScheduleCommands,
    },
    /// Manage namespaces
    Namespace {
        #[command(flatten)]
        global: CliEngineOpts,
        #[command(subcommand)]
        command: NamespaceCommands,
    },
    /// Run an agent's own A2A endpoint (`assay agent serve`)
    Agent {
        #[command(flatten)]
        global: CliEngineOpts,
        #[command(subcommand)]
        command: Box<AgentCommands>,
    },
    /// Manage NeutronID agent blueprints, instances and subscriptions
    NeutronId {
        #[command(flatten)]
        global: CliEngineOpts,
        #[command(subcommand)]
        command: NeutronIdCommands,
    },
    /// Inspect workers registered with the engine
    Worker {
        #[command(flatten)]
        global: CliEngineOpts,
        #[command(subcommand)]
        command: WorkerCommands,
    },
    /// Inspect task-queue stats
    Queue {
        #[command(flatten)]
        global: CliEngineOpts,
        #[command(subcommand)]
        command: QueueCommands,
    },
    /// Install binaries + libs declared in a `Manifest.lua`.
    ///
    /// Reads `./Manifest.lua` (or `-f <path>`), fetches each declared
    /// extension binary + lib tarball over HTTPS, verifies sha256, and
    /// installs into the configured bin/lib paths. See
    /// `.claude/plans/21-libs-folder-and-install.md`.
    Install(install::InstallArgs),
    /// Generate shell completion scripts.
    ///
    /// Pipe the output into the appropriate shell-completion location:
    ///   bash:  assay completion bash > /etc/bash_completion.d/assay
    ///   zsh:   assay completion zsh  > "${fpath[1]}/_assay"
    ///   fish:  assay completion fish > ~/.config/fish/completions/assay.fish
    Completion {
        /// Target shell.
        shell: clap_complete::Shell,
    },
    /// Run a Model Context Protocol server over stdio.
    ///
    /// Speaks JSON-RPC 2.0 over stdin/stdout and exposes two tools:
    ///   assay_run     — execute a gated Lua script (readonly | approval)
    ///   assay_context — prompt-ready module docs for discovery
    ///
    /// The single `assay_run` tool composes all embedded modules through
    /// Lua, so the exposed schema stays tiny regardless of module count.
    McpServe,
    /// Serve gated Lua runs over HTTP: POST /v1/run, POST /v1/resume, and
    /// GET /healthz. Bearer tokens come from ASSAY_API_TOKENS.
    ApiServe {
        /// Address to bind, e.g. 127.0.0.1:8080.
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: String,
    },
}

/// Global flags shared by `workflow` / `schedule` / `namespace` / `worker` /
/// `queue` subcommands. Each backed by an env var so pods can drop these
/// into their environment without passing flags on every invocation.
#[derive(clap::Args, Debug)]
pub(crate) struct CliEngineOpts {
    /// Workflow engine base URL (default http://127.0.0.1:8080 / $ASSAY_ENGINE_URL).
    #[arg(long, global = true, env = "ASSAY_ENGINE_URL")]
    pub(crate) engine_url: Option<String>,
    /// Bearer token. CLI forwards it as `Authorization: Bearer <value>`;
    /// the engine decides whether it's an API key or a JWT.
    #[arg(long, global = true, env = "ASSAY_API_KEY")]
    pub(crate) api_key: Option<String>,
    /// Target namespace (default "main" / $ASSAY_NAMESPACE).
    #[arg(long, global = true, env = "ASSAY_NAMESPACE")]
    pub(crate) namespace: Option<String>,
    /// Output format: table | json | jsonl | yaml.
    /// Default is `table` on a TTY and `json` when stdout is piped.
    #[arg(long, global = true, env = "ASSAY_OUTPUT")]
    pub(crate) output: Option<String>,
    /// Path to a YAML config file. Discovery order: --config flag,
    /// ASSAY_CONFIG_FILE, $XDG_CONFIG_HOME/assay/config.yaml,
    /// $HOME/.config/assay/config.yaml, /etc/assay/config.yaml.
    #[arg(long, global = true, env = "ASSAY_CONFIG_FILE")]
    pub(crate) config: Option<String>,
}

impl CliEngineOpts {
    pub(crate) fn as_flags(&self) -> cli::GlobalFlags<'_> {
        cli::GlobalFlags {
            engine_url: self.engine_url.as_deref(),
            api_key: self.api_key.as_deref(),
            namespace: self.namespace.as_deref(),
            output: self.output.as_deref(),
            config: self.config.as_deref(),
        }
    }
}

#[derive(Subcommand, Debug)]
pub(crate) enum WorkflowCommands {
    /// Start a new workflow run
    Start {
        /// Workflow type name
        #[arg(long = "type")]
        workflow_type: String,
        /// Workflow ID (auto-generated if omitted)
        #[arg(long)]
        id: Option<String>,
        /// JSON input. Literal, `@file.json`, or `-` for stdin.
        #[arg(long)]
        input: Option<String>,
        /// Task queue (default "default")
        #[arg(long)]
        queue: Option<String>,
        /// JSON search attributes (indexed metadata for filtering).
        /// Literal, `@file.json`, or `-` for stdin.
        #[arg(long)]
        search_attrs: Option<String>,
    },
    /// List workflows
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long = "type")]
        workflow_type: Option<String>,
        /// Filter by search attributes. Literal JSON, `@file.json`, or `-` for stdin.
        #[arg(long)]
        search_attrs: Option<String>,
        #[arg(long, default_value = "20")]
        limit: i64,
    },
    /// Describe a workflow
    Describe {
        /// Workflow ID
        id: String,
    },
    /// Read the latest state snapshot written by `ctx:register_query` handlers.
    /// With a query name, returns just that query's value; without, the full map.
    State {
        /// Workflow ID
        id: String,
        /// Query handler name (omit to dump all registered queries)
        name: Option<String>,
    },
    /// Read a workflow's event log, optionally streaming new events.
    Events {
        /// Workflow ID
        id: String,
        /// Poll for new events every 500ms until the workflow terminates.
        #[arg(long)]
        follow: bool,
    },
    /// List a parent workflow's child workflows
    Children {
        /// Parent workflow ID
        id: String,
    },
    /// Send a signal to a workflow
    Signal {
        /// Workflow ID
        id: String,
        /// Signal name
        name: String,
        /// JSON payload. Literal, `@file.json`, or `-` for stdin.
        payload: Option<String>,
    },
    /// Cancel a workflow
    Cancel {
        /// Workflow ID
        id: String,
    },
    /// Terminate a workflow
    Terminate {
        /// Workflow ID
        id: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Retry the terminal failed activity in place, preserving history.
    Retry {
        /// Workflow ID
        id: String,
        /// Audit identity of the operator requesting the retry
        #[arg(long)]
        requested_by: String,
        /// Why the failed activity is safe to retry now
        #[arg(long)]
        reason: String,
    },
    /// Close out a workflow and start a fresh run with the same type,
    /// namespace, and task queue. Client-side continue-as-new — distinct
    /// from the worker-side `ctx:continue_as_new`.
    #[command(name = "continue-as-new")]
    ContinueAsNew {
        /// Workflow ID
        id: String,
        /// JSON input for the new run. Literal, `@file.json`, or `-` for stdin.
        #[arg(long)]
        input: Option<String>,
    },
    /// Block until a workflow reaches a terminal state (or a specific
    /// target status). Exits 0 on COMPLETED / match, 1 on FAILED /
    /// CANCELLED / TIMED_OUT (when no target), 2 on timeout.
    Wait {
        /// Workflow ID
        id: String,
        /// Max seconds to wait (default 300)
        #[arg(long, default_value = "300")]
        timeout: u64,
        /// Specific status to wait for (default: any terminal status)
        #[arg(long)]
        target: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum NamespaceCommands {
    /// Create a namespace
    Create {
        /// Namespace name
        name: String,
    },
    /// List namespaces
    List,
    /// Describe a namespace (includes live counts)
    Describe {
        /// Namespace name
        name: String,
    },
    /// Delete a namespace
    Delete {
        /// Namespace name
        name: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum AgentCommands {
    /// Enrol a desktop agent with NeutronID: `keygen`, then `finish`, then `token`.
    ///
    /// This does not issue re-enrol codes: a re-enrol code needs a signed-in
    /// owner and an instance created with `keep_existing_keys=false`.
    ///
    /// The private key is generated on, and never leaves, this machine.
    Enrol {
        /// keygen | finish | token
        #[arg(value_parser = ["keygen", "finish", "token"])]
        action: String,
        /// Display name (`keygen`, `finish`).
        #[arg(long)]
        name: Option<String>,
        /// The agent's DID, `did:web:neutronid.ai:<tenant>:<slug>` (`finish`, `token`).
        #[arg(long)]
        did: Option<String>,
        #[arg(
            long,
            env = "AGENTID_ENGINE",
            default_value = "https://auth.neutronid.ai"
        )]
        neutronid_engine: String,
        #[arg(
            long,
            env = "AGENTID_PUBLISHER",
            default_value = "https://neutronid.ai"
        )]
        publisher_url: String,
        /// Where key files are kept.
        #[arg(long, env = "AGENTID_KEY_DIR")]
        key_dir: Option<String>,
    },
    /// Get a fresh Kasm workspace through NeutronID: discover the service from its
    /// DID, open a time-limited session, list, inspect or release it.
    Kasm {
        /// discover | open | list | status | release
        #[arg(value_parser = ["discover", "open", "list", "status", "release"])]
        action: String,
        /// Session id for `status` and `release`.
        session_id: Option<String>,
        /// Agent name from the policy file whose key in the lab key directory signs the calls.
        #[arg(long = "as")]
        as_agent: Option<String>,
        /// Instance key JSON file (mode 600).
        #[arg(long)]
        key_file: Option<String>,
        /// Instance key JSON in OpenBao, as `<path>:<field>` (needs `bao-kv`).
        #[arg(long)]
        key_bao: Option<String>,
        /// Policy file that maps `--as` names to agent slugs.
        #[arg(
            long,
            env = "AGENTID_POLICY",
            default_value = "~/.config/neutronid/policy.json"
        )]
        policy: String,
        #[arg(long, default_value = "chrome")]
        image: String,
        #[arg(long, default_value = "1800")]
        ttl: u64,
        /// DID of the Kasm Workspaces service.
        #[arg(long, env = "AGENTID_KASM_SERVICE_DID")]
        service_did: String,
        /// Directory holding agent key files, named `<slug>.json`.
        #[arg(
            long,
            env = "AGENTID_KEY_DIR",
            default_value = "~/.config/neutronid/keys"
        )]
        key_dir: String,
        /// Broker URL; found from the engine and the card when not given.
        #[arg(long, env = "AGENTID_KASM_ENDPOINT")]
        endpoint: Option<String>,
        /// NeutronID engine that exchanges the caller's key for a token.
        #[arg(
            long,
            env = "AGENTID_ENGINE_URL",
            default_value = "https://auth.neutronid.ai"
        )]
        neutronid_engine: String,
        #[arg(
            long,
            env = "AGENTID_PUBLISHER_URL",
            default_value = "https://neutronid.ai"
        )]
        publisher_url: String,
    },
    /// Converge groups, grants, agent profiles and delivery endpoints to a policy file.
    ///
    /// Prints one line per change; a converged tenant prints "no changes".
    /// Needs `bao-kv` for the owner login and any `*_bao` values.
    Apply {
        /// Policy file.
        #[arg(
            long,
            env = "AGENTID_POLICY",
            default_value = "~/.config/neutronid/policy.json"
        )]
        policy: String,
        /// Allow a policy that revokes every message_send grant in the tenant.
        #[arg(long)]
        allow_mass_revoke: bool,
        /// Print the changes without making them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Receive NeutronID messages as a signed A2A endpoint and answer each with a command.
    ///
    /// Register the listen URL as the agent's `a2a` delivery endpoint; NeutronID
    /// forwards every message here. The command gets the message as JSON on
    /// stdin; its stdout becomes the reply and the message is acked. A
    /// non-zero exit acks the message as failed.
    Serve {
        /// Address to listen on.
        #[arg(long, default_value = "127.0.0.1:9400")]
        listen: String,
        /// File holding the endpoint's `whsec_` signing secret.
        #[arg(long)]
        secret_file: String,
        /// The agent's key file (`private_key`, and `did` unless --did is given).
        #[arg(long)]
        key_file: String,
        #[arg(long)]
        did: Option<String>,
        /// Commands that may run at once.
        #[arg(long, default_value = "1")]
        concurrency: usize,
        /// Seconds before a command is killed and the message acked as failed.
        #[arg(long, default_value = "3600")]
        timeout: u64,
        /// What the command reads on stdin: `json` (the A2A message) or
        /// `text` (a prompt with the sender's words fenced as data).
        #[arg(long, default_value = "json", value_parser = ["json", "text"])]
        stdin: String,
        /// `reply`: the command answers (headless; stdout is the reply).
        /// `notify`: the command only hands the message to a live session,
        /// which answers on its own; nothing is replied or acked here.
        #[arg(long, default_value = "reply", value_parser = ["reply", "notify"])]
        mode: String,
        /// Where messages go: `command` (run the command), `openbot`,
        /// `claude-code`, `codex` or `grok`. A conversation (contextId) bound
        /// to a harness thread continues there.
        #[arg(long, default_value = "command",
              value_parser = ["command", "openbot", "claude-code", "codex", "grok"])]
        harness: String,
        /// Harness setting, `key=value`, repeatable. openbot: `agent`,
        /// `routine`, `automation-dir`. claude-code, codex: `program`.
        /// grok: `url`, `secret-file`.
        #[arg(long = "harness-opt", value_name = "KEY=VALUE")]
        harness_opt: Vec<String>,
        /// Directory for conversation bindings; default: the key file's directory.
        #[arg(long)]
        state_dir: Option<String>,
        /// Post this text as an interim reply as soon as a message arrives, before it
        /// waits for a free slot. Not allowed with `--mode notify`.
        #[arg(long)]
        ack: Option<String>,
        /// Append each accepted message to this file (mode 0600) as one JSON line;
        /// the file is never rotated.
        #[arg(long)]
        record: Option<String>,
        /// File whose text prefixes the message in the command's stdin, `{prompt}` and
        /// `{prompt_file}`; `{task_id}`, `{context_id}`, `{sender_did}` and
        /// `{message_id}` are filled in. It counts toward the size limit of a
        /// `{prompt}` argument. Harness modes (`--harness`) do not use it.
        #[arg(long)]
        preamble_file: Option<String>,
        /// Working directory of the command.
        #[arg(long)]
        cwd: Option<String>,
        /// Seconds a message handed to `openbot` or `grok` may wait for the
        /// harness's in-task reply before its task is failed.
        #[arg(long, default_value = "1800")]
        handover_timeout: u64,
        /// The command and its arguments, after `--`. `{prompt}`, `{prompt_file}`
        /// and `{reply_file}` in an argument are replaced (`{prompt}` shows in `ps` and
        /// is limited to 120 KiB; prefer `{prompt_file}`, a private 0600 file); a non-empty reply
        /// file wins over stdout.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Send one A2A message as this agent, in a task or conversation.
    ///
    /// `--reply` answers the message `assay agent serve` is handling: it
    /// reads AGENTID_SENDER_DID, AGENTID_TASK_ID and AGENTID_CONTEXT_ID from
    /// the environment, so the answer stays in the sender's conversation.
    Send {
        /// The agent's key file (`private_key`, and `did` unless --did is given).
        #[arg(long)]
        key_file: String,
        #[arg(long)]
        did: Option<String>,
        /// Recipient DID (did:web:...). Default with --reply: the sender.
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        message: String,
        /// Answer the message being handled (task and conversation from the environment).
        #[arg(long)]
        reply: bool,
        /// Reply inside this task.
        #[arg(long)]
        task: Option<String>,
        /// Join this conversation.
        #[arg(long)]
        context: Option<String>,
        /// The message this send answers; completes it when serve handed it
        /// to a live harness. `--reply` fills it from AGENTID_MESSAGE_ID.
        #[arg(long)]
        answers: Option<String>,
        /// Bind the conversation to a harness thread, `<adapter>:<ref>`,
        /// for example `openbot:<waitId>`.
        #[arg(long, value_name = "ADAPTER:REF")]
        bind: Option<String>,
        /// Publisher URL for A2A endpoints; default: the engine URL.
        #[arg(long)]
        publisher: Option<String>,
        /// Directory for conversation bindings; default: the key file's directory.
        #[arg(long)]
        state_dir: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum NeutronIdCommands {
    Keygen {
        #[arg(long)]
        out: Option<String>,
    },
    /// Create a blueprint; body is inline JSON, a file path, or `-` for stdin
    BlueprintCreate {
        #[arg(long)]
        body: String,
    },
    BlueprintList,
    /// Register an agent instance from a blueprint; generates a keypair unless --public-key is given
    #[command(alias = "stamp")]
    Register {
        blueprint_id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        public_key: Option<String>,
        #[arg(long)]
        out: Option<String>,
    },
    InstanceList,
    /// Exchange a signed statement for an agent token (prefer --key-file)
    Token {
        #[arg(long)]
        did: String,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        key_file: Option<String>,
    },
    Did {
        tenant: String,
        slug: String,
    },
    /// Fetch a published agent card and sign it with the agent key
    SignCard {
        #[arg(long)]
        did: String,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        key_file: Option<String>,
        tenant: String,
        slug: String,
    },
    /// Install a service instance for a tenant
    Install {
        tenant: String,
        slug: String,
        #[arg(long)]
        plan: Option<String>,
        #[arg(long)]
        limits: Option<String>,
        #[arg(long)]
        billing_ref: Option<String>,
    },
    Subscriptions,
}

#[derive(Subcommand, Debug)]
pub(crate) enum WorkerCommands {
    /// List registered workers
    List,
}

#[derive(Subcommand, Debug)]
pub(crate) enum QueueCommands {
    /// Pending / running activity counts per task queue
    Stats,
}

#[derive(Subcommand, Debug)]
pub(crate) enum ScheduleCommands {
    /// List schedules
    List,
    /// Describe a single schedule
    Describe {
        /// Schedule name
        name: String,
    },
    /// Create a schedule
    Create {
        /// Schedule name
        name: String,
        #[arg(long = "type")]
        workflow_type: String,
        #[arg(long)]
        cron: String,
        /// IANA timezone for cron evaluation (default UTC)
        #[arg(long)]
        timezone: Option<String>,
        #[arg(long)]
        input: Option<String>,
        #[arg(long, default_value = "default")]
        queue: String,
    },
    /// Apply a partial update to a schedule. Only fields present are
    /// changed; unchanged fields keep their values.
    Patch {
        /// Schedule name
        name: String,
        #[arg(long)]
        cron: Option<String>,
        #[arg(long)]
        timezone: Option<String>,
        #[arg(long)]
        input: Option<String>,
        #[arg(long)]
        queue: Option<String>,
        #[arg(long)]
        overlap: Option<String>,
    },
    /// Pause a schedule
    Pause {
        /// Schedule name
        name: String,
    },
    /// Resume a schedule
    Resume {
        /// Schedule name
        name: String,
    },
    /// Delete a schedule
    Delete {
        /// Schedule name
        name: String,
    },
}
