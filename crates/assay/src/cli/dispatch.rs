//! Dispatch for the workflow-engine subcommands.
//!
//! Each family resolves the shared global options once, then routes to the
//! matching `cli::commands` client call.

use std::process::ExitCode;

use crate::cli;
use crate::cli::args::{
    AgentCommands, AgentIdCommands, CliEngineOpts, NamespaceCommands, QueueCommands,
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

pub(crate) async fn agentid(global: CliEngineOpts, command: AgentIdCommands) -> ExitCode {
    let opts = match cli::GlobalOpts::resolve(global.as_flags()) {
        Ok(o) => o,
        Err(code) => return code,
    };
    match command {
        AgentIdCommands::Keygen { out } => cli::agentid::keygen(out.as_deref()),
        AgentIdCommands::BlueprintCreate { body } => {
            cli::agentid::blueprint_create(&opts, &body).await
        }
        AgentIdCommands::BlueprintList => cli::agentid::blueprint_list(&opts).await,
        AgentIdCommands::Register {
            blueprint_id,
            name,
            public_key,
            out,
        } => {
            cli::agentid::stamp(
                &opts,
                &blueprint_id,
                &name,
                public_key.as_deref(),
                out.as_deref(),
            )
            .await
        }
        AgentIdCommands::InstanceList => cli::agentid::instance_list(&opts).await,
        AgentIdCommands::Token { did, key, key_file } => {
            cli::agentid::token(&opts, &did, key.as_deref(), key_file.as_deref()).await
        }
        AgentIdCommands::Did { tenant, slug } => cli::agentid::did(&opts, &tenant, &slug).await,
        AgentIdCommands::SignCard {
            did,
            key,
            key_file,
            tenant,
            slug,
        } => {
            cli::agentid::sign_card(
                &opts,
                &did,
                key.as_deref(),
                key_file.as_deref(),
                &tenant,
                &slug,
            )
            .await
        }
        AgentIdCommands::Install {
            tenant,
            slug,
            plan,
            limits,
            billing_ref,
        } => {
            cli::agentid::install(
                &opts,
                &tenant,
                &slug,
                plan.as_deref(),
                limits.as_deref(),
                billing_ref.as_deref(),
            )
            .await
        }
        AgentIdCommands::Subscriptions => cli::agentid::subscriptions(&opts).await,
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
        AgentCommands::Serve {
            listen,
            secret_file,
            key_file,
            did,
            concurrency,
            timeout,
            stdin,
            mode,
            ack,
            record,
            preamble_file,
            cwd,
            command,
        } => {
            let args = cli::agentid::ServeArgs {
                listen,
                secret_file,
                key_file,
                did,
                concurrency,
                timeout,
                text_input: stdin == "text",
                notify: mode == "notify",
                ack,
                record,
                preamble_file,
                cwd,
                command,
            };
            cli::agentid::serve(&opts, args).await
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
