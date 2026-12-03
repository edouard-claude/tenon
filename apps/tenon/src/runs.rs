use clap::{Args, Subcommand, ValueEnum};
use tenon_core::{RunId, SessionId, WorkspaceId};
use tenon_mcp::{Limits, Server, Tool};
use tenon_runtime::{
    config::ConfigRevision,
    runs::{Authority, RunError, RunService, StartRun, StartSession, request_key},
};
use tenon_store::Store;

#[derive(Args)]
pub(super) struct RunArgs {
    /// Connect to this running service using TENON_API_TOKEN.
    #[arg(long, visible_alias = "origin", env = "TENON_ORIGIN")]
    server: Option<String>,
    #[arg(long)]
    session: SessionId,
    #[arg(long)]
    agent: String,
    #[arg(long)]
    idempotency_key: Option<String>,
    input: String,
}
#[derive(Args)]
pub(super) struct ControlArgs {
    /// Connect to this running service using TENON_API_TOKEN.
    #[arg(long, visible_alias = "origin", env = "TENON_ORIGIN")]
    server: Option<String>,
    run: RunId,
    #[arg(long)]
    expected_seq: Option<String>,
    #[arg(long)]
    idempotency_key: Option<String>,
}
#[derive(Subcommand)]
pub(super) enum McpCommand {
    /// Admit a run using the local Tenon adapter with a durable 24-hour keyed receipt.
    LocalAdmission {
        #[command(subcommand)]
        command: crate::keyed::Command,
    },
    /// Propose and dispatch one explicitly approved upstream tool call.
    Tool {
        #[command(subcommand)]
        command: crate::mcp_connections::ToolCommand,
    },
    /// Register and discover explicitly configured upstream peers.
    Connections {
        #[command(subcommand)]
        command: crate::mcp_connections::Commands,
    },
    /// Serve one local-owner connection until stdin closes.
    Serve {
        #[arg(long, value_enum, default_value = "status", value_delimiter = ',')]
        tools: Vec<Enabled>,
        #[arg(long)]
        workspace: Option<WorkspaceId>,
        #[arg(long,default_value="stdio",value_parser=["stdio"])]
        transport: String,
    },
}
#[derive(ValueEnum, Clone, Copy)]
pub(super) enum Enabled {
    Start,
    Status,
    Cancel,
}
type CliResult = Result<(), (u8, String)>;
fn error(e: RunError) -> (u8, String) {
    (e.exit_code(), e.to_string())
}

impl RunArgs {
    fn request(&self) -> StartRun {
        StartRun {
            session_id: self.session.clone(),
            agent: self.agent.clone(),
            input: self.input.clone(),
            contract_revision: None,
        }
    }
}
pub(super) fn start(store: &mut Store, cfg: Option<&ConfigRevision>, args: RunArgs) -> CliResult {
    let auth = Authority::local(store).map_err(error)?;
    let mut service = RunService::new(store, &auth, cfg);
    let view = service
        .start_run(
            args.request(),
            &args.idempotency_key.unwrap_or_else(request_key),
        )
        .map_err(error)?;
    super::print_json(&view)
}

