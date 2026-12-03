use clap::Subcommand;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};
use tenon_mcp::{
    Connection, Limits, Peer, RemoteTool,
    http::{HttpConnection, HttpPeer},
};
use tenon_store::{Store, mcp::Definition};

#[derive(Subcommand)]
pub(super) enum Commands {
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
fn catalog(entries: &BTreeMap<String, RemoteTool>) -> Value {
    Value::Array(entries.values().map(|entry|json!({"name":entry.qualified_name,"revision":entry.revision,"descriptor":entry.descriptor})).collect())
}
async fn discover(name: &str, definition: Definition) -> Result<Value, (u8, String)> {
    let limits = Limits::default();
    let failed = |e: tenon_mcp::Error| (4, e.to_string());
    match definition {
        Definition::Stdio { command, args } => {
            let cwd = tempfile::tempdir()
                .map_err(|_| (4, "cannot create isolated MCP working directory".into()))?;
            let mut peer = Peer::connect(Connection {
                name: name.into(),
                executable: command.into(),
                cwd: cwd.path().into(),
                args: args.into_iter().map(Into::into).collect(),
                environment: BTreeMap::new(),
                limits,
            })
            .await
            .map_err(failed)?;
            let result = peer.discover().await.map(catalog);
            let shutdown = peer.shutdown().await;
            let tools = result.map_err(failed)?;
            shutdown.map_err(failed)?;
            Ok(tools)
        }
        Definition::StreamableHttp { url, secret_ref } => {
            let bearer = match secret_ref {
                Some(reference) => {
                    std::env::var(format!("TENON_SECRET_{}", reference.to_ascii_uppercase()))
                        .ok()
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| (3, "missing MCP credential".into()))?
                }
                None => String::new(),
            };
            let mut peer = HttpPeer::connect(HttpConnection {
                name: name.into(),
                endpoint: url
                    .parse()
                    .map_err(|_| (2, "invalid MCP endpoint".into()))?,
                bearer,
                limits,
            })
            .await
            .map_err(failed)?;
            let result = peer.discover().await.map(catalog);
            let shutdown = peer.shutdown().await;
            let tools = result.map_err(failed)?;
            shutdown.map_err(failed)?;
            Ok(tools)
        }
    }
}
pub(super) fn execute(home: &std::path::Path, command: Commands) -> Result<(), (u8, String)> {
    let mut db = Store::open(home).map_err(error)?;
    match command {
        Commands::Register {
            name,
            definition,
            expected_epoch,
        } => {
            let bytes = crate::read_definition_bytes(&definition)?;
            let value = tenon_protocol::json::parse_strict(&bytes)
                .map_err(|_| (2, "invalid MCP definition JSON".into()))?;
            let body = serde_json::from_value(value)
                .map_err(|_| (2, "invalid MCP connection definition".into()))?;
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
            let tools = runtime.block_on(discover(&name, peer.definition))?;
            let mut db = Store::open(home).map_err(error)?;
            crate::print_json(&db.mcp_publish(&peer.info, &tools).map_err(error)?)
        }
    }
}
