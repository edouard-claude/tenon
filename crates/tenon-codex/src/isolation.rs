use crate::Error;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

pub const VERSION: &str = "codex-cli 0.173.0-alpha.4.1";
pub const SCHEMA_SHA256: &str = "b10b8bc4435e24ea060b2b3f5e6126f651f6412f5c94929d3eea742b5b9d1387";
pub const BINARY_SHA256: &str = "07d2b5b341ca6ec990d603d0ad616dfb7722c59e04bdc8bcce0de254ba089f38";

/// Evidence supplied by the trusted isolation backend for the executable it
/// actually launches. Only the inspected macOS artifact has a pin.
pub struct PinEvidence {
    pub version: String,
    pub schema_sha256: String,
    pub executable_sha256: String,
}
impl PinEvidence {
    pub fn verify(&self) -> Result<(), Error> {
        if self.version == VERSION
            && self.schema_sha256 == SCHEMA_SHA256
            && self.executable_sha256 == BINARY_SHA256
        {
            Ok(())
        } else {
            Err(Error::UnsupportedBinary)
        }
    }
}

/// The backend must verify an immutable executable inside an OS confinement
/// profile, bind its evidence to this launch and own cleanup of descendants.
/// It must enforce filesystem, network and process restrictions, empty
/// non-workspace runtime state and no ambient user credentials. A caller's
/// config file or an upstream sandbox flag is insufficient evidence.
pub trait IsolationBackend {
    fn evidence(&self) -> Result<PinEvidence, Error>;
    /// Return a direct launcher command (no shell) which forwards the appended
    /// arguments to the verified executable. It must work with a cleared env.
    fn confined_command(&self, workspace: &Path, runtime: &Path) -> Result<Command, Error>;
}
pub fn readiness(backend: Option<&dyn IsolationBackend>) -> Result<(), Error> {
    backend.ok_or(Error::NoIsolation)?.evidence()?.verify()
}

pub(crate) struct Launch {
    pub command: Command,
    pub workspace: PathBuf,
    pub runtime: PathBuf,
}
impl Launch {
    pub fn new(
        backend: Option<&dyn IsolationBackend>,
        workspace: &Path,
        runtime: &Path,
    ) -> Result<Self, Error> {
        readiness(backend)?;
        let workspace = workspace.canonicalize().map_err(|_| Error::Path)?;
        let runtime = runtime.canonicalize().map_err(|_| Error::Path)?;
        if !workspace.is_dir()
            || !runtime.is_dir()
            || workspace.starts_with(&runtime)
            || runtime.starts_with(&workspace)
            || [&workspace, &runtime].iter().any(|p| {
                p.to_str()
                    .is_none_or(|s| s.len() > 4096 || s.chars().any(char::is_control))
            })
        {
            return Err(Error::Path);
        }
        let mut command = backend
            .ok_or(Error::NoIsolation)?
            .confined_command(&workspace, &runtime)?;
        command
            .args(["app-server", "--listen", "stdio://"])
            .env_clear()
            .env("HOME", &runtime)
            .env("CODEX_HOME", &runtime)
            .current_dir(&workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Ok(Self {
            command,
            workspace,
            runtime,
        })
    }
}
