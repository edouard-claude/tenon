use super::*;
pub struct ParentNode<'a> {
    pub run: &'a RunId,
    pub generation: Counter,
    pub node: &'a str,
    pub ordinal: u8,
    pub deadline: &'a str,
    pub tokens: u32,
}
#[derive(Debug, Serialize)]
pub struct ChildView {
    pub run: RunId,
    pub generation: Counter,
    pub state: RunState,
    pub output_ref: Option<String>,
}

pub(super) fn attach(
    tx: &Connection,
    p: &ParentNode<'_>,
    child: &RunId,
    config: &str,
    workspace: &str,
) -> Result<(), RunError> {
    let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM views n JOIN views a ON a.run_id=n.run_id
        WHERE n.run_id=?1 AND n.collection='node' AND n.key=?2 AND json_extract(n.value,'$.to')='running'
        AND json_extract(n.value,'$.ordinal')=?3 AND a.collection='run' AND a.key='admission'
        AND json_extract(a.value,'$.pinned_revisions.workflow') IS NOT NULL AND json_extract(a.value,'$.pinned_revisions.config')=?4
        AND json_extract(a.value,'$.pinned_revisions.workspace')=?5 AND julianday(?6)>julianday('now'))",
        params![p.run.as_str(),p.node,p.ordinal.to_string(),config,workspace,p.deadline],|r|r.get(0))?;
    let parent = journal::projection(tx, p.run.as_str())?;
    if !valid
        || parent.state != Some(RunState::Running)
        || parent.generation != p.generation
        || parent.cancel_requested
    {
        return Err(RunError::Denied);
    }
    let (count, used): (u32, u32) = tx.query_row(
        "SELECT count(*),coalesce(sum(tokens),0) FROM workflow_children WHERE parent=?1",
        [p.run.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if count >= 32 || p.tokens == 0 || used.saturating_add(p.tokens) > 65536 {
        return Err(RunError::Invalid("workflow child budget exceeded"));
    }
    tx.execute(
        "INSERT INTO workflow_children VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![
            p.run.as_str(),
            String::from(p.generation),
            p.node,
            p.ordinal,
            child.as_str(),
            p.deadline,
            p.tokens
        ],
    )?;
    Ok(())
}
pub(super) fn unsettled(db: &Connection, id: &RunId) -> Result<Vec<RunId>, RunError> {
    let mut q=db.prepare("SELECT c.child FROM workflow_children c JOIN views v ON v.run_id=c.child
        AND v.collection='run' AND v.key=c.child WHERE c.parent=?1 AND json_extract(v.value,'$.state') NOT IN ('succeeded','failed','cancelled')")?;
    q.query_map([id.as_str()], |r| r.get::<_, String>(0))?
        .map(|entry| parse_id(entry?))
        .collect()
}
impl Store {
    pub fn cancel_child(&mut self, id: &RunId) -> Result<(), RunError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        cancel(&tx, id, journal::projection(&tx, id.as_str())?)?;
        tx.commit()?;
        Ok(())
    }
    pub fn child_authorized(&self, id: &RunId) -> Result<bool, RunError> {
        Ok(self.connection.query_row("SELECT NOT EXISTS(SELECT 1 FROM workflow_children WHERE child=?1) OR EXISTS(
            SELECT 1 FROM workflow_children c JOIN views r ON r.run_id=c.parent AND r.key=c.parent AND r.collection='run'
            JOIN views n ON n.run_id=c.parent AND n.key=c.node AND n.collection='node'
            WHERE c.child=?1 AND json_extract(r.value,'$.state')='running' AND NOT json_extract(r.value,'$.cancel_requested')
            AND c.generation=json_extract(r.value,'$.generation') AND json_extract(n.value,'$.to')='running'
            AND cast(c.ordinal AS TEXT)=json_extract(n.value,'$.ordinal') AND julianday(c.deadline)>julianday('now'))",[id.as_str()],|r|r.get(0))?)
    }
    pub fn workflow_child(
        &self,
        parent: &RunId,
        node: &str,
        ordinal: u8,
    ) -> Result<Option<ChildView>, RunError> {
        let row:Option<(String,String,Option<String>)>=self.connection.query_row("SELECT c.child,c.generation,
            (SELECT json_extract(m.value,'$.content_ref') FROM views m WHERE m.run_id=c.child AND m.collection='message'
             AND json_extract(m.value,'$.role')='assistant' LIMIT 1) FROM workflow_children c WHERE c.parent=?1 AND c.node=?2 AND c.ordinal=?3",
            params![parent.as_str(),node,ordinal],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        row.map(|(child, generation, output_ref)| {
            let run = parse_id(child)?;
            let state = self.run_projection(&run)?.state.ok_or(RunError::NotFound)?;
            Ok(ChildView {
                run,
                generation: generation.try_into().map_err(|_| RunError::Denied)?,
                state,
                output_ref,
            })
        })
        .transpose()
    }
    /// Called by the CLI immediately after acquiring exclusive ownership, before spawning a worker.
    pub fn recover_abandoned_children(&mut self, parent: &RunId) -> Result<(), RunError> {
        for child in unsettled(&self.connection, parent)? {
            if matches!(
                self.run_projection(&child)?.state,
                Some(RunState::Running | RunState::Cancelling)
            ) {
                let tx = self
                    .connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                crate::recovery::recover_run(
                    &tx,
                    &self.blobs,
                    &child,
                    &now(&tx)?,
                    &mut Default::default(),
                )?;
                tx.commit()?;
            }
        }
        Ok(())
    }
}

impl Store {
    /// Release queued reservations under a quarantined parent without changing an ambiguous
    /// child's disposition or treating it as an operator cancellation.
    pub fn close_quarantined_queue(&mut self, parent: &RunId) -> Result<(), RunError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if journal::projection(&tx, parent.as_str())?.state != Some(RunState::BlockedUnknown) {
            return Err(RunError::Conflict("parent is not quarantined"));
        }
        for child in unsettled(&tx, parent)? {
            let p = journal::projection(&tx, child.as_str())?;
            if p.state == Some(RunState::Queued) {
                cancel(&tx, &child, p)?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    /// Cancel children before closing a parent. Unknown provider outcomes keep both quarantined.
    pub fn quiesce_children(&mut self, parent: &RunId) -> Result<Option<RunState>, RunError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = None;
        for child in unsettled(&tx, parent)? {
            let p = journal::projection(&tx, child.as_str())?;
            cancel(&tx, &child, p)?;
            match journal::projection(&tx, child.as_str())?.state {
                Some(RunState::BlockedUnknown) => pending = Some(RunState::BlockedUnknown),
                Some(RunState::Cancelled | RunState::Failed | RunState::Succeeded) => {}
                _ if pending.is_none() => pending = Some(RunState::Cancelling),
                _ => {}
            }
        }
        tx.commit()?;
        Ok(pending)
    }
}

/// Snapshot restore must never turn historical child requests into live provider work.
pub(crate) fn close_restored_children(
    db: &mut Connection,
    blobs: &crate::artifact::Blobs,
) -> Result<(), Error> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let at = now(&tx).map_err(|_| Error::Invalid)?;
    let mut cursor = String::new();
    loop {
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT c.child,c.parent FROM workflow_children c JOIN views v
            ON v.run_id=c.child AND v.key=c.child AND v.collection='run' WHERE c.child>?1
            AND json_extract(v.value,'$.state') NOT IN ('succeeded','failed','cancelled')
            ORDER BY c.child LIMIT 1",
                [&cursor],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((child, parent)) = row else { break };
        cursor.clone_from(&child);
        let child: RunId = child.parse().map_err(|_| Error::Invalid)?;
        let parent: RunId = parent.parse().map_err(|_| Error::Invalid)?;
        let p = journal::projection(&tx, child.as_str())?;
        if matches!(p.state, Some(RunState::Running | RunState::Cancelling)) {
            crate::recovery::recover_run(&tx, blobs, &child, &at, &mut Default::default())?;
        }
        let p = journal::projection(&tx, child.as_str())?;
        if p.state == Some(RunState::BlockedUnknown) {
            if journal::projection(&tx, parent.as_str())?.state != Some(RunState::BlockedUnknown) {
                transition(
                    &tx,
                    &parent,
                    RunState::BlockedUnknown,
                    "child_restored_unknown",
                    None,
                )
                .map_err(|_| Error::Invalid)?;
            }
        } else {
            cancel(&tx, &child, p).map_err(|_| Error::Invalid)?;
        }
    }
    tx.commit()?;
    Ok(())
}
