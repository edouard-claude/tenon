//! Workspace operations shared by the native SDK and authenticated server.
use crate::checkpoints;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tenon_core::{RunId, WorkspaceId};
use tenon_store::{Error as StoreError, Store, runs::RunError, workspaces::RemoteWorkspaceRoot};

#[derive(Debug)]
pub struct Problem(pub u16, pub &'static str, pub &'static str);
const MISSING: Problem = Problem(404, "not_found", "Workspace or checkpoint was not found");
const INVALID: Problem = Problem(400, "invalid_request", "Malformed request");
const UNAVAILABLE: Problem = Problem(503, "unavailable", "Workspace service is unavailable");

impl From<StoreError> for Problem {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Workspace("unknown workspace") => MISSING,
            StoreError::Workspace(
                "registered workspace directory has changed"
                | "workspace has an unresolved dispatch"
                | "directory is already registered",
            ) => Self(
                409,
                "workspace_conflict",
                "Workspace identity or writer state changed",
            ),
            StoreError::Workspace(_) | StoreError::Io(_) => Self(
                422,
                "workspace_unavailable",
                "The workspace root is invalid or unavailable",
            ),
            _ => UNAVAILABLE,
        }
    }
}
impl From<RunError> for Problem {
    fn from(error: RunError) -> Self {
        match error {
            RunError::Store(e) => e.into(),
            _ => Self(
                error.http_status(),
                error.code(),
                "Workspace request rejected",
            ),
        }
    }
}
impl From<checkpoints::Error> for Problem {
    fn from(error: checkpoints::Error) -> Self {
        use checkpoints::Error as E;
        match error {
            E::Store(e) => e.into(),
            E::Conflict => Self(
                409,
                "stale_revision",
                "The workspace or approved plan changed",
            ),
            E::Unknown(_) => Self(
                409,
                "outcome_unknown",
                "Inspect the restore run before reconciliation",
            ),
            E::Partial(_) => Self(
                409,
                "partial_restore",
                "Inspect the restore run for completed file receipts",
            ),
            E::File(checkpoints::WorkspaceError::TooLarge) => Self(
                413,
                "too_large",
                "Workspace snapshot exceeds the configured limit",
            ),
            E::File(_) => Self(
                422,
                "file_unavailable",
                "Workspace contains an inaccessible or unsupported entry",
            ),
            E::Invalid("checkpoint not found in workspace" | "source run has no checkpoint") => {
                MISSING
            }
            E::Invalid(m) => Self(422, "invalid_checkpoint", m),
            _ => UNAVAILABLE,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Register {
    pub root: std::path::PathBuf,
    pub label: String,
}

pub fn register(
    store: &Store,
    body: &Register,
    key: &str,
    permitted: &[RemoteWorkspaceRoot],
) -> Result<Value, Problem> {
    if !body.root.is_absolute() || body.root.to_str().is_none_or(|r| r.chars().count() > 512) {
        return Err(INVALID);
    }
    Ok(store.register_workspace_keyed(&body.root, &body.label, key, permitted)?)
}
pub fn show(store: &Store, id: &WorkspaceId) -> Result<Value, Problem> {
    serde_json::to_value(store.open_workspace_root(id)?.0).map_err(|_| UNAVAILABLE)
}
pub fn diff(store: &Store, id: &WorkspaceId, source: Option<RunId>) -> Result<Value, Problem> {
    let revision = store.workspace_revision(id)?;
    let run = match source {
        Some(run) => run,
        None => store.checkpoint_source(id, None)?.ok_or(MISSING)?,
    };
    let changes = checkpoints::diff(store, id, &run)?;
    Ok(json!({"workspace":id,"revision":revision,"source_run":run,"changes":changes}))
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub label: Option<String>,
}
pub fn checkpoint(
    store: &mut Store,
    id: &WorkspaceId,
    body: &Snapshot,
    key: &str,
) -> Result<Value, Problem> {
    if body
        .label
        .as_ref()
        .is_some_and(|s| !(1..=512).contains(&s.chars().count()))
    {
        return Err(INVALID);
    }
    let revision = store.open_workspace_root(id)?.0.revision;
    let run = store.workspace_request(id, "checkpoint", key, body)?;
    let snapshot = checkpoints::checkpoint_registered(store, id, run)?;
    Ok(
        json!({"run":snapshot.run,"checkpoint":snapshot.checkpoint,"files":snapshot.files,"revision":revision,"label":body.label}),
    )
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Preview,
    Execute,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Restore {
    pub checkpoint: String,
    pub mode: Mode,
    pub expected_revision: String,
}
pub fn restore(
    store: &mut Store,
    id: &WorkspaceId,
    body: &Restore,
    key: &str,
) -> Result<checkpoints::Preview, Problem> {
    if [&body.checkpoint, &body.expected_revision].iter().any(|d| {
        d.len() != 64
            || !d
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }) {
        return Err(INVALID);
    }
    store.workspace_revision(id)?;
    let request = store.workspace_request(id, "restore", key, body)?;
    Ok(checkpoints::restore_registered(
        store,
        id,
        &body.checkpoint,
        &body.expected_revision,
        matches!(body.mode, Mode::Execute),
        request,
    )?)
}
