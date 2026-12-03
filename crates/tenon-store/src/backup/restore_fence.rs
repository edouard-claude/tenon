//! Fence work represented by the imported snapshot before publishing the restored database.
use crate::{Error, Store, artifact, journal, recovery};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use tenon_core::RunId;
use tenon_protocol::RunState;
use tenon_scheduler::{DateTime, Utc};

const CURSOR_RECEIPT: &str = "application/vnd.tenon.restored-schedule-cursor+json";

pub(super) fn apply(
    db: &mut Connection,
    blobs: &artifact::Blobs,
    version: i64,
) -> Result<(), Error> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let at = crate::plugin_effects::now(&tx)?;
    // Pre-v7 snapshots have schedules, but no managed text request table.
    let query = if version >= 7 {
        "SELECT r.run_id FROM views r JOIN views a ON a.run_id=r.run_id AND a.collection='run' AND a.key='admission'
         WHERE r.collection='run' AND r.key=r.run_id AND r.run_id>?1 AND json_extract(r.value,'$.state') NOT IN ('succeeded','failed','cancelled','blocked_unknown')
         AND (json_type(a.value,'$.pinned_revisions.workflow')='text' OR EXISTS(SELECT 1 FROM run_requests q WHERE q.run_id=r.run_id)) ORDER BY r.run_id LIMIT 1"
    } else {
        "SELECT r.run_id FROM views r JOIN views a ON a.run_id=r.run_id AND a.collection='run' AND a.key='admission'
         WHERE r.collection='run' AND r.key=r.run_id AND r.run_id>?1 AND json_extract(r.value,'$.state') NOT IN ('succeeded','failed','cancelled','blocked_unknown')
         AND json_type(a.value,'$.pinned_revisions.workflow')='text' ORDER BY r.run_id LIMIT 1"
    };
    let mut cursor = String::new();
    loop {
        let next: Option<String> = tx.query_row(query, [&cursor], |r| r.get(0)).optional()?;
        let Some(next) = next else {
            break;
        };
        cursor = next;
        let id = cursor.parse().map_err(|_| Error::Invalid)?;
        fence_run(&tx, blobs, &id, &at)?;
    }
    fence_cursors(&tx, blobs, &at)?;
    tx.commit()?;
    Ok(())
}
fn fence_run(
    tx: &Transaction<'_>,
    blobs: &artifact::Blobs,
    id: &RunId,
    at: &str,
) -> Result<(), Error> {
    let p = journal::projection(tx, id.as_str())?;
    if p.state != Some(RunState::Queued) {
        recovery::recover_snapshot_run(tx, blobs, id, at)?;
    }
    let mut p = journal::projection(tx, id.as_str())?;
    if !matches!(p.state, Some(RunState::Queued | RunState::Interrupted)) {
        return Ok(());
    }
    let from = p.state;
    recovery::append_recovery_event(
        tx,
        id,
        &mut p,
        at,
        "run.transition",
        json!({"from":from,"to":"cancelling","reason":"snapshot_restore_fence"}),
    )?;
    let mut p = journal::projection(tx, id.as_str())?;
    recovery::append_recovery_event(
        tx,
        id,
        &mut p,
        at,
        "run.transition",
        json!({"from":"cancelling","to":"cancelled","reason":"snapshot_local_execution_closed"}),
    )
}
fn fence_cursors(tx: &Transaction<'_>, blobs: &artifact::Blobs, at: &str) -> Result<(), Error> {
    let now = at.parse::<DateTime<Utc>>().map_err(|_| Error::Invalid)?;
    let mut key = String::new();
    loop {
        let next:Option<(String,String,String,String)>=tx.query_row("SELECT id,revision,principal,cursor_utc FROM schedules WHERE id>?1 ORDER BY id LIMIT 1",[&key],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
        let Some((id, revision, principal, from)) = next else {
            break;
        };
        key = id;
        if from.parse::<DateTime<Utc>>().map_err(|_| Error::Invalid)? >= now {
            continue;
        }
        // A second copy cannot establish which intervening slots the original owner dispatched.
        let receipt = json!({"version":1,"kind":"snapshot_schedule_cursor","schedule_id":key,"schedule_revision":revision,"principal":principal,"from_exclusive":from,"through_inclusive":at,"reason":"original_fire_dispositions_unobserved"});
        artifact::put(tx, blobs, CURSOR_RECEIPT, &serde_jcs::to_vec(&receipt)?)?;
        tx.execute(
            "UPDATE schedules SET cursor_utc=?2 WHERE id=?1",
            params![key, at],
        )?;
    }
    Ok(())
}
impl Store {
    /// Page the immutable timing intervals suppressed at explicit snapshot import.
    pub fn restored_schedule_cursors(
        &self,
        after: Option<&str>,
        limit: u8,
    ) -> Result<Vec<Value>, Error> {
        if !(1..=100).contains(&limit) {
            return Err(Error::Invalid);
        }
        let mut q=self.connection.prepare("SELECT digest FROM artifacts WHERE content_type=?1 AND digest>?2 ORDER BY digest LIMIT ?3")?;
        let mut rows = q.query(params![CURSOR_RECEIPT, after.unwrap_or(""), limit])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let digest: String = row.get(0)?;
            let bytes = self
                .read_artifact_with_limit(&digest, 4096)?
                .ok_or(Error::Invalid)?;
            let receipt: Value = serde_json::from_slice(&bytes)?;
            result.push(json!({"receipt_ref":digest,"receipt":receipt}));
        }
        Ok(result)
    }
}
