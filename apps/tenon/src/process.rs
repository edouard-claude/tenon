use clap::Subcommand;
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};
use tenon_core::WorkspaceId;
use tenon_runtime::{plugin_tools::Decision, process as service};
use tenon_store::Store;
#[derive(Subcommand)]
pub(super) enum Command {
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
    Disable {
        name: String,
        #[arg(long)]
        expected_epoch: String,
    },
    Prepare {
        #[arg(long)]
        command: String,
        #[arg(long)]
        workspace: WorkspaceId,
        #[arg(long, default_value = ".")]
        cwd: String,
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u32,
        #[arg(long, default_value_t = 300)]
        ttl_seconds: u32,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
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
    Dispatch {
        seal: String,
    },
    Status {
        seal: String,
    },
}
pub(super) fn execute(home: &Path, cmd: Command) -> Result<(), (u8, String)> {
    let error = |e: service::Error| (e.exit_code(), e.to_string());
    let err = |e: tenon_store::Error| error(e.into());
    let mut store = Store::open(home).map_err(err)?;
    let value = match cmd {
        Command::Register { name, definition, expected_epoch } => {
            let bytes = crate::read_definition_bytes(&definition)?;
            let profile = tenon_protocol::json::parse_strict(&bytes)
                .and_then(serde_json::from_value)
                .map_err(|_| (2, "invalid command profile".into()))?;
            let registration = store.register_command(&name, &profile, expected_epoch.as_deref()).map_err(err)?;
            return crate::print_json(&registration);
        }
        Command::List { after, limit } => {
            return crate::print_json(&store.commands(after.as_deref(), limit).map_err(err)?);
        }
        Command::Show { name } => {
            let info = store.command(&name).map_err(err)?;
            let bytes = store.read_artifact(&info.revision).map_err(err)?;
            let body: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|_| (4, "corrupt command profile".into()))?;
            return crate::print_json(&serde_json::json!({"registration":info,"profile":body}));
        }
        Command::Disable { name, expected_epoch } => {
            return crate::print_json(&store.revoke_command(&name, &expected_epoch).map_err(err)?);
        }
        Command::Prepare { command, workspace, cwd, timeout_ms, ttl_seconds, argv } =>
            service::prepare(&mut store, service::Proposal {
                workspace: &workspace, command: &command, cwd: &cwd, argv: &argv, timeout_ms, ttl_seconds,
            }),
        Command::Grant { seal } => service::decide(&mut store, &seal, Decision::Grant),
        Command::Deny { seal } => service::decide(&mut store, &seal, Decision::Deny),
        Command::Revoke { seal } => service::decide(&mut store, &seal, Decision::Revoke),
        Command::Status { seal } => service::status(&store, &seal),
        Command::Dispatch { seal } => {
            let status = service::status(&store, &seal).map_err(error)?;
            let run = serde_json::from_value(status["effect"]["run_id"].clone())
                .map_err(|_| (2, "invalid command seal".into()))?;
            let store = Mutex::new(store);
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()
                .map_err(|_| (4, "runtime unavailable".into()))?;
            runtime.block_on(async {
                let work = service::dispatch(&store, &seal);
                tokio::pin!(work);
                tokio::select! {
                    result = &mut work => result,
                    signal = tokio::signal::ctrl_c() => {
                        if signal.is_ok() {
                            use tenon_store::runs::{Authority, Control, ControlRequest};
                            let mut db = store.lock().map_err(|_| service::Error::Failed)?;
                            let auth = Authority::local(&db).map_err(|_| service::Error::Denied)?;
                            let projection = db.run_projection(&run)?;
                            let key = tenon_runtime::runs::request_key();
                            let request = ControlRequest { action: Control::Cancel, expected: projection.last_seq, key: &key, config: None, queue_limit: 1 };
                            db.control_run(&auth, &run, request).map_err(|_| service::Error::Denied)?;
                        }
                        work.await
                    }
                }
            })
        }
    }.map_err(error)?;
    crate::print_json(&value)
}
