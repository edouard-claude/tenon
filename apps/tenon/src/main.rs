#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};
use std::{path::PathBuf, process::ExitCode};
use tenon_core::{RunId, WorkspaceId};
use tenon_store::Store;
mod auth;
mod catalog;
mod http;
mod plugins;
mod schedules;
mod workflows;
use workflows::WorkflowCommand;

mod delegation;
mod keyed;
mod mcp_connections;
mod process;
mod runs;
mod tui;
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[arg(long, env = "TENON_HOME", global = true)]
    home: Option<PathBuf>,
    #[arg(long, env = "TENON_CONFIG", global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Register and supervise a sealed, read-only local command profile.
    Process {
        #[command(subcommand)]
        command: process::Command,
    },
    /// Manage versioned settings, profiles, contracts and workflows locally or via HTTP.
    Catalog(catalog::Options),
    /// Prepare and execute a sealed read-only Codex turn in a Linux isolation profile.
    Delegate {
        #[command(subcommand)]
        command: delegation::Command,
    },
    /// Adjudicate one unknown effect from independent evidence of external outcome and quiescence.
    Reconcile {
        run: RunId,
        #[arg(long)]
        expected_seq: String,
        #[arg(long)]
        effect: tenon_core::EffectId,
        #[arg(long)]
        seal: String,
        #[arg(long,value_parser=["succeeded","failed","unsent"])]
        disposition: String,
        #[arg(long)]
        evidence: PathBuf,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// Connect the interactive terminal to a running Tenon server.
    Tui(tui::Options),
    /// Issue or revoke scoped credentials for the run API.
    Token {
        #[command(subcommand)]
        command: auth::tokens::Command,
    },
    /// Issue a single-use five-minute browser credential for this loopback origin.
    LoginCode {
        #[arg(long, default_value = "http://127.0.0.1:7337")]
        origin: String,
    },
    /// Admit a pending run for an existing managed session.
    Run(runs::RunArgs),
    /// Claim and execute one pending text run from the local home.
    Work {
        #[arg(long)]
        run: Option<tenon_core::RunId>,
    },
    /// Request durable cancellation of a run.
    Cancel(runs::ControlArgs),
    /// Recheck an interrupted run and requeue it at the same generation.
    Resume(runs::ControlArgs),
    /// Serve the explicitly enabled MCP tools on stdio.
    Mcp {
        #[command(subcommand)]
        command: runs::McpCommand,
    },

    /// Register and inspect local workspace roots.
    Workspace {
        #[command(subcommand)]
        command: WorkspaceCommand,
    },
    /// Run a turn with an explicitly configured agent.
    Chat {
        #[arg(long)]
        workspace: Option<tenon_core::WorkspaceId>,
        #[arg(long)]
        agent: String,
        #[arg(long)]
        session: Option<tenon_core::SessionId>,
        /// Emit the finalized answer and identifiers as JSON.
        #[arg(long)]
        json: bool,
        /// Stream one JSON object per line, ending with the durable answer.
        #[arg(long, conflicts_with = "json")]
        jsonl: bool,
        message: String,
    },
    /// Branch a session at an exact durable run sequence.
    Fork {
        session: tenon_core::SessionId,
        #[arg(long)]
        source_run: RunId,
        #[arg(long)]
        source_seq: String,
    },
    /// Inspect durable local chat sessions.
    Sessions {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Stage, inspect and activate local WASM components.
    Plugin {
        #[command(subcommand)]
        command: plugins::Command,
    },
    /// Inspect configured model profiles.
    Models {
        #[command(subcommand)]
        command: ModelCommand,
    },
    /// Inspect configured agent profiles.
    Agents {
        #[command(subcommand)]
        command: ProfileCommand,
    },
    /// Manage scheduled workflow admissions.
    Schedule {
        #[command(subcommand)]
        command: schedules::ScheduleCommand,
    },
    /// Serve the local workflow HTTP API using TENON_API_TOKEN.
    Serve {
        /// Exact canonical workspace directories that the HTTP registration endpoint may accept.
        #[arg(long = "workspace-root")]
        workspace_roots: Vec<PathBuf>,
        /// MCP tools to advertise on /v1/mcp. Scoped viewer credentials can only inspect.
        #[arg(long, value_enum, value_delimiter = ',', default_value = "status")]
        mcp_tools: Vec<runs::Enabled>,
        /// Override the configured loopback address. Defaults to 127.0.0.1:7337.
        #[arg(long)]
        bind: Option<std::net::SocketAddr>,
    },
    /// Initialize the local journal.
    Init,
    /// Write a verified SQLite snapshot to a new file.
    Backup { destination: PathBuf },
    /// Restore a verified snapshot into a fresh home.
    Restore { snapshot: PathBuf },
    /// Fence abandoned attempts and classify outstanding effects after runtime loss.
    Recover,
    /// Show the current projection of one run as JSON.
    Inspect { run: RunId },
    /// Check the local journal against its run projections.
    Doctor,
    /// Validate an execution contract before publication.
    Contract {
        #[command(subcommand)]
        command: ContractCommand,
    },
    /// Check the shape and static topology of a workflow.
    Workflow {
        #[command(subcommand)]
        command: WorkflowCommand,
    },
    /// Read a bounded page of committed run events as JSON Lines.
    Replay {
        run: RunId,
        #[arg(long, default_value = "0")]
        after: String,
    },
}

#[derive(Subcommand)]
enum WorkspaceCommand {
    /// Save the selected regular files and return their source run and checkpoint digest.
    Checkpoint {
        id: WorkspaceId,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Compare selected files to a recorded checkpoint.
    Diff {
        id: WorkspaceId,
        #[arg(long)]
        source_run: RunId,
    },
    /// Review or approve an exact file restore.
    Restore {
        #[command(subcommand)]
        command: RestoreFiles,
    },

    Register {
        root: PathBuf,
        #[arg(long)]
        label: String,
    },
    List {
        #[arg(long)]
        after: Option<WorkspaceId>,
    },
    Show {
        id: WorkspaceId,
    },
}

#[derive(Subcommand)]
enum RestoreFiles {
    Preview {
        id: WorkspaceId,
        #[arg(long)]
        source_run: RunId,
    },
    Apply {
        id: WorkspaceId,
        #[arg(long)]
        run: RunId,
        #[arg(long)]
        approve_plan: String,
    },
}

#[derive(Subcommand)]
enum SessionCommand {
    /// Create an empty managed session bound to a registered workspace.
    Create {
        #[arg(long)]
        workspace: tenon_core::WorkspaceId,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// Export the public transcript and frozen lineage as versioned JSON.
    Export {
        id: tenon_core::SessionId,
    },

    List {
        #[arg(long)]
        after: Option<tenon_core::SessionId>,
        #[arg(long, default_value_t = 50, value_parser=clap::value_parser!(u8).range(1..=100))]
        limit: u8,
    },
    Show {
        id: tenon_core::SessionId,
    },
}

#[derive(Subcommand)]
enum ModelCommand {
    List,
    Show {
        id: String,
    },
    /// Query the model catalog or explicitly exercise streamed and structured completions.
    Probe {
        id: String,
        #[arg(long)]
        live: bool,
    },
}

#[derive(Subcommand)]
enum ProfileCommand {
    List,
    Show { id: String },
}

#[derive(Subcommand)]
enum ContractCommand {
    VerifierRevision {
        rules: PathBuf,
    },
    Publish {
        path: PathBuf,
        #[arg(long)]
        rules: PathBuf,
    },
    Validate {
        path: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match execute(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, error)) => {
            eprintln!("{error}");
            ExitCode::from(code)
        }
    }
}

fn execute(mut cli: Cli) -> Result<(), (u8, String)> {
    if let Some(result) = runs::remote(&cli.command) {
        return result;
    }
    if matches!(&cli.command, Command::Catalog(options) if options.server.is_some())
        && let Command::Catalog(options) = cli.command
    {
        return catalog::execute(options, std::path::Path::new("."), None);
    }
    if cli.config.is_none() {
        let path = tenon_runtime::settings::default_path(
            cli.home
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new(".tenon")),
        );
        if path.is_file() {
            cli.config = Some(path);
        }
    }
    let revision = cli
        .config
        .as_deref()
        .map(tenon_runtime::config::ConfigRevision::load)
        .transpose()
        .map_err(|e| (2, e.to_string()))?;
    let home = cli
        .home
        .or_else(|| revision.as_ref().and_then(|r| r.config().data_dir.clone()))
        .unwrap_or_else(|| PathBuf::from(".tenon"));
    let selected = || {
        revision
            .as_ref()
            .map(|revision| revision.config())
            .ok_or_else(|| {
                (
                    2,
                    "select a profile file with --config or TENON_CONFIG".to_owned(),
                )
            })
    };
    let open = || Store::open(&home).map_err(|error| (4, error.to_string()));
    match cli.command {
        Command::Process { command } => process::execute(&home, command)?,
        Command::Catalog(options) => catalog::execute(options, &home, revision)?,
        Command::Delegate { command } => delegation::execute(&home, revision.as_ref(), command)?,
        Command::Tui(options) => tui::launch(options)?,
        Command::Work { run } => {
            let path = cli
                .config
                .ok_or_else(|| (2, "worker requires --config".to_owned()))?;
            let mut store = open()?;
            store.recover_now().map_err(|e| (4, e.to_string()))?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| (1, e.to_string()))?;
            let result = runtime
                .block_on(tenon_runtime::worker::run_one(
                    std::sync::Arc::new(std::sync::Mutex::new(store)),
                    path,
                    run,
                ))
                .map_err(|e| (4, e.to_string()))?;
            print_json(&result)?;
            if let Some(ref view) = result
                && view.state == tenon_protocol::RunState::BlockedUnknown
            {
                return Err((5, "outcome unknown".into()));
            }
            if result.is_some_and(|view| view.state == tenon_protocol::RunState::Failed) {
                return Err((4, "worker attempt failed".into()));
            }
        }
        Command::Run(args) => runs::start(&mut open()?, revision.as_ref(), args)?,
        Command::Cancel(args) => runs::control(&mut open()?, revision.as_ref(), args, false)?,
        Command::Resume(args) => runs::control(&mut open()?, revision.as_ref(), args, true)?,
        Command::Mcp { command } => runs::mcp(&home, revision.as_ref(), command)?,

        Command::Workspace { command } => {
            let mut store = open()?;
            let error = |e: tenon_store::Error| (4, e.to_string());
            match command {
                WorkspaceCommand::Checkpoint { id, paths } => print_json(
                    &tenon_runtime::checkpoints::checkpoint(&mut store, &id, &paths)
                        .map_err(checkpoint_error)?,
                )?,
                WorkspaceCommand::Diff { id, source_run } => print_json(
                    &tenon_runtime::checkpoints::diff(&store, &id, &source_run)
                        .map_err(checkpoint_error)?,
                )?,
                WorkspaceCommand::Restore {
                    command: RestoreFiles::Preview { id, source_run },
                } => print_json(
                    &tenon_runtime::checkpoints::preview(&mut store, &id, &source_run)
                        .map_err(checkpoint_error)?,
                )?,
                WorkspaceCommand::Restore {
                    command:
                        RestoreFiles::Apply {
                            id,
                            run,
                            approve_plan,
                        },
                } => print_json(
                    &tenon_runtime::checkpoints::apply(&mut store, &id, &run, &approve_plan)
                        .map_err(checkpoint_error)?,
                )?,
                WorkspaceCommand::Register { root, label } => {
                    print_json(&store.register_workspace(&root, &label).map_err(error)?)?
                }
                WorkspaceCommand::List { after } => {
                    print_json(&store.workspace_ids(after.as_ref(), 100).map_err(error)?)?
                }
                WorkspaceCommand::Show { id } => {
                    print_json(&store.open_workspace_root(&id).map_err(error)?.0)?
                }
            }
        }
        Command::Chat {
            workspace,
            agent,
            session,
            json,
            jsonl,
            message,
        } => {
            use std::io::Write;
            let config = revision
                .as_ref()
                .ok_or_else(|| (2, "select a profile with --config".to_owned()))?;
            let config_path = cli
                .config
                .as_deref()
                .ok_or_else(|| (2, "missing config path".to_owned()))?;
            let mut store = open()?;
            let mut output = std::io::stdout().lock();
            let mut connected = true;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| (1, error.to_string()))?;
            let emit = |text: &str| {
                if !json && connected {
                    let write = if jsonl {
                        writeln!(
                            output,
                            "{}",
                            serde_json::json!({"type":"text_delta","text":text})
                        )
                    } else {
                        output.write_all(text.as_bytes())
                    };
                    connected = write.and_then(|_| output.flush()).is_ok();
                }
            };
            let answer = match workspace.as_ref() {
                Some(ws) => runtime.block_on(tenon_runtime::chat::chat_in_workspace(
                    &mut store,
                    config,
                    tenon_runtime::chat::WorkspaceChat {
                        workspace: ws,
                        session: session.as_ref(),
                        agent: &agent,
                        input: &message,
                    },
                    emit,
                )),
                None => runtime.block_on(tenon_runtime::chat::chat(
                    &mut store,
                    config_path,
                    config,
                    &agent,
                    session.as_ref(),
                    &message,
                    emit,
                )),
            }
            .map_err(|err| (err.exit_code(), err.to_string()))?;
            if json {
                print_json(&answer)?;
            } else {
                if !connected {
                    return Err((
                        4,
                        format!("output disconnected; completed run {}", answer.run.as_str()),
                    ));
                }
                if jsonl {
                    writeln!(
                        output,
                        "{}",
                        serde_json::json!({"type":"final","answer":answer})
                    )
                    .and_then(|_| output.flush())
                    .map_err(|err| (4, err.to_string()))?;
                    return Ok(());
                }
                writeln!(output).map_err(|err| (4, err.to_string()))?;
                eprintln!(
                    "session {}  run {}",
                    answer.session.as_str(),
                    answer.run.as_str()
                );
            }
        }
        Command::Fork {
            session,
            source_run,
            source_seq,
        } => {
            let seq = source_seq
                .try_into()
                .map_err(|reason: &str| (2, reason.to_owned()))?;
            let fork = tenon_runtime::chat::fork(&mut open()?, &session, &source_run, seq)
                .map_err(|err| (err.exit_code(), err.to_string()))?;
            print_json(&fork)?;
        }
        Command::Sessions { command } => {
            let mut store = open()?;
            match command {
                SessionCommand::Create {
                    workspace,
                    title,
                    idempotency_key,
                } => runs::create(
                    &mut store,
                    revision.as_ref(),
                    workspace,
                    title,
                    idempotency_key,
                )?,
                SessionCommand::List { after, limit } => print_json(
                    &store
                        .list_chat_sessions(after.as_ref(), limit)
                        .map_err(|err| (4, err.to_string()))?,
                )?,
                SessionCommand::Export { id } => print_json(
                    &tenon_runtime::chat::export(&store, &id)
                        .map_err(|err| (err.exit_code(), err.to_string()))?,
                )?,
                SessionCommand::Show { id } => print_json(
                    &tenon_runtime::chat::history(&store, &id)
                        .map_err(|err| (err.exit_code(), err.to_string()))?,
                )?,
            }
        }
        Command::Plugin { command } => plugins::execute(&mut open()?, command)?,
        Command::Models { command } => {
            let models = &selected()?.models;
            match command {
                ModelCommand::Probe { id, live } => {
                    let model = models
                        .get(&id)
                        .ok_or_else(|| (2, "unknown model profile".to_owned()))?;
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| (4, e.to_string()))?;
                    let report = if live {
                        runtime.block_on(tenon_runtime::diagnostics::live_probe(&id, model))?
                    } else {
                        runtime.block_on(tenon_runtime::diagnostics::probe(model))?
                    };
                    print_json(&report)?;
                }
                ModelCommand::List => print_json(&models.keys().collect::<Vec<_>>())?,
                ModelCommand::Show { id } => {
                    let model = models
                        .get(&id)
                        .ok_or_else(|| (2, "unknown model profile".into()))?;
                    print_json(
                        &serde_json::json!({"id":id,"kind":model.kind,"model":model.model,"tools":model.tools}),
                    )?;
                }
            }
        }
        Command::Agents { command } => {
            let agents = &selected()?.agents;
            match command {
                ProfileCommand::List => print_json(&agents.keys().collect::<Vec<_>>())?,
                ProfileCommand::Show { id } => print_json(
                    agents
                        .get(&id)
                        .ok_or_else(|| (2, "unknown agent profile".into()))?,
                )?,
            }
        }
        Command::Schedule { command } => schedules::execute(command, &home, revision.as_ref())?,
        Command::Serve {
            bind,
            mcp_tools,
            workspace_roots,
        } => http::serve(&home, bind, revision, mcp_tools, workspace_roots)?,
        Command::Token { command } => auth::tokens::execute(&home, command)?,
        Command::LoginCode { origin } => {
            println!("{}", auth::issue(&home, &origin)?);
        }
        Command::Init => {
            let store = open()?;
            let owner = store.owner_id().map_err(|e| (4, e.to_string()))?;
            auth::initialize(&home, &owner)?;
            auth::owner(&home)?;
            if cli.config.is_none() {
                tenon_runtime::settings::ensure_default(&home).map_err(|e| (4, e.to_string()))?;
            }
        }
        Command::Backup { destination } => {
            Store::backup_home(&home, &destination).map_err(|error| (4, error.to_string()))?;
        }
        Command::Restore { snapshot } => {
            Store::restore(&snapshot, &home).map_err(|error| (4, error.to_string()))?
        }
        Command::Reconcile {
            run,
            expected_seq,
            effect,
            seal,
            disposition,
            evidence,
            idempotency_key,
        } => {
            use tenon_store::adjudication::{Adjudication, Evidence};
            let proof: Evidence = serde_json::from_value(
                tenon_protocol::json::parse_strict(&read_definition_bytes(&evidence)?)
                    .map_err(|e| (2, e.to_string()))?,
            )
            .map_err(|e| (2, e.to_string()))?;
            let body = Adjudication {
                expected_seq: expected_seq.try_into().map_err(|e: &str| (2, e.into()))?,
                effect_id: effect,
                seal,
                disposition: serde_json::from_value(serde_json::json!(disposition))
                    .map_err(|e| (2, e.to_string()))?,
                evidence_ref: proof.digest().map_err(|e| (2, e.to_string()))?,
                evidence: Some(proof),
            };
            let mut store = open()?;
            let auth = tenon_runtime::runs::Authority::local(&store)
                .map_err(|e| (e.exit_code(), e.to_string()))?;
            let result = store
                .adjudicate(
                    &auth,
                    &run,
                    &body,
                    &idempotency_key.unwrap_or_else(tenon_runtime::runs::request_key),
                )
                .map_err(|e| (e.exit_code(), e.to_string()))?;
            print_json(&result)?;
        }
        Command::Recover => {
            let report = open()?
                .recover_now()
                .map_err(|error| (4, error.to_string()))?;
            println!(
                "{}",
                serde_json::to_string(&report).map_err(|error| (1, error.to_string()))?
            );
            if report.quarantined != 0 {
                return Err((5, "quarantined runs require reconciliation".to_owned()));
            }
        }
        Command::Inspect { run } => {
            let state = open()?
                .run_projection(&run)
                .map_err(|error| (4, error.to_string()))?;
            if state.state.is_none() {
                return Err((2, "unknown run".to_owned()));
            }
            println!(
                "{}",
                serde_json::json!({"id":run, "state":state.state, "last_seq":state.last_seq,
                "generation":state.generation, "cancel_requested":state.cancel_requested, "attempt_active":state.attempt_active})
            );
        }
        Command::Doctor => {
            open()?
                .verify_projections()
                .map_err(|error| (4, error.to_string()))?;
            print_json(&tenon_runtime::diagnostics::report(revision.as_ref()))?;
        }
        Command::Contract {
            command: ContractCommand::VerifierRevision { rules },
        } => {
            let revision =
                tenon_runtime::contracts::verifier_revision(&read_definition_bytes(&rules)?)
                    .map_err(|e| (2, e.to_string()))?;
            print_json(&serde_json::json!({"verifier_revision":revision}))?;
        }
        Command::Contract {
            command: ContractCommand::Publish { path, rules },
        } => {
            print_json(
                &tenon_runtime::contracts::publish(
                    &mut open()?,
                    &read_definition_bytes(&path)?,
                    &read_definition_bytes(&rules)?,
                )
                .map_err(|e| (2, e.to_string()))?,
            )?;
        }
        Command::Contract {
            command: ContractCommand::Validate { path },
        } => {
            let definition = read_definition(&path)?;
            tenon_kernel::contract::validate(&definition).map_err(|e| (2, e.to_string()))?;
            println!("{}", serde_json::json!({"valid":true}));
        }
        Command::Workflow { command } => workflows::execute(command, &home, revision.as_ref())?,
        Command::Replay { run, after } => {
            let cursor = after
                .try_into()
                .map_err(|reason: &str| (2, reason.to_owned()))?;
            let events = open()?
                .events_after(&run, cursor, 1000)
                .map_err(|error| (4, error.to_string()))?;
            for event in events {
                println!(
                    "{}",
                    serde_json::to_string(&event).map_err(|error| (1, error.to_string()))?
                );
            }
        }
    }
    Ok(())
}

