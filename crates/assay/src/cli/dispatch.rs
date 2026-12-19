//! Dispatch for the workflow-engine subcommands.
//!
//! Each family resolves the shared global options once, then routes to the
//! matching `cli::commands` client call.

use std::process::ExitCode;

use crate::cli;
use crate::cli::args::{
    AgentCommands, NeutronIdCommands, CliEngineOpts, NamespaceCommands, QueueCommands,
    ScheduleCommands, WorkerCommands, WorkflowCommands,
};

pub(crate) async fn workflow(global: CliEngineOpts, command: WorkflowCommands) -> ExitCode {
    let opts = match cli::GlobalOpts::resolve(global.as_flags()) {
        Ok(o) => o,
        Err(code) => return code,
    };
    match command {
        WorkflowCommands::Start {
            workflow_type,
            id,
            input,
            queue,
            search_attrs,
        } => {
            cli::commands::workflow_start(&opts, &workflow_type, id, input, queue, search_attrs)
                .await
        }
        WorkflowCommands::List {
            status,
            workflow_type,
            search_attrs,
            limit,
        } => cli::commands::workflow_list(&opts, status, workflow_type, search_attrs, limit).await,
        WorkflowCommands::Describe { id } => cli::commands::workflow_describe(&opts, &id).await,
        WorkflowCommands::State { id, name } => {
            cli::commands::workflow_state(&opts, &id, name.as_deref()).await
        }
        WorkflowCommands::Events { id, follow } => {
            cli::commands::workflow_events(&opts, &id, follow).await
        }
        WorkflowCommands::Children { id } => cli::commands::workflow_children(&opts, &id).await,
        WorkflowCommands::Signal { id, name, payload } => {
            cli::commands::workflow_signal(&opts, &id, &name, payload).await
        }
        WorkflowCommands::Cancel { id } => cli::commands::workflow_cancel(&opts, &id).await,
        WorkflowCommands::Terminate { id, reason } => {
            cli::commands::workflow_terminate(&opts, &id, reason).await
        }
        WorkflowCommands::Retry {
            id,
            requested_by,
            reason,
        } => cli::commands::workflow_retry(&opts, &id, &requested_by, &reason).await,
        WorkflowCommands::ContinueAsNew { id, input } => {
            cli::commands::workflow_continue_as_new(&opts, &id, input).await
        }
        WorkflowCommands::Wait {
            id,
            timeout,
            target,
        } => cli::commands::workflow_wait(&opts, &id, timeout, target).await,
    }
}

pub(crate) async fn schedule(global: CliEngineOpts, command: ScheduleCommands) -> ExitCode {
    let opts = match cli::GlobalOpts::resolve(global.as_flags()) {
        Ok(o) => o,
        Err(code) => return code,
    };
    match command {
        ScheduleCommands::List => cli::commands::schedule_list(&opts).await,
        ScheduleCommands::Describe { name } => cli::commands::schedule_describe(&opts, &name).await,
        ScheduleCommands::Create {
            name,
            workflow_type,
            cron,
            timezone,
            input,
            queue,
        } => {
            cli::commands::schedule_create(
                &opts,
                &name,
                &workflow_type,
                &cron,
                timezone,
                input,
                Some(queue),
            )
            .await
        }
        ScheduleCommands::Patch {
            name,
            cron,
            timezone,
            input,
            queue,
            overlap,
        } => {
            cli::commands::schedule_patch(&opts, &name, cron, timezone, input, queue, overlap).await
        }
        ScheduleCommands::Pause { name } => cli::commands::schedule_pause(&opts, &name).await,
        ScheduleCommands::Resume { name } => cli::commands::schedule_resume(&opts, &name).await,
        ScheduleCommands::Delete { name } => cli::commands::schedule_delete(&opts, &name).await,
    }
}

