use clap::Subcommand;
use rustix::fs::{Mode, OFlags};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};
use tenon_plugin::{Limits, Plugin};
use tenon_protocol::json;
use tenon_store::{MAX_ARTIFACT_BYTES, Store};

#[derive(Subcommand)]
pub enum Command {
    /// Stage manifest.json and component.wasm from the selected local directory.
    Install { directory: PathBuf },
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

fn install(store: &mut Store, path: &Path) -> Result<(), (u8, String)> {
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
    let ceiling = Limits {
        fuel: 50_000_000,
        memory_bytes: 64 << 20,
        timeout_ms: 10_000,
        max_output_bytes: 1 << 20,
    };
    let plugin = Plugin::stage(&manifest, &bytes, ceiling).map_err(|e| (2, e.to_string()))?;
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
        Command::Install { directory } => install(store, &directory),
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