fn read_definition<T: serde::de::DeserializeOwned>(
    path: &std::path::Path,
) -> Result<T, (u8, String)> {
    let bytes = read_definition_bytes(path)?;
    serde_json::from_slice(&bytes).map_err(|error| (2, error.to_string()))
}

fn read_definition_bytes(path: &std::path::Path) -> Result<Vec<u8>, (u8, String)> {
    use std::io::Read;
    const MAX_BYTES: usize = 4 * 1024 * 1024;
    let file = std::fs::File::open(path).map_err(|error| (4, error.to_string()))?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| (4, error.to_string()))?;
    if bytes.len() > MAX_BYTES {
        return Err((2, "definition exceeds 4 MiB".to_owned()));
    }
    Ok(bytes)
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<(), (u8, String)> {
    println!(
        "{}",
        serde_json::to_string(value).map_err(|e| (1, e.to_string()))?
    );
    Ok(())
}

fn checkpoint_error(err: tenon_runtime::checkpoints::Error) -> (u8, String) {
    use tenon_runtime::checkpoints::Error;
    let code = match err {
        Error::Invalid(_) | Error::Seal(_) => 2,
        Error::Conflict => 3,
        Error::Unknown(_) => 5,
        _ => 4,
    };
    (code, err.to_string())
}
