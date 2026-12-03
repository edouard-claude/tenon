use clap::Subcommand;
use std::path::PathBuf;
use tenon_runtime::mcp_tools;
use tenon_store::Store;
#[derive(Subcommand)]
pub(super) enum Commands {
    /// Approve a local definition for conditional selection by the owner API.
    ApproveProfile {
        name: String,
        definition: PathBuf,
    },
    /// Withdraw a local approval and revoke its matching active connection.
    ForgetProfile {
        name: String,
        revision: String,
    },
    Register {
        name: String,
        definition: PathBuf,
        #[arg(long)]
        expected_epoch: Option<String>,
    },
    List {
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u8,
    },
    Show {
        name: String,
    },
    Discover {
        name: String,
    },
    Tools {
        name: String,
    },
    Revoke {
        name: String,
        #[arg(long)]
        expected_epoch: String,
    },
}
fn error(e: tenon_store::Error) -> (u8, String) {
    match e {
        tenon_store::Error::Invalid => (2, "invalid MCP registration or missing catalog".into()),
        tenon_store::Error::Stale => (3, "connection revoked or registration changed".into()),
        _ => (4, "MCP registry unavailable".into()),
    }
}
fn local_definition(path: &std::path::Path) -> Result<tenon_store::mcp::Definition, (u8, String)> {
    let bytes = crate::read_definition_bytes(path)?;
    let value = tenon_protocol::json::parse_strict(&bytes)
        .map_err(|_| (2, "invalid MCP definition JSON".into()))?;
    serde_json::from_value(value).map_err(|_| (2, "invalid MCP connection definition".into()))
}
pub(super) fn execute(home: &std::path::Path, command: Commands) -> Result<(), (u8, String)> {
    let mut db = Store::open(home).map_err(error)?;
    match command {
        Commands::ApproveProfile { name, definition } => {
            let body = local_definition(&definition)?;
            crate::print_json(
                &serde_json::json!({"name":name,"revision":db.approve_mcp_profile(&name,&body).map_err(error)?}),
            )
        }
        Commands::ForgetProfile { name, revision } => {
            db.forget_mcp_profile(&name, &revision).map_err(error)?;
            crate::print_json(
                &serde_json::json!({"name":name,"revision":revision,"approved":false}),
            )
        }
        Commands::Register {
            name,
            definition,
            expected_epoch,
        } => {
            let body = local_definition(&definition)?;
            crate::print_json(
                &db.mcp_register(&name, &body, expected_epoch.as_deref())
                    .map_err(error)?,
            )
        }
        Commands::List { after, limit } => {
            crate::print_json(&db.mcp_list(after.as_deref(), limit).map_err(error)?)
        }
        Commands::Show { name } => {
            crate::print_json(&db.mcp_connection(&name).map_err(error)?.info)
        }
        Commands::Tools { name } => crate::print_json(&db.mcp_catalog(&name).map_err(error)?),
        Commands::Revoke {
            name,
            expected_epoch,
        } => crate::print_json(&db.mcp_revoke(&name, &expected_epoch).map_err(error)?),
        Commands::Discover { name } => {
            let peer = db.mcp_connection(&name).map_err(error)?;
            if !peer.info.enabled {
                return Err((3, "connection revoked".into()));
            }
            drop(db);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| (4, "cannot initialize MCP runtime".into()))?;
            let tools = runtime
                .block_on(mcp_tools::discover(&name, peer.definition))
                .map_err(|e| (e.exit_code(), e.to_string()))?;
            let mut db = Store::open(home).map_err(error)?;
            crate::print_json(&db.mcp_publish(&peer.info, &tools).map_err(error)?)
        }
    }
}
#[derive(Subcommand)]
pub(super) enum ToolCommand {
    Prepare {
        #[arg(long)]
        workspace: tenon_core::WorkspaceId,
        #[arg(long)]
        connection: String,
        #[arg(long)]
        tool: String,
        #[arg(long)]
        input: PathBuf,
        #[arg(long, default_value_t = 300)]
        ttl_seconds: u32,
    },
    Grant {
        seal: String,
    },
    Deny {
        seal: String,
    },
    Revoke {
        seal: String,
    },
    Status {
        seal: String,
    },
    Dispatch {
        seal: String,
    },
}
pub(super) fn tool(home: &std::path::Path, command: ToolCommand) -> Result<(), (u8, String)> {
    use tenon_runtime::plugin_tools::Decision;
    let mut db = Store::open(home).map_err(error)?;
    if let ToolCommand::Status { seal } | ToolCommand::Dispatch { seal } = &command {
        mcp_tools::recover_abandoned_dispatch(&mut db, seal)
            .map_err(|e| (e.exit_code(), e.to_string()))?;
    }
    let value = match command {
        ToolCommand::Prepare {
            workspace,
            connection,
            tool,
            input,
            ttl_seconds,
        } => {
            let bytes = crate::read_definition_bytes(&input)?;
            mcp_tools::prepare(&mut db, &workspace, &connection, &tool, &bytes, ttl_seconds)
        }
        ToolCommand::Grant { seal } => mcp_tools::decide(&mut db, &seal, Decision::Grant),
        ToolCommand::Deny { seal } => mcp_tools::decide(&mut db, &seal, Decision::Deny),
        ToolCommand::Revoke { seal } => mcp_tools::decide(&mut db, &seal, Decision::Revoke),
        ToolCommand::Status { seal } => mcp_tools::status(&db, &seal),
        ToolCommand::Dispatch { seal } => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| (4, "cannot initialize MCP runtime".into()))?;
            runtime.block_on(mcp_tools::dispatch(&std::sync::Mutex::new(db), &seal))
        }
    }
    .map_err(|e| (e.exit_code(), e.to_string()))?;
    crate::print_json(&value)
}
