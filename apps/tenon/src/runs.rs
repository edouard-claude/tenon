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
    run: RunId,
    #[arg(long)]
    expected_seq: Option<String>,
    #[arg(long)]
    idempotency_key: Option<String>,
}
#[derive(Subcommand)]
pub(super) enum McpCommand {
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

pub(super) fn start(store: &mut Store, cfg: Option<&ConfigRevision>, args: RunArgs) -> CliResult {
    let auth = Authority::local(store).map_err(error)?;
    let mut service = RunService::new(store, &auth, cfg);
    let view = service
        .start_run(
            StartRun {
                session_id: args.session,
                agent: args.agent,
                input: args.input,
                contract_revision: None,
            },
            &args.idempotency_key.unwrap_or_else(request_key),
        )
        .map_err(error)?;
    super::print_json(&view)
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