pub(crate) async fn namespace(global: CliEngineOpts, command: NamespaceCommands) -> ExitCode {
    let opts = match cli::GlobalOpts::resolve(global.as_flags()) {
        Ok(o) => o,
        Err(code) => return code,
    };
    match command {
        NamespaceCommands::Create { name } => cli::commands::namespace_create(&opts, &name).await,
        NamespaceCommands::List => cli::commands::namespace_list(&opts).await,
        NamespaceCommands::Describe { name } => {
            cli::commands::namespace_describe(&opts, &name).await
        }
        NamespaceCommands::Delete { name } => cli::commands::namespace_delete(&opts, &name).await,
    }
}

pub(crate) async fn neutronid(global: CliEngineOpts, command: NeutronIdCommands) -> ExitCode {
    let opts = match cli::GlobalOpts::resolve(global.as_flags()) {
        Ok(o) => o,
        Err(code) => return code,
    };
    match command {
        NeutronIdCommands::Keygen { out } => cli::neutronid::keygen(out.as_deref()),
        NeutronIdCommands::BlueprintCreate { body } => {
            cli::neutronid::blueprint_create(&opts, &body).await
        }
        NeutronIdCommands::BlueprintList => cli::neutronid::blueprint_list(&opts).await,
        NeutronIdCommands::Register {
            blueprint_id,
            name,
            public_key,
            out,
        } => {
            cli::neutronid::stamp(
                &opts,
                &blueprint_id,
                &name,
                public_key.as_deref(),
                out.as_deref(),
            )
            .await
        }
        NeutronIdCommands::InstanceList => cli::neutronid::instance_list(&opts).await,
        NeutronIdCommands::Token { did, key, key_file } => {
            cli::neutronid::token(&opts, &did, key.as_deref(), key_file.as_deref()).await
        }
        NeutronIdCommands::Did { tenant, slug } => cli::neutronid::did(&opts, &tenant, &slug).await,
        NeutronIdCommands::SignCard {
            did,
            key,
            key_file,
            tenant,
            slug,
        } => {
            cli::neutronid::sign_card(
                &opts,
                &did,
                key.as_deref(),
                key_file.as_deref(),
                &tenant,
                &slug,
            )
            .await
        }
        NeutronIdCommands::Install {
            tenant,
            slug,
            plan,
            limits,
            billing_ref,
        } => {
            cli::neutronid::install(
                &opts,
                &tenant,
                &slug,
                plan.as_deref(),
                limits.as_deref(),
                billing_ref.as_deref(),
            )
            .await
        }
        NeutronIdCommands::Subscriptions => cli::neutronid::subscriptions(&opts).await,
    }
}

