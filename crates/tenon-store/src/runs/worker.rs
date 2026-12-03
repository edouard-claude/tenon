use super::*;

/// Source of an agent run admitted through the session API.
pub struct PendingText {
    pub view: RunView,
    pub workspace: WorkspaceId,
    pub workspace_revision: String,
    pub config_revision: String,
    pub agent: String,
    pub input_ref: String,
}
impl Store {
    pub fn has_queued_request(&self) -> Result<bool, RunError> {
        Ok(self.connection.query_row("SELECT EXISTS(SELECT 1 FROM views v JOIN run_requests req ON req.run_id=v.run_id WHERE v.collection='run' AND v.key=v.run_id AND json_extract(v.value,'$.state')='queued')",[],|r|r.get(0))?)
    }
    /// Called by the local coordinator under its store mutex. Preserve the admission order in
    /// each session, including while an older turn requires an operator's intervention.
    pub fn next_text_request(
        &self,
        selected: Option<&RunId>,
        agents: &[&str],
        max_active: u32,
    ) -> Result<Option<PendingText>, RunError> {
        let active:u32=self.connection.query_row("SELECT count(*) FROM (SELECT 1 FROM views v WHERE collection='run' AND key=run_id AND NOT EXISTS (SELECT 1 FROM workflow_children c WHERE c.parent=v.run_id AND c.child=?2) AND json_extract(value,'$.state') IN ('running','awaiting_approval','verifying','cancelling') AND json_extract(value,'$.attempt_active')=1 LIMIT ?1)",params![max_active,selected.map(RunId::as_str)],|r|r.get(0))?;
        if active >= max_active {
            return Ok(None);
        }
        let row=self.connection.query_row(
            "SELECT req.run_id,s.workspace,req.workspace_revision,req.config_revision,req.agent,req.input_ref
             FROM views v JOIN run_requests req ON req.run_id=v.run_id JOIN managed_sessions s ON s.id=req.session_id
             WHERE v.collection='run' AND v.key=v.run_id AND json_extract(v.value,'$.state')='queued'
               AND (?1 IS NOT NULL OR NOT EXISTS(SELECT 1 FROM workflow_children c WHERE c.child=req.run_id))
               AND NOT EXISTS(SELECT 1 FROM workflow_children child
                 JOIN workflow_children sibling ON sibling.parent=child.parent
                 JOIN views sv ON sv.run_id=sibling.child AND sv.key=sibling.child AND sv.collection='run'
                 WHERE child.child=req.run_id AND json_extract(sv.value,'$.state')='blocked_unknown')
               AND (?1 IS NULL OR req.run_id=?1) AND req.agent IN (SELECT value FROM json_each(?2))
               AND NOT EXISTS (SELECT 1 FROM run_requests prior JOIN views pv ON pv.run_id=prior.run_id AND pv.collection='run' AND pv.key=pv.run_id
                 WHERE prior.session_id=req.session_id AND prior.rowid<req.rowid AND json_extract(pv.value,'$.state') NOT IN ('succeeded','failed','cancelled'))
             ORDER BY req.rowid LIMIT 1",params![selected.map(RunId::as_str),serde_json::to_string(agents)?],|r|Ok((
                r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?;
        let Some((id, workspace, workspace_revision, config_revision, agent, input_ref)) = row
        else {
            return Ok(None);
        };
        let view = self.run_view(&Authority::local(self)?, &parse_id(id)?)?;
        Ok(Some(PendingText {
            view,
            workspace: parse_id(workspace)?,
            workspace_revision,
            config_revision,
            agent,
            input_ref,
        }))
    }

    pub fn verify_text_request(
        &self,
        request: &PendingText,
        revision: &str,
    ) -> Result<(), RunError> {
        if !self.child_authorized(&request.view.id)?
            || request.config_revision != revision
            || checkpoint_workspace(self, &request.workspace)? != request.workspace_revision
        {
            return Err(RunError::Denied);
        }
        if self.connection.query_row("SELECT EXISTS(SELECT 1 FROM views WHERE run_id=?1 AND collection='effect' AND json_extract(value,'$.to')!='unsent')",[request.view.id.as_str()],|r|r.get::<_,bool>(0))? {
            return Err(RunError::Conflict("previous inference requires a new turn"));
        }
        Ok(())
    }

    /// A pre-dispatch guard failed. Journal one worker attempt and its definitive rejection.
    pub fn reject_text_request(
        &mut self,
        request: &PendingText,
        reason: &str,
    ) -> Result<(), RunError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let p = journal::projection(&tx, request.view.id.as_str())?;
        if p.state != Some(RunState::Queued) || p.last_seq != request.view.last_seq {
            return Err(RunError::Conflict("stale run claim"));
        }
        let event = Event {
            version: 1,
            run_id: request.view.id.clone(),
            seq: p.last_seq.next().ok_or(Error::Invalid)?,
            generation: p.generation.next().ok_or(Error::Invalid)?,
            kind: "run.transition".into(),
            at: now(&tx)?,
            data: serde_json::from_value(
                json!({"from":"queued","to":"running","reason":"worker_claim"}),
            )?,
            caused_by: None,
            effect_id: None,
            projection_delta_ref: None,
        };
        journal::append(&tx, p, &event)?;
        transition(&tx, &request.view.id, RunState::Failed, reason, None)?;
        tx.commit()?;
        Ok(())
    }
}
