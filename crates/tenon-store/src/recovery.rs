use crate::{Error, Store, journal};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tenon_core::RunId;
use tenon_kernel::Projection;
use tenon_protocol::{Event, RunState};

#[derive(Debug, Default, Serialize)]
pub struct RecoveryReport {
    pub interrupted: u64,
    pub quarantined: u64,
    pub unsent_effects: u64,
    pub unknown_effects: u64,
}

impl Store {
    /// Recover abandoned attempts under the exclusive home lock, before starting any workers.
    /// Each run is atomic. A subsequent pass resumes after any previously committed runs.
    pub fn recover(&mut self, at: &str) -> Result<RecoveryReport, Error> {
        let mut report = RecoveryReport::default();
        let mut cursor = String::new();
        loop {
            let id: Option<String> = self.connection.query_row(
                "SELECT run_id FROM views WHERE run_id > ?1 AND collection='run' AND key=run_id
                 AND json_extract(value,'$.state') IN
                 ('running','awaiting_approval','verifying','cancelling','interrupted','blocked_unknown')
                 ORDER BY run_id LIMIT 1", [&cursor], |row| row.get(0),
            ).optional()?;
            let Some(id) = id else { break };
            let run: RunId = id.parse().map_err(|_| Error::Invalid)?;
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            recover_run(&tx, &self.blobs, &run, at, &mut report)?;
            tx.commit()?;
            cursor = id;
        }
        Ok(report)
    }

    /// The caller owns the home and has not started a verifier in this process.
    pub fn recover_abandoned_verifier(&mut self, run: &RunId) -> Result<(), Error> {
        let lost:bool=self.connection.query_row("SELECT EXISTS(SELECT 1 FROM views WHERE run_id=?1 AND collection='effect'
            AND json_extract(value,'$.reason')='deterministic_verifier' AND json_extract(value,'$.to')='dispatching')",[run.as_str()],|r|r.get(0))?;
        if !lost {
            return Ok(());
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let at: String = tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
            r.get(0)
        })?;
        recover_run(&tx, &self.blobs, run, &at, &mut Default::default())?;
        tx.commit()?;
        Ok(())
    }
    pub fn recover_now(&mut self) -> Result<RecoveryReport, Error> {
        let at: String = self.connection.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
            [],
            |row| row.get(0),
        )?;
        self.recover(&at)
    }
}

pub(crate) fn recover_run(
    db: &rusqlite::Transaction<'_>,
    blobs: &crate::artifact::Blobs,
    run: &RunId,
    at: &str,
    report: &mut RecoveryReport,
) -> Result<(), Error> {
    recover_attempt(db, blobs, run, at, report, true)
}