pub(crate) async fn agent(global: CliEngineOpts, command: AgentCommands) -> ExitCode {
    let opts = match cli::GlobalOpts::resolve(global.as_flags()) {
        Ok(o) => o,
        Err(code) => return code,
    };
    match command {
        AgentCommands::Apply {
            policy,
            allow_mass_revoke,
            dry_run,
        } => match assay::agent_tools::apply::run(&policy, dry_run, allow_mass_revoke).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("error: {message}");
                ExitCode::FAILURE
            }
        },
        AgentCommands::Kasm {
            action,
            session_id,
            as_agent,
            key_file,
            key_bao,
            policy,
            key_dir,
            image,
            ttl,
            service_did,
            endpoint,
            neutronid_engine,
            publisher_url,
        } => {
            let result = async {
                use assay::agent_tools::kasm;
                let no_key = key_file.is_none() && key_bao.is_none() && as_agent.is_none();
                let has_endpoint = endpoint.is_some();
                let key = kasm::load_key(
                    key_file.as_deref(),
                    key_bao.as_deref(),
                    as_agent.as_deref(),
                    &policy,
                    &key_dir,
                );
                let target = |key| kasm::Target {
                    service_did,
                    engine_url: neutronid_engine,
                    publisher_url,
                    endpoint,
                    key,
                };
                let id = || {
                    session_id
                        .clone()
                        .ok_or_else(|| format!("{action} needs a session id"))
                };
                if action == "discover" {
                    // A key is needed only to ask the engine for the private broker URL.
                    let key = match key {
                        Err(_) if no_key && has_endpoint => serde_json::Value::Null,
                        other => other?,
                    };
                    return kasm::discover(&target(key)).await;
                }
                let t = target(key?);
                match action.as_str() {
                    "open" => {
                        kasm::call(
                            &t,
                            "POST",
                            "/v1/sessions",
                            Some(serde_json::json!({"image": image, "ttl_s": ttl})),
                        )
                        .await
                    }
                    "list" => kasm::call(&t, "GET", "/v1/sessions", None).await,
                    "status" => {
                        kasm::call(&t, "GET", &format!("/v1/sessions/{}", id()?), None).await
                    }
                    _ => kasm::call(&t, "DELETE", &format!("/v1/sessions/{}", id()?), None).await,
                }
            }
            .await;
            match result {
                Ok(value) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&value).unwrap_or_default()
                    );
                    ExitCode::SUCCESS
                }
                Err(message) => {
                    eprintln!("error: {message}");
                    ExitCode::FAILURE
                }
            }
        }
        AgentCommands::Enrol {
            action,
            name,
            did,
            neutronid_engine,
            publisher_url,
            key_dir,
        } => {
            use assay::agent_tools::enrol;
            let env = enrol::Env {
                engine_url: neutronid_engine,
                publisher_url,
                key_dir: key_dir
                    .map(|d| assay::agent_tools::apply::expand_home(&d))
                    .unwrap_or_else(enrol::default_key_dir),
            };
            let need =
                |v: Option<String>, flag: &str| v.ok_or_else(|| format!("{action} needs {flag}"));
            let result: Result<String, String> = async {
                match action.as_str() {
                    "keygen" => {
                        enrol::run_keygen(&env, &need(name, "--name")?).map(|v| v.to_string())
                    }
                    "finish" => {
                        enrol::run_finish(&env, &need(name, "--name")?, &need(did, "--did")?)
                            .await
                            .map(|v| v.to_string())
                    }
                    _ => enrol::run_token(&env, &need(did, "--did")?).await,
                }
            }
            .await;
            match result {
                Ok(text) => {
                    println!("{text}");
                    ExitCode::SUCCESS
                }
                Err(message) => {
                    eprintln!("error: {message}");
                    ExitCode::FAILURE
                }
            }
        }
        AgentCommands::Serve {
            listen,
            secret_file,
            key_file,
            did,
            concurrency,
            timeout,
            stdin,
            mode,
            harness,
            harness_opt,
            state_dir,
            ack,
            record,
            preamble_file,
            cwd,
            handover_timeout,
            command,
        } => {
            let args = cli::neutronid::ServeArgs {
                listen,
                secret_file,
                key_file,
                did,
                concurrency,
                timeout,
                text_input: stdin == "text",
                notify: mode == "notify",
                harness,
                harness_opts: harness_opt,
                state_dir,
                ack,
                record,
                preamble_file,
                cwd,
                handover_timeout,
                command,
            };
            cli::neutronid::serve(&opts, args).await
        }
        AgentCommands::Send {
            key_file,
            did,
            to,
            message,
            reply,
            task,
            context,
            answers,
            bind,
            publisher,
            state_dir,
        } => {
            let args = cli::neutronid::SendCliArgs {
                key_file,
                did,
                to,
                message,
                reply,
                task,
                context,
                answers,
                bind,
                publisher,
                state_dir,
            };
            cli::neutronid::send(&opts, args).await
        }
    }
}

pub(crate) async fn worker(global: CliEngineOpts, command: WorkerCommands) -> ExitCode {
    let opts = match cli::GlobalOpts::resolve(global.as_flags()) {
        Ok(o) => o,
        Err(code) => return code,
    };
    match command {
        WorkerCommands::List => cli::commands::worker_list(&opts).await,
    }
}

pub(crate) async fn queue(global: CliEngineOpts, command: QueueCommands) -> ExitCode {
    let opts = match cli::GlobalOpts::resolve(global.as_flags()) {
        Ok(o) => o,
        Err(code) => return code,
    };
    match command {
        QueueCommands::Stats => cli::commands::queue_stats(&opts).await,
    }
}
