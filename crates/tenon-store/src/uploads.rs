//! Immutable, owner-supplied text attachments. Names are display labels only.
use crate::{Error, Store, artifact, runs::RunError};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use tenon_core::{PrincipalId, RunId, SessionId};

pub const FILES: usize = 4;
pub const FILE_BYTES: usize = 16 * 1024;
pub const TOTAL_BYTES: usize = 32 * 1024;

#[derive(Serialize)]
pub struct TextUpload {
    pub name: String,
    pub text: String,
}
#[derive(Serialize, Deserialize, Debug)]
pub struct FileInfo {
    pub name: String,
    pub sha256: String,
    pub bytes: usize,
    pub content_ref: String,
}
#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u8,
    provenance: String,
    principal: PrincipalId,
    session: SessionId,
    run: RunId,
    workspace: String,
    workspace_revision: String,
    files: Vec<FileInfo>,
}

pub(crate) fn validate(files: &[TextUpload]) -> Result<usize, RunError> {
    if files.len() > FILES {
        return Err(RunError::TooLarge);
    }
    let mut size = 0;
    let mut names = BTreeSet::new();
    for f in files {
        if f.name.is_empty()
            || f.name.len() > 128
            || matches!(f.name.as_str(), "." | "..")
            || f.name.chars().any(|c| {
                c.is_control()
                    || matches!(c,'/'|'\\'|'\u{202A}'..='\u{202E}'|'\u{2066}'..='\u{2069}')
            })
            || !names.insert(&f.name)
        {
            return Err(RunError::Invalid("invalid or duplicate attachment name"));
        }
        if f.text.len() > FILE_BYTES {
            return Err(RunError::TooLarge);
        }
        if f.text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
        {
            return Err(RunError::Invalid("attachment must be UTF-8 text"));
        }
        size += f.text.len();
    }
    if size > TOTAL_BYTES {
        return Err(RunError::TooLarge);
    }
    Ok(size)
}

pub(crate) struct UploadScope<'a> {
    pub principal: &'a PrincipalId,
    pub session: &'a SessionId,
    pub run: &'a RunId,
    pub workspace: &'a str,
    pub revision: &'a str,
}
pub(crate) fn pin(
    db: &Transaction,
    blobs: &artifact::Blobs,
    scope: UploadScope<'_>,
    files: &[TextUpload],
) -> Result<String, Error> {
    let mut refs = Vec::with_capacity(files.len());
    for file in files {
        let encoded = serde_jcs::to_vec(
            &serde_json::json!({"kind":"tenon.upload.text.v1","text":file.text}),
        )?;
        let blob = artifact::put(db, blobs, "application/json", &encoded)?;
        refs.push(FileInfo {
            name: file.name.clone(),
            sha256: format!("{:x}", Sha256::digest(file.text.as_bytes())),
            bytes: file.text.len(),
            content_ref: blob.digest,
        });
    }
    let manifest = Manifest {
        version: 1,
        provenance: "operator_text_upload".into(),
        principal: scope.principal.clone(),
        session: scope.session.clone(),
        run: scope.run.clone(),
        workspace: scope.workspace.into(),
        workspace_revision: scope.revision.into(),
        files: refs,
    };
    Ok(artifact::put(
        db,
        blobs,
        "application/json",
        &serde_jcs::to_vec(&manifest)?,
    )?
    .digest)
}
impl Store {
    pub fn uploaded_text(&self, file: &FileInfo) -> Result<String, Error> {
        let encoded = self
            .read_artifact_with_limit(&file.content_ref, (6 * FILE_BYTES + 128) as u32)?
            .ok_or(Error::InvalidArtifact)?;
        #[derive(Deserialize)]
        struct Blob {
            kind: String,
            text: String,
        }
        let blob: Blob = serde_json::from_slice(&encoded)?;
        if blob.kind != "tenon.upload.text.v1"
            || blob.text.len() != file.bytes
            || format!("{:x}", Sha256::digest(blob.text.as_bytes())) != file.sha256
        {
            return Err(Error::InvalidArtifact);
        }
        Ok(blob.text)
    }

    pub fn chat_uploads(&self, session: &SessionId, run: &RunId) -> Result<Vec<FileInfo>, Error> {
        let entry:Option<(String,String,String,String)>=self.connection.query_row(
            "SELECT json_extract(a.value,'$.pinned_revisions.attachments'),q.session_id,s.workspace,q.workspace_revision
             FROM views a JOIN run_requests q ON q.run_id=a.run_id JOIN managed_sessions s ON s.id=q.session_id
             WHERE a.run_id=?1 AND a.collection='run' AND a.key='admission' AND json_type(a.value,'$.pinned_revisions.attachments')='text'",
            params![run.as_str()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
        let Some((digest, bound_session, workspace, revision)) = entry else {
            return Ok(Vec::new());
        };
        let manifest: Manifest = serde_json::from_slice(
            &self
                .read_artifact_with_limit(&digest, 8192)?
                .ok_or(Error::InvalidArtifact)?,
        )?;
        if bound_session != session.as_str()
            || manifest.session != *session
            || manifest.run != *run
            || manifest.principal != self.owner_id()?
            || manifest.workspace != workspace
            || manifest.workspace_revision != revision
            || manifest.version != 1
            || manifest.provenance != "operator_text_upload"
            || manifest.files.len() > FILES
            || manifest.files.iter().any(|f| f.bytes > FILE_BYTES)
            || manifest.files.iter().map(|f| f.bytes).sum::<usize>() > TOTAL_BYTES
        {
            return Err(Error::InvalidArtifact);
        }
        Ok(manifest.files)
    }
}
