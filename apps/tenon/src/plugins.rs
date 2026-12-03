use clap::Subcommand;
use rustix::fs::{Mode, OFlags};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};
use tenon_core::WorkspaceId;
use tenon_plugin::Plugin;
use tenon_protocol::json;
use tenon_runtime::plugin_tools::{self, Decision};
use tenon_store::{MAX_ARTIFACT_BYTES, Store};

#[derive(Subcommand)]
pub enum Command {
    /// Prepare a sealed local tool call for explicit owner approval.
    Prepare {
        id: String,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        workspace: WorkspaceId,
        #[arg(long)]
        operation: String,
        #[arg(long)]
        input_json: String,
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
    Dispatch {
        seal: String,
    },
    Status {
        seal: String,
    },
    /// Approve this local component revision without changing the staged or active plugin.
    ApproveRevision {
        directory: PathBuf,
    },
    /// Stage manifest.json and component.wasm from the selected local directory.
    Install {
        directory: PathBuf,
    },
    List {
        #[arg(long, default_value = "")]
        after: String,
    },
    Show {
        id: String,
        #[arg(long)]
        revision: Option<String>,
    },
    Enable {
        id: String,
        #[arg(long)]
        revision: String,
    },
    Disable {
        id: String,
        #[arg(long)]
        revision: String,
    },
}

fn read_local(directory: &File, name: &str, limit: usize) -> Result<Vec<u8>, (u8, String)> {
    let error = |e: std::io::Error| (4, e.to_string());
    let fd = rustix::fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|e| error(e.into()))?;
    let file = File::from(fd);
    let meta = file.metadata().map_err(error)?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return Err((2, "invalid or oversized plugin file".into()));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() > limit {
        return Err((2, "oversized plugin file".into()));
    }
    Ok(bytes)
}

fn install(store: &mut Store, path: &Path, approve_only: bool) -> Result<(), (u8, String)> {
    let dir = File::from(
        rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|e| (4, e.to_string()))?,
    );
    let manifest = read_local(&dir, "manifest.json", 1 << 20)?;
    let bytes = read_local(&dir, "component.wasm", MAX_ARTIFACT_BYTES)?;
    let plugin =
        Plugin::stage(&manifest, &bytes, plugin_tools::CEILING).map_err(|e| (2, e.to_string()))?;
    let canonical = json::parse_strict(&manifest)
        .and_then(|value| json::canonical(&value))
        .map_err(|e| (2, e.to_string()))?;
    let store_error = |e: tenon_store::Error| (4, e.to_string());
    let component = store
        .put_artifact("application/wasm", &bytes)
        .map_err(store_error)?;
    let manifest = store
        .put_artifact("application/json", &canonical)
        .map_err(store_error)?;
    if approve_only {
        store
            .approve_plugin(
                plugin.id(),
                plugin.version(),
                &manifest.digest,
                &component.digest,
            )
            .map_err(store_error)?;
        return super::print_json(
            &serde_json::json!({"id":plugin.id(),"revision":manifest.digest}),
        );
    }
    super::print_json(
        &store
            .stage_plugin(
                plugin.id(),
                plugin.version(),
                &manifest.digest,
                &component.digest,
            )
            .map_err(store_error)?,
    )
}

pub fn execute(store: &mut Store, cmd: Command) -> Result<(), (u8, String)> {
    let error = |e: tenon_store::Error| {
        (
            if matches!(e, tenon_store::Error::UnknownPlugin) {
                2
            } else {
                4
            },
            e.to_string(),
        )
    };
    match cmd {
        Command::Prepare {
            id,
            revision,
            workspace,
            operation,
            input_json,
            ttl_seconds,
        } => tool_result(plugin_tools::prepare(
            store,
            plugin_tools::Proposal {
                workspace: &workspace,
                plugin: &id,
                revision: &revision,
                operation: &operation,
                input: input_json.as_bytes(),
                ttl_seconds,
            },
        )),
        Command::Grant { seal } => tool_result(plugin_tools::decide(store, &seal, Decision::Grant)),
        Command::Deny { seal } => tool_result(plugin_tools::decide(store, &seal, Decision::Deny)),
        Command::Revoke { seal } => {
            tool_result(plugin_tools::decide(store, &seal, Decision::Revoke))
        }
        Command::Dispatch { seal } => tool_result(plugin_tools::dispatch(store, &seal)),
        Command::Status { seal } => tool_result(plugin_tools::status(store, &seal)),
        Command::Install { directory } => install(store, &directory, false),
        Command::ApproveRevision { directory } => install(store, &directory, true),
        Command::List { after } => {
            super::print_json(&store.plugin_ids(&after, 100).map_err(error)?)
        }
        Command::Show { id, revision } => super::print_json(
            &store
                .plugin_revision(&id, revision.as_deref())
                .map_err(error)?,
        ),
        Command::Enable { id, revision } => super::print_json(
            &store
                .set_plugin_active(&id, &revision, true)
                .map_err(error)?,
        ),
        Command::Disable { id, revision } => super::print_json(
            &store
                .set_plugin_active(&id, &revision, false)
                .map_err(error)?,
        ),
    }
}

fn tool_result(result: Result<serde_json::Value, plugin_tools::Error>) -> Result<(), (u8, String)> {
    let value = result.map_err(|e| {
        let code = match &e {
            plugin_tools::Error::Unknown => 5,
            plugin_tools::Error::Denied | plugin_tools::Error::Store(tenon_store::Error::Stale) => {
                3
            }
            plugin_tools::Error::Store(_) | plugin_tools::Error::Guest(_) => 4,
            _ => 2,
        };
        (code, e.to_string())
    })?;
    super::print_json(&value)
}
