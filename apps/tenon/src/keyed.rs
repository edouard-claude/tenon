use clap::Subcommand;
use tenon_core::{SessionId, WorkspaceId};
use tenon_runtime::{config::ConfigRevision, keyed_admission as service, plugin_tools::Decision};
use tenon_store::{
    Store,
    runs::{RunError, StartRun},
};

#[derive(Subcommand)]
pub(super) enum Command {
    Prepare {
        #[arg(long)]
        workspace: WorkspaceId,
        #[arg(long)]
        session: SessionId,
        #[arg(long)]
        agent: String,
        #[arg(long, default_value_t = 300)]
        ttl_seconds: u32,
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
    /// Compare the immutable upstream receipt with its original claim and 24-hour response cache.
    Probe {
        seal: String,
        #[arg(long)]
        receipt: Option<String>,
    },
    Status {
        seal: String,
    },
}
pub(super) fn execute(
    home: &std::path::Path,
    cfg: Option<&ConfigRevision>,
    command: Command,
) -> Result<(), (u8, String)> {
    let error = |e: RunError| (e.exit_code(), e.to_string());
    let mut db = Store::open(home).map_err(|e| error(e.into()))?;
    let config = || cfg.ok_or_else(|| (2, "local admission requires a configuration".to_owned()));
    let value=match command {
        Command::Prepare{workspace,session,agent,ttl_seconds,input}=>service::prepare(&mut db,config()?,&workspace,StartRun{session_id:session,agent,input,contract_revision:None},ttl_seconds),
        Command::Grant{seal}=>service::decide(&mut db,config()?,&seal,Decision::Grant),
        Command::Deny{seal}=>service::decide(&mut db,config()?,&seal,Decision::Deny),
        Command::Revoke{seal}=>service::decide(&mut db,config()?,&seal,Decision::Revoke),
        Command::Dispatch{seal}=>service::dispatch(&mut db,config()?,&seal),
        Command::Probe{seal,receipt}=>service::probe(&mut db,config()?,&seal,receipt.as_deref()),
        Command::Status{seal}=>{
            let seal=service::read(&db,&seal).map_err(error)?;
            Ok(serde_json::json!({"effect":seal.effect(),"transition":db.sealed_effect_state(&seal).map_err(|e|error(e.into()))?}))
        }
    }.map_err(error)?;
    crate::print_json(&value)
}
