use crate::runs::{Authority, RunError, cached, fingerprint, remember};
use crate::{Error, Store};
use rusqlite::{OptionalExtension, params};
use rustix::fs::{Mode, OFlags};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use tenon_core::RunId;
use tenon_core::{PrincipalId, WorkspaceId};

#[derive(Serialize)]
pub struct WorkspaceDefinition {
    pub root: PathBuf,
    pub label: String,
}

#[derive(Serialize)]
pub struct RegisteredWorkspace {
    pub id: WorkspaceId,
    pub revision: String,
    pub definition: WorkspaceDefinition,
    pub status: &'static str,
}

fn directory(path: &Path) -> Result<File, Error> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut current = rustix::fs::open("/", flags, Mode::empty()).map_err(std::io::Error::from)?;
    for part in path.components() {
        match part {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(name) => {
                current = rustix::fs::openat(&current, name, flags, Mode::empty())
                    .map_err(std::io::Error::from)?;
            }
            _ => return Err(Error::Workspace("expected a canonical absolute root")),
        }
    }
    Ok(current.into())
}

/// Exact directory explicitly authorized by the local administrator at server startup.
pub struct RemoteWorkspaceRoot {
    path: PathBuf,
    directory: File,
}
impl RemoteWorkspaceRoot {
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn pin(path: &Path) -> Result<Self, Error> {
        if !path.is_absolute() {
            return Err(Error::Workspace(
                "workspace allowlist requires absolute paths",
            ));
        }
        let path = path.canonicalize()?;
        Ok(Self {
            directory: directory(&path)?,
            path,
        })
    }
}

impl Store {
    /// A local filesystem operation cannot supersede a previously claimed or ambiguous
    /// writer. The exclusive home lock serializes new dispatches during the caller's action.
    pub fn require_settled_workspace(&self, revision: &str) -> Result<(), Error> {
        let busy:bool=self.connection.query_row("SELECT EXISTS(SELECT 1 FROM views e JOIN views a ON a.run_id=e.run_id AND a.collection='run' AND a.key='admission'
            WHERE e.collection='effect' AND json_extract(e.value,'$.to') IN ('dispatching','unknown')
            AND json_extract(a.value,'$.pinned_revisions.workspace')=?1)",[revision],|r|r.get(0))?;
        if busy {
            return Err(Error::Workspace("workspace has an unresolved dispatch"));
        }
        Ok(())
    }

    pub fn owner_id(&self) -> Result<PrincipalId, Error> {
        let value: String = self.connection.query_row(
            "SELECT principal FROM local_owner WHERE singleton=1",
            [],
            |r| r.get(0),
        )?;
        value.parse().map_err(|_| Error::Invalid)
    }