pub(crate) fn recover_snapshot_run(
    db: &rusqlite::Transaction<'_>,
    blobs: &crate::artifact::Blobs,
    run: &RunId,
    at: &str,
) -> Result<(), Error> {
    recover_attempt(db, blobs, run, at, &mut RecoveryReport::default(), false)
}
fn recover_attempt(
    db: &rusqlite::Transaction<'_>,
    blobs: &crate::artifact::Blobs,
    run: &RunId,
    at: &str,
    report: &mut RecoveryReport,
    preserve_checkpoint: bool,
) -> Result<(), Error> {
    let mut projection = journal::projection(db, run.as_str())?;
    let original = projection.state.ok_or(Error::Invalid)?;
    // These checkpoints bracket the filesystem claim. Dispatching always follows
    // the normal quarantine path; a completed receipt is safe to feed to inference.
    if preserve_checkpoint
        && !projection.cancel_requested
        && let Some((phase, digest)) = crate::plugin_effects::native_write_marker(db, run)?
    {
        let item = crate::artifact::lookup(db, &digest)?.ok_or(Error::ArtifactNotFound)?;
        let seal = tenon_effects::SealedEffect::verify_json(&blobs.read(&item)?, &digest, 1 << 20)
            .map_err(|_| Error::Invalid)?;
        let effect = seal.effect();
        if effect.run_id != *run
            || effect.generation != projection.generation
            || !(matches!(effect.operation, tenon_effects::Operation::Write { .. })
                && effect.adapter_id == "workspace_write"
                || matches!(
                    effect.operation,
                    tenon_effects::Operation::Mcp { .. } | tenon_effects::Operation::Plugin { .. }
                ) && crate::plugin_effects::native_tool_context(db, &seal)?.is_some())
        {
            return Err(Error::Invalid);
        }
        if effect.expires_at.as_str() <= at {
            let from = match phase.as_str() {
                "native_write_review" | "native_tool_review" => Some("awaiting_approval"),
                "native_write_granted" | "native_tool_granted" => Some("authorized"),
                _ => None,
            };
            if let Some(from) = from {
                append_recovery_event(
                    db,
                    run,
                    &mut projection,
                    at,
                    "effect.transition",
                    json!({"from":from,"to":"unsent","reason":"native_write_expired","effect_id":effect.effect_id,"seal":digest}),
                )?;
                report.unsent_effects += 1;
            }
            append_recovery_event(
                db,
                run,
                &mut projection,
                at,
                "run.transition",
                json!({"from":original,"to":"failed","reason":"native_write_expired"}),
            )?;
        }
        return Ok(());
    }
    let mcp:Option<String>=db.query_row("SELECT coalesce(json_extract(value,'$.pinned_revisions.mcp_seal'),json_extract(value,'$.pinned_revisions.keyed_seal')) FROM views WHERE run_id=?1 AND collection='run' AND key='admission'",[run.as_str()],|row|row.get(0)).optional()?.flatten();
    let delegated:Option<String>=db.query_row("SELECT json_extract(value,'$.pinned_revisions.codex_seal') FROM views WHERE run_id=?1 AND collection='run' AND key='admission'",[run.as_str()],|r|r.get(0)).optional()?.flatten();
    let command:Option<String>=db.query_row("SELECT json_extract(value,'$.pinned_revisions.command_seal') FROM views WHERE run_id=?1 AND collection='run' AND key='admission'",[run.as_str()],|r|r.get(0)).optional()?.flatten();
    let mut ambiguous =
        original == RunState::BlockedUnknown || external_runner_at_loss(db, run, projection)?;
    let mut cursor = String::new();
    loop {
        let next: Option<(String,String,String,String)> = db.query_row(
            "SELECT key, json_extract(value,'$.to'), json_extract(value,'$.seal'),json_extract(value,'$.reason') FROM views
             WHERE run_id=?1 AND collection='effect' AND key>?2
             AND json_extract(value,'$.to') IN ('prepared','awaiting_approval','authorized','intent_recorded','dispatching','unknown')
             ORDER BY key LIMIT 1",
            params![run.as_str(), cursor], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?,row.get(3)?))
        ).optional()?;
        let Some((id, from, seal, reason)) = next else {
            break;
        };
        cursor.clone_from(&id);
        if from == "unknown" {
            ambiguous = true;
            continue;
        }
        let to = if from == "dispatching" {
            ambiguous = true;
            report.unknown_effects += 1;
            "unknown"
        } else {
            report.unsent_effects += 1;
            "unsent"
        };
        let mut data =
            json!({"from":from,"to":to,"reason":"runtime_lost","effect_id":id,"seal":seal});
        if matches!(
            reason.as_str(),
            "native_write_dispatch" | "native_write_intent"
        ) {
            let item = crate::artifact::lookup(db, &seal)?.ok_or(Error::ArtifactNotFound)?;
            let writer =
                tenon_effects::SealedEffect::verify_json(&blobs.read(&item)?, &seal, 1 << 20)
                    .map_err(|_| Error::Invalid)?;
            let effect = writer.effect();
            if effect.run_id != *run
                || effect.effect_id.as_str() != id
                || effect.adapter_id != "workspace_write"
                || !matches!(effect.operation, tenon_effects::Operation::Write { .. })
            {
                return Err(Error::Invalid);
            }
            let item = crate::artifact::lookup(db, &effect.policy_revision)?
                .ok_or(Error::ArtifactNotFound)?;
            let ctx: Value = serde_json::from_slice(&blobs.read(&item)?)?;
            let receipt = json!({"effect_id":effect.effect_id,"seal":seal,"run_id":run,"generation":effect.generation,"adapter_revision":effect.adapter_revision,
                "provider_receipt_ref":ctx["provider_receipt"],"tool_call_id":ctx["call_id"],"disposition":to,"observed_at":at,"reason":"runtime_lost"});
            data["receipt_ref"] = json!(
                crate::artifact::put(db, blobs, "application/json", &serde_jcs::to_vec(&receipt)?)?
                    .digest
            );
        }
        if mcp.as_deref() == Some(&seal)
            || matches!(
                reason.as_str(),
                "native_tool_intent" | "native_tool_dispatch"
            )
        {
            let item = crate::artifact::lookup(db, &seal)?.ok_or(Error::ArtifactNotFound)?;
            let effect = tenon_effects::SealedEffect::verify_json(
                &blobs.read(&item)?,
                &seal,
                crate::mcp::MAX_SEAL_BYTES,
            )
            .map_err(|_| Error::Invalid)?;
            if &effect.effect().run_id != run || effect.effect().effect_id.as_str() != id {
                return Err(Error::Invalid);
            }
            let mut receipt = crate::mcp::receipt(&effect, to, None, at);
            crate::plugin_effects::link_native_receipt(db, blobs, &effect, &mut receipt)?;
            let artifact =
                crate::artifact::put(db, blobs, "application/json", &serde_jcs::to_vec(&receipt)?)?;
            data["receipt_ref"] = json!(artifact.digest);
        }
        if delegated.as_deref() == Some(&seal) {
            data["receipt_ref"] = json!(crate::codex::recover(db, blobs, &seal, to, at)?);
        }
        if command.as_deref() == Some(&seal) {
            data["receipt_ref"] =
                json!(crate::commands::recovery_receipt(db, blobs, &seal, to, at)?);
        }
        append_recovery_event(db, run, &mut projection, at, "effect.transition", data)?;
    }
    let next = if ambiguous {
        report.quarantined += 1;
        RunState::BlockedUnknown
    } else {
        RunState::Interrupted
    };
    if next != original {
        append_recovery_event(
            db,
            run,
            &mut projection,
            at,
            "run.transition",
            json!({"from":original, "to":next, "reason":"runtime_lost"}),
        )?;
        if next == RunState::Interrupted {
            report.interrupted += 1;
        }
    }
    Ok(())
}