enum Remote<'a> {
    Start(&'a RunArgs),
    Control(&'a ControlArgs, bool),
}
fn client_error(e: tenon_sdk::Error) -> (u8, String) {
    use tenon_sdk::Error;
    let exit = match &e {
        Error::Service { code, .. } if code == "outcome_unknown" => 5,
        Error::Service { code, .. } if code == "internal" => 1,
        Error::Service {
            status: 401 | 403, ..
        } => 3,
        Error::Protocol
        | Error::Service {
            status: 400 | 404 | 413 | 415 | 422 | 428,
            ..
        } => 2,
        _ => 4,
    };
    (exit, e.to_string())
}
/// Select the remote path before resolving local configuration or opening the home.
pub(super) fn remote(command: &super::Command) -> Option<CliResult> {
    let (origin, operation) = match command {
        super::Command::Run(a) => (a.server.as_deref()?, Remote::Start(a)),
        super::Command::Cancel(a) => (a.server.as_deref()?, Remote::Control(a, false)),
        super::Command::Resume(a) => (a.server.as_deref()?, Remote::Control(a, true)),
        _ => return None,
    };
    Some(remote_operation(origin, operation))
}
fn remote_operation(origin: &str, operation: Remote<'_>) -> CliResult {
    let token = std::env::var("TENON_API_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (3, "Set TENON_API_TOKEN for this server".to_owned()))?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| (4, e.to_string()))?;
    rt.block_on(async {
        let client = tenon_sdk::Client::remote(origin, &token)
            .await
            .map_err(client_error)?;
        let view = match operation {
            Remote::Start(a) => {
                client
                    .admit_run(
                        a.request(),
                        &a.idempotency_key.clone().unwrap_or_else(request_key),
                    )
                    .await
            }
            Remote::Control(a, resume) => {
                let handle = client.run(a.run.clone());
                let seq = match &a.expected_seq {
                    Some(seq) => seq
                        .clone()
                        .try_into()
                        .map_err(|e: &str| (2, e.to_owned()))?,
                    None => handle.status().await.map_err(client_error)?.last_seq,
                };
                let key = a.idempotency_key.clone().unwrap_or_else(request_key);
                if resume {
                    handle.resume(seq, &key).await
                } else {
                    handle.cancel(seq, &key).await
                }
            }
        }
        .map_err(client_error)?;
        super::print_json(&view)
    })
}
pub(super) fn create(
    store: &mut Store,
    cfg: Option<&ConfigRevision>,
    workspace: WorkspaceId,
    title: Option<String>,
    key: Option<String>,
) -> CliResult {
    let auth = Authority::local(store).map_err(error)?;
    let mut service = RunService::new(store, &auth, cfg);
    let view = service
        .start_session(
            StartSession {
                workspace_id: workspace,
                title,
            },
            &key.unwrap_or_else(request_key),
        )
        .map_err(error)?;
    super::print_json(&view)
}
pub(super) fn control(
    store: &mut Store,
    cfg: Option<&ConfigRevision>,
    args: ControlArgs,
    resume: bool,
) -> CliResult {
    let auth = Authority::local(store).map_err(error)?;
    let mut service = RunService::new(store, &auth, cfg);
    let expected = match args.expected_seq {
        Some(seq) => seq.try_into().map_err(|e: &str| (2, e.to_owned()))?,
        None => service.status(&args.run).map_err(error)?.last_seq,
    };
    let key = args.idempotency_key.unwrap_or_else(request_key);
    let view = if resume {
        service.resume(&args.run, expected, &key)
    } else {
        service.cancel(&args.run, expected, &key)
    }
    .map_err(error)?;
    super::print_json(&view)
}
pub(super) fn mcp(
    home: &std::path::Path,
    cfg: Option<&ConfigRevision>,
    cmd: McpCommand,
) -> CliResult {
    let (tools, workspace) = match cmd {
        McpCommand::LocalAdmission { command } => return crate::keyed::execute(home, cfg, command),
        McpCommand::Serve {
            tools,
            workspace,
            transport: _,
        } => (tools, workspace),
        McpCommand::Tool { command } => return crate::mcp_connections::tool(home, command),
        McpCommand::Connections { command } => {
            return crate::mcp_connections::execute(home, command);
        }
    };
    let mut store = Store::open(home).map_err(|e| (4, e.to_string()))?;
    let mut auth = Authority::local(&store).map_err(error)?;
    auth.workspace = workspace;
    if tools.iter().any(|t| matches!(t, Enabled::Start)) && cfg.is_none() {
        return Err((2, "MCP start requires an agent configuration".into()));
    }
    let enabled = tools.into_iter().map(|t| match t {
        Enabled::Start => Tool::Start,
        Enabled::Status => Tool::Status,
        Enabled::Cancel => Tool::Cancel,
    });
    let mut server = Server::new(
        RunService::new(&mut store, &auth, cfg),
        enabled,
        3,
        Limits::default(),
    )
    .map_err(|e| (2, e.to_string()))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| (1, e.to_string()))?;
    runtime
        .block_on(server.serve(
            tokio::io::BufReader::new(tokio::io::stdin()),
            tokio::io::stdout(),
        ))
        .map_err(|e| (4, e.to_string()))
}