    pub fn register_workspace(
        &mut self,
        path: &Path,
        label: &str,
    ) -> Result<RegisteredWorkspace, Error> {
        self.register_record(path, label, None)
    }
    fn register_record(
        &self,
        path: &Path,
        label: &str,
        approved: Option<&File>,
    ) -> Result<RegisteredWorkspace, Error> {
        if !(1..=512).contains(&label.chars().count()) {
            return Err(Error::Workspace("invalid workspace label"));
        }
        let root = if approved.is_some() {
            path.to_owned()
        } else {
            path.canonicalize()?
        };
        if root.to_str().is_none_or(|p| p.chars().count() > 512) {
            return Err(Error::Workspace("invalid workspace path"));
        }
        let database = Path::new(self.connection.path().ok_or(Error::Invalid)?).canonicalize()?;
        let home = database.parent().ok_or(Error::Invalid)?;
        if root.starts_with(home) || home.starts_with(&root) {
            return Err(Error::Workspace(
                "workspace and Tenon home must be disjoint",
            ));
        }
        let file = directory(&root)?;
        let meta = file.metadata()?;
        if let Some(approved) = approved {
            let pin = approved.metadata()?;
            if (meta.dev(), meta.ino()) != (pin.dev(), pin.ino()) {
                return Err(Error::Workspace(
                    "registered workspace directory has changed",
                ));
            }
        }
        let (dev, ino) = (meta.dev().to_string(), meta.ino().to_string());
        let existing: Option<String> = self
            .connection
            .query_row(
                "SELECT id FROM workspaces WHERE dev=?1 AND ino=?2",
                params![dev, ino],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            let id = id.parse().map_err(|_| Error::Invalid)?;
            let (item, _) = self.open_workspace_root(&id)?;
            if item.definition.label == label && item.definition.root == root {
                return Ok(item);
            }
            return Err(Error::Workspace("directory is already registered"));
        }
        let id: WorkspaceId = format!("ws_{}", ulid::Ulid::new())
            .parse()
            .map_err(|_| Error::Invalid)?;
        let definition = WorkspaceDefinition {
            root,
            label: label.to_owned(),
        };
        let revision = format!("{:x}", Sha256::digest(serde_jcs::to_vec(&definition)?));
        self.connection.execute(
            "INSERT INTO workspaces(id,revision,root,label,dev,ino) VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                id.as_str(),
                revision,
                definition.root.to_str(),
                label,
                dev,
                ino
            ],
        )?;
        Ok(RegisteredWorkspace {
            id,
            revision,
            definition,
            status: "registered",
        })
    }

    pub fn register_workspace_keyed(
        &self,
        path: &Path,
        label: &str,
        key: &str,
        allowlist: &[RemoteWorkspaceRoot],
    ) -> Result<Value, RunError> {
        let approved = allowlist
            .iter()
            .find(|r| r.path == path)
            .ok_or(RunError::Denied)?;
        let auth = Authority::local(self)?;
        let hash = fingerprint(&(path, label))?;
        let tx = self.connection.unchecked_transaction()?;
        let route = "/v1/workspaces";
        if let Some(value) = cached(&tx, &auth, route, key, &hash)? {
            return Ok(value);
        }
        let value = serde_json::to_value(self.register_record(
            &approved.path,
            label,
            Some(&approved.directory),
        )?)?;
        remember(&tx, &auth, route, key, &hash, &value)?;
        tx.commit()?;
        Ok(value)
    }

    /// Persist the command identity before any filesystem snapshot or restore.
    /// Journal run identities derived from this value survive a crash before a reply.
    pub fn workspace_request(
        &self,
        id: &WorkspaceId,
        action: &str,
        key: &str,
        body: &impl Serialize,
    ) -> Result<RunId, RunError> {
        let auth = Authority::local(self)?;
        let route = format!("/v1/workspaces/{}/{action}", id.as_str());
        let hash = fingerprint(body)?;
        let tx = self.connection.unchecked_transaction()?;
        if let Some(run) = cached(&tx, &auth, &route, key, &hash)? {
            return Ok(run);
        }
        let run: RunId = format!("run_{}", ulid::Ulid::new())
            .parse()
            .map_err(|_| Error::Invalid)?;
        remember(&tx, &auth, &route, key, &hash, &run)?;
        tx.commit()?;
        Ok(run)
    }

    pub fn checkpoint_source(
        &self,
        id: &WorkspaceId,
        checkpoint: Option<&str>,
    ) -> Result<Option<RunId>, Error> {
        self.connection.query_row("SELECT e.run_id FROM events e WHERE json_extract(e.envelope,'$.kind')='workspace.checkpoint' AND json_extract(e.envelope,'$.data.workspace_id')=?1 AND (?2 IS NULL OR json_extract(e.envelope,'$.data.checkpoint')=?2) ORDER BY e.rowid DESC LIMIT 1",params![id.as_str(),checkpoint],|r|r.get::<_,String>(0)).optional()?.map(|s|s.parse().map_err(|_|Error::Invalid)).transpose()
    }

    pub fn restore_plan_run(&self, plan: &str) -> Result<Option<RunId>, Error> {
        self.connection.query_row("SELECT run_id FROM views WHERE collection='run' AND key='admission' AND json_extract(value,'$.pinned_revisions.restore_plan')=?1 LIMIT 1",[plan],|r|r.get::<_,String>(0)).optional()?.map(|s|s.parse().map_err(|_|Error::Invalid)).transpose()
    }

    pub fn workspace_revision(&self, id: &WorkspaceId) -> Result<String, Error> {
        self.connection
            .query_row(
                "SELECT revision FROM workspaces WHERE id=?1",
                [id.as_str()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error::Workspace("unknown workspace"))
    }

    /// List registered definitions without opening potentially stale roots.
    pub fn workspace_records(
        &self,
        after: Option<&WorkspaceId>,
        limit: usize,
    ) -> Result<Vec<Value>, Error> {
        let mut stmt = self.connection.prepare(
            "SELECT id,revision,root,label FROM workspaces WHERE id>?1 ORDER BY id LIMIT ?2",
        )?;
        stmt.query_map(params![after.map_or("",WorkspaceId::as_str),limit.min(101) as i64],|r|Ok(serde_json::json!({"id":r.get::<_,String>(0)?,"revision":r.get::<_,String>(1)?,"definition":{"root":r.get::<_,String>(2)?,"label":r.get::<_,String>(3)?},"status":"registered"})))?.collect::<Result<_,_>>().map_err(Error::from)
    }

    pub fn workspace_ids(
        &self,
        after: Option<&WorkspaceId>,
        limit: u8,
    ) -> Result<Vec<WorkspaceId>, Error> {
        let mut stmt = self
            .connection
            .prepare("SELECT id FROM workspaces WHERE id>?1 ORDER BY id LIMIT ?2")?;
        let rows = stmt.query_map(
            params![after.map_or("", WorkspaceId::as_str), limit.min(100)],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|id| id?.parse().map_err(|_| Error::Invalid))
            .collect()
    }

    /// Return a checked directory capability. Path replacement invalidates the registration.
    pub fn open_workspace_root(
        &self,
        id: &WorkspaceId,
    ) -> Result<(RegisteredWorkspace, File), Error> {
        let (revision, root, label, dev, ino): (String, String, String, String, String) = self
            .connection
            .query_row(
                "SELECT revision,root,label,dev,ino FROM workspaces WHERE id=?1",
                [id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?
            .ok_or(Error::Workspace("unknown workspace"))?;
        let root = PathBuf::from(root);
        let file = directory(&root)?;
        let metadata = file.metadata()?;
        if metadata.dev().to_string() != dev || metadata.ino().to_string() != ino {
            return Err(Error::Workspace(
                "registered workspace directory has changed",
            ));
        }
        Ok((
            RegisteredWorkspace {
                id: id.clone(),
                revision,
                definition: WorkspaceDefinition { root, label },
                status: "registered",
            },
            file,
        ))
    }
}

/// Registered identity for operator listings. It never reopens a host path.
pub struct WorkspaceSummary {
    pub id: WorkspaceId,
    pub label: String,
}

impl Store {
    pub fn workspace_summaries(
        &self,
        after: Option<&WorkspaceId>,
        limit: u8,
    ) -> Result<Vec<WorkspaceSummary>, Error> {
        let mut sql = self
            .connection
            .prepare("SELECT id,label FROM workspaces WHERE id>?1 ORDER BY id LIMIT ?2")?;
        let rows = sql.query_map(
            params![after.map_or("", WorkspaceId::as_str), limit.min(100)],
            |r| Ok((r.get::<_, String>(0)?, r.get(1)?)),
        )?;
        rows.map(|r| {
            let (id, label) = r?;
            Ok(WorkspaceSummary {
                id: id.parse().map_err(|_| Error::Invalid)?,
                label,
            })
        })
        .collect()
    }
    /// Last checkpoint visible in each run for the registered workspace, ordered by descending run ID.
    pub fn workspace_checkpoints(
        &self,
        id: &WorkspaceId,
        before: Option<&tenon_core::RunId>,
        limit: u8,
    ) -> Result<Vec<(tenon_core::RunId, String)>, Error> {
        let mut sql=self.connection.prepare("SELECT run_id,json_extract(value,'$.checkpoint') FROM views WHERE collection='run' AND key=?1 AND (?2 IS NULL OR run_id<?2) ORDER BY run_id DESC LIMIT ?3")?;
        let rows = sql.query_map(
            params![
                format!("checkpoint:{}", id.as_str()),
                before.map(tenon_core::RunId::as_str),
                limit.min(100)
            ],
            |r| Ok((r.get::<_, String>(0)?, r.get(1)?)),
        )?;
        rows.map(|r| {
            let (id, digest) = r?;
            Ok((id.parse().map_err(|_| Error::Invalid)?, digest))
        })
        .collect()
    }
}
