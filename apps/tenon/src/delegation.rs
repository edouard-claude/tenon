use clap::Subcommand;
use tenon_core::WorkspaceId;
use tenon_runtime::{config::ConfigRevision, delegation as service, plugin_tools::Decision};
use tenon_store::Store;
#[derive(Subcommand)]
pub(super) enum Command {
    Prepare {
        #[arg(long)]
        workspace: WorkspaceId,
        #[arg(long)]
        profile: String,
        #[arg(long)]
        companion: String,
        #[arg(long)]
        port: u16,
        #[arg(long, default_value_t = 60)]
        wall_seconds: u32,
        #[arg(long = "file")]
        files: Vec<String>,
        input: String,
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
pub(super) fn execute(
    home: &std::path::Path,
    cfg: Option<&ConfigRevision>,
    cmd: Command,
) -> Result<(), (u8, String)> {
    let cfg = || cfg.ok_or_else(|| (2, "select a Codex profile file with --config".into()));
    let mut db = Store::open(home).map_err(|e| (4, e.to_string()))?;
    let value = match cmd {
        Command::Prepare {
            workspace,
            profile,
            companion,
            port,
            wall_seconds,
            files,
            input,
        } => service::prepare(
            &mut db,
            cfg()?,
            service::Proposal {
                workspace: &workspace,
                profile: &profile,
                input: &input,
                files: &files,
                companion_id: &companion,
                port,
                wall_seconds,
            },
        ),
        Command::Grant { seal } => service::decide(&mut db, &seal, Decision::Grant),
        Command::Deny { seal } => service::decide(&mut db, &seal, Decision::Deny),
        Command::Revoke { seal } => service::decide(&mut db, &seal, Decision::Revoke),
        Command::Status { seal } => service::status(&db, &seal),
        Command::Dispatch { seal } => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| (4, "runtime unavailable".into()))?;
            rt.block_on(service::dispatch(&std::sync::Mutex::new(db), cfg()?, &seal))
        }
    }
    .map_err(|e| (e.exit_code(), e.to_string()))?;
    crate::print_json(&value)
}