/// Losing the coordinator process alone cannot prove that its external runner has stopped.
fn external_runner_at_loss(
    db: &Connection,
    run: &RunId,
    projection: Projection,
) -> Result<bool, Error> {
    if !projection.attempt_active {
        return Ok(false);
    }
    // The opaque reference may have appeared on creation and been omitted on activation.
    let bound: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM events WHERE run_id=?1
         AND json_extract(envelope,'$.kind')='attempt.transition'
         AND json_extract(envelope,'$.generation')=?2
         AND json_extract(envelope,'$.data.runner_ref') IS NOT NULL)",
        params![run.as_str(), String::from(projection.generation)],
        |row| row.get(0),
    )?;
    if !bound {
        return Ok(false);
    }
    db.query_row(
        "SELECT coalesce(json_extract(value,'$.to'),json_extract(value,'$.state')) NOT IN ('completed','aborted')
         FROM views WHERE run_id=?1 AND collection='attempt' AND key=?2",
        params![run.as_str(), String::from(projection.generation)], |row| row.get(0)
    ).map_err(Into::into)
}

pub(crate) fn append_recovery_event(
    db: &Connection,
    run: &RunId,
    projection: &mut Projection,
    at: &str,
    kind: &str,
    data: Value,
) -> Result<(), Error> {
    let data: Map<String, Value> = serde_json::from_value(data)?;
    let seq = projection.last_seq.next().ok_or(Error::Invalid)?;
    let event = Event {
        version: 1,
        run_id: run.clone(),
        seq,
        generation: projection.generation,
        kind: kind.into(),
        at: at.into(),
        data,
        caused_by: None,
        effect_id: None,
        projection_delta_ref: None,
    };
    journal::append(db, *projection, &event)?;
    // Only the sequence changes on effect events; the run transition is always the final event.
    projection.last_seq = seq;
    Ok(())
}
