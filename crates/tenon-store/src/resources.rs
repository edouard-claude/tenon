//! Conditional named resources and session-scoped workflow admissions.
use crate::{
    Error, Store,
    runs::{self, Authority, RunError},
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

#[derive(Debug, thiserror::Error)]
pub enum ResourceError {
    #[error("resource revision mismatch")]
    Precondition,
    #[error(transparent)]
    Run(#[from] RunError),
    #[error(transparent)]
    Store(#[from] Error),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
fn name_valid(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.as_bytes()[0].is_ascii_lowercase()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}
impl Store {
    pub fn has_verification_report(&self, run: &tenon_core::RunId) -> Result<bool, Error> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM views WHERE run_id=?1 AND collection='verification')",
            [run.as_str()],
            |r| r.get(0),
        )?)
    }
    pub fn latest_verification_report(
        &self,
        run: &tenon_core::RunId,
    ) -> Result<Option<Value>, Error> {
        if !self.has_verification_report(run)? {
            return Ok(None);
        }
        let data: String = self.connection.query_row(
            "SELECT json_extract(envelope,'$.data') FROM (
               SELECT seq,envelope FROM events WHERE run_id=?1 ORDER BY seq DESC LIMIT 16384
             ) WHERE json_extract(envelope,'$.kind')='verification.result' ORDER BY seq DESC LIMIT 1",
            [run.as_str()],
            |r| r.get(0),
        )?;
        Ok(Some(serde_json::from_str(&data)?))
    }
    pub fn named_contract(&self, id: &str) -> Result<Value, ResourceError> {
        let rev: String = self
            .connection
            .query_row(
                "SELECT revision FROM contract_heads WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(RunError::NotFound)?;
        let definition: Value = serde_json::from_slice(&self.read_artifact(&rev)?)?;
        Ok(json!({"id":id,"revision":rev,"definition":definition,"status":"active"}))
    }
    pub fn contract_names(&self, after: &str, limit: u8) -> Result<Vec<String>, ResourceError> {
        if !(1..=101).contains(&limit) {
            return Err(RunError::Invalid("invalid list limit").into());
        }
        let mut stmt = self
            .connection
            .prepare("SELECT id FROM contract_heads WHERE id>?1 ORDER BY id LIMIT ?2")?;
        Ok(stmt
            .query_map(params![after, limit], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?)
    }
    pub fn bind_contract(
        &mut self,
        id: &str,
        revision: &str,
        expected: Option<&str>,
        key: &str,
    ) -> Result<Value, ResourceError> {
        if !name_valid(id) {
            return Err(RunError::Invalid("invalid contract name").into());
        }
        let auth = Authority::local(self)?;
        let definition: Value = serde_json::from_slice(&self.read_artifact(revision)?)?;
        let path = format!("/v1/contracts/{id}");
        let hash = runs::fingerprint(&("PUT", &path, expected, &definition))?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(saved) = runs::cached(&tx, &auth, &path, key, &hash)? {
            return Ok(saved);
        }
        let prior: Option<String> = tx
            .query_row(
                "SELECT revision FROM contract_heads WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        if prior.as_deref() != expected {
            return Err(ResourceError::Precondition);
        }
        tx.execute("INSERT INTO contract_heads VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET revision=excluded.revision",params![id,revision])?;
        let reply = json!({"id":id,"revision":revision,"definition":definition,"status":"active"});
        runs::remember(&tx, &auth, &path, key, &hash, &reply)?;
        tx.commit()?;
        Ok(reply)
    }
}

impl Store {
    pub fn workflow_session_workspace(
        &self,
        session: &tenon_core::SessionId,
    ) -> Result<tenon_core::WorkspaceId, RunError> {
        let raw: String = self
            .connection
            .query_row(
                "SELECT workspace FROM managed_sessions WHERE id=?1",
                [session.as_str()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(RunError::NotFound)?;
        raw.parse().map_err(|_| Error::Invalid.into())
    }
    pub fn workflow_request_fingerprint(
        &self,
        path: &str,
        session: &tenon_core::SessionId,
        revision: &str,
        inputs: &serde_json::Map<String, Value>,
    ) -> Result<String, RunError> {
        runs::fingerprint(&("POST", path, session, revision, inputs))
    }
    pub fn previous_workflow_run(
        &self,
        path: &str,
        key: &str,
        hash: &str,
    ) -> Result<Option<runs::RunView>, RunError> {
        runs::cached(&self.connection, &Authority::local(self)?, path, key, hash)
    }
    pub fn commit_workflow_session(
        &mut self,
        event: &tenon_protocol::Event,
        session: &tenon_core::SessionId,
        path: &str,
        key: &str,
        hash: &str,
        max_queued: u32,
    ) -> Result<runs::RunView, RunError> {
        let auth = Authority::local(self)?;
        let workspace = self.workflow_session_workspace(session)?;
        if event.caused_by.as_deref() != Some(workspace.as_str()) {
            return Err(RunError::Denied);
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(saved) = runs::cached(&tx, &auth, path, key, hash)? {
            return Ok(saved);
        }
        runs::queue_available(&tx, max_queued)?;
        tx.execute(
            "INSERT INTO workflow_sessions VALUES(?1,?2)",
            params![event.run_id.as_str(), session.as_str()],
        )?;
        crate::write_event(
            &tx,
            event,
            tenon_core::Counter::default(),
            crate::Writer::Coordinator,
        )?;
        let reply = runs::view(&tx, &event.run_id, &auth)?;
        runs::remember(&tx, &auth, path, key, hash, &reply)?;
        tx.commit()?;
        Ok(reply)
    }

    /// Run only managed workflows. Active gates yield unless cancellation or a sealed
    /// tool result or a waiting gate deadline requires another pass. Each scan visits one parent.
    pub fn next_managed_workflow(
        &self,
        after: Option<&tenon_core::RunId>,
        max_active: u32,
    ) -> Result<Option<tenon_core::RunId>, RunError> {
        let id:Option<String>=self.connection.query_row(
            "SELECT v.run_id FROM views v WHERE v.collection='run' AND v.key=v.run_id
             AND (EXISTS (SELECT 1 FROM workflow_sessions w WHERE w.run_id=v.run_id)
                  OR EXISTS (SELECT 1 FROM fires f WHERE f.run_id=v.run_id))
             AND v.run_id>?1 AND (json_extract(v.value,'$.state') IN ('running','verifying','cancelling','awaiting_approval')
                OR (json_extract(v.value,'$.state')='queued' AND
                    (SELECT count(*) FROM (SELECT 1 FROM views a WHERE a.collection='run' AND a.key=a.run_id
                     AND json_extract(a.value,'$.attempt_active')=1 LIMIT ?2))<?2))
             ORDER BY v.run_id LIMIT 1",params![after.map_or("",tenon_core::RunId::as_str),max_active],|r|r.get(0)).optional()?;
        id.map(|v| v.parse().map_err(|_| Error::Invalid.into()))
            .transpose()
    }
}
