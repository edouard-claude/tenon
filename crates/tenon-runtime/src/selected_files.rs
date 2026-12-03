//! Explicit snapshots for read-only subprocesses, materialized under a private temporary root.
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::Path};
use tenon_core::WorkspaceId;
use tenon_store::{Error as StoreError, Store};
pub(crate) type Files = BTreeMap<String, String>;
pub(crate) fn safe(path: &str) -> bool {
    path.len() <= 1024
        && path.split('/').all(|part| {
            !part.is_empty() && !part.starts_with('.') && !part.chars().any(char::is_control)
        })
}
pub(crate) fn capture(
    db: &mut Store,
    workspace: &WorkspaceId,
    paths: &[String],
) -> Result<(String, Files), StoreError> {
    if paths.len() > 32 {
        return Err(StoreError::Invalid);
    }
    let (ws, fd) = db.open_workspace_root(workspace)?;
    db.require_settled_workspace(&ws.revision)?;
    let source = tenon_workspace::Workspace::from_directory(
        ws.id.clone(),
        ws.revision.clone(),
        fd,
        2 * 1024 * 1024,
    )
    .map_err(|_| StoreError::Workspace("untrusted selected file"))?;
    let mut files = BTreeMap::new();
    let mut total = 0;
    for path in paths {
        if !safe(path) || files.contains_key(path) {
            return Err(StoreError::Invalid);
        }
        let bytes = source
            .checkpoint_file(path)
            .map_err(|_| StoreError::Workspace("untrusted selected file"))?
            .ok_or(StoreError::Invalid)?;
        total += bytes.len();
        if total > 8 * 1024 * 1024 {
            return Err(StoreError::Invalid);
        }
        files.insert(
            path.clone(),
            db.put_artifact("application/octet-stream", &bytes)?.digest,
        );
    }
    Ok((ws.revision, files))
}
pub(crate) fn stage(db: &Store, files: &Files, workspace: &Path) -> Result<(), StoreError> {
    fs::set_permissions(workspace, fs::Permissions::from_mode(0o755))?;
    for (path, artifact) in files {
        if !safe(path) {
            return Err(StoreError::Invalid);
        }
        let file = workspace.join(path);
        fs::create_dir_all(file.parent().ok_or(StoreError::Invalid)?)?;
        for parent in file
            .parent()
            .ok_or(StoreError::Invalid)?
            .ancestors()
            .take_while(|p| p.starts_with(workspace))
        {
            fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
        }
        fs::write(&file, db.read_artifact(artifact)?)?;
        fs::set_permissions(file, fs::Permissions::from_mode(0o444))?;
    }
    Ok(())
}
