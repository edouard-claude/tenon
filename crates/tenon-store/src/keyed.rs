//! The local Tenon run-admission adapter commits the target run and its acceptance proof together.
use crate::{Error, Store, Writer, artifact, journal, plugin_effects, runs, write_event};
use plugin_effects::Step;
use runs::{Authority, Role, RunError, RunView, StartRun};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tenon_effects::{Idempotency, Operation, SealedEffect};
use tenon_protocol::RunState;

pub const ADAPTER: &str = "tenon_local_admission";
pub const TOOL: &str = "tenon.run.start";
const DESTINATION: &str = "/v1/runs";
pub fn revision() -> String {
    format!(
        "{:x}",
        Sha256::digest(b"tenon.local.admission.v1|POST /v1/runs|canonical StartRun|86400")
    )
}
pub fn is_local(seal: &SealedEffect) -> bool {
    let e = seal.effect();
    e.idempotency == Idempotency::IdempotentKey
        && e.adapter_id == ADAPTER
        && e.adapter_revision == revision()
        && e.capabilities == ["mcp_invoke"]
        && matches!(&e.operation,Operation::Mcp{connection_id,tool_name,descriptor_digest,..}
            if connection_id==ADAPTER && tool_name==TOOL && descriptor_digest==&e.adapter_revision)
}
pub fn request(seal: &SealedEffect) -> Result<(String, StartRun), Error> {
    if !is_local(seal) {
        return Err(Error::Invalid);
    }
    let Operation::Mcp { input, .. } = &seal.effect().operation else {
        return Err(Error::Invalid);
    };
    let mut args = input.clone();
    let key = format!("tenon-keyed-{}", seal.effect().effect_id.as_str());
    if args.remove("idempotency_key") != Some(json!(key)) {
        return Err(Error::Invalid);
    }
    Ok((key, serde_json::from_value(Value::Object(args))?))
}
pub(crate) fn authority(db: &Connection, seal: &SealedEffect) -> Result<(), Error> {
    let e = seal.effect();
    let (key, body) = request(seal)?;
    let body_ref = format!("{:x}", Sha256::digest(serde_jcs::to_vec(&body)?));
    let valid:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM keyed_claims k JOIN workspaces w ON w.id=k.workspace JOIN managed_sessions s ON s.id=k.session AND s.workspace=w.id JOIN local_owner o ON o.principal=k.actor WHERE k.seal=?1 AND k.source=?2 AND k.actor=?3 AND k.workspace=?4 AND k.revision=w.revision AND k.revision=?5 AND k.config=?6 AND k.session=?7 AND k.key=?8 AND k.request=?9)",params![seal.digest(),e.run_id.as_str(),e.principal.as_str(),e.workspace_id.as_str(),e.workspace_revision,e.policy_revision,body.session_id.as_str(),key,body_ref],|r|r.get(0))?;
    if valid { Ok(()) } else { Err(Error::Stale) }
}
impl Store {
    pub fn prepare_keyed(&mut self, seal: &SealedEffect) -> Result<(), Error> {
        let e = seal.effect();
        let (key, body) = request(seal)?;
        self.check_plugin_root(seal, &Step::Prepare)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let seal_ref =
            artifact::put(&tx, &self.blobs, "application/json", seal.canonical())?.digest;
        let body_ref = artifact::put(
            &tx,
            &self.blobs,
            "application/json",
            &serde_jcs::to_vec(&body)?,
        )?
        .digest;
        tx.execute(
            "INSERT INTO keyed_claims VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                seal_ref,
                e.run_id.as_str(),
                e.principal.as_str(),
                e.workspace_id.as_str(),
                e.workspace_revision,
                body.session_id.as_str(),
                body_ref,
                e.policy_revision,
                key
            ],
        )?;
        plugin_effects::apply_step(&tx, seal, Step::Prepare)?;
        tx.commit()?;
        Ok(())
    }
}

fn upstream_receipt(
    seal: &SealedEffect,
    request: &str,
    reply: &RunView,
    reply_ref: &str,
    at: &str,
) -> Value {
    let e = seal.effect();
    json!({"kind":"tenon.local.admission.accepted.v1","version":1,"run_id":e.run_id,"generation":e.generation,
        "effect_id":e.effect_id,"seal":seal.digest(),"principal":e.principal,"workspace_id":e.workspace_id,
        "workspace_revision":e.workspace_revision,"adapter_revision":e.adapter_revision,"policy_revision":e.policy_revision,
        "destination":DESTINATION,"idempotency_key":format!("tenon-keyed-{}",e.effect_id.as_str()),
        "request_ref":request,"result_ref":reply_ref,"external_ref":reply.id,"observed_at":at,"disposition":"succeeded"})
}
fn read(db: &Connection, blobs: &artifact::Blobs, digest: &str) -> Result<Vec<u8>, Error> {
    blobs.read(&artifact::lookup(db, digest)?.ok_or(Error::ArtifactNotFound)?)
}
fn accepted_at(db: &Connection, target: &tenon_core::RunId) -> Result<String, Error> {
    Ok(db.query_row("SELECT json_extract(envelope,'$.at') FROM events WHERE run_id=?1 AND json_extract(envelope,'$.seq')='1' AND json_extract(envelope,'$.data.reason')='request_admitted'",[target.as_str()],|r|r.get(0))?)
}
pub(crate) fn record_acceptance(
    tx: &Transaction<'_>,
    blobs: &artifact::Blobs,
    auth: &Authority,
    key: &str,
    hash: &str,
    config: &str,
    reply: &RunView,
) -> Result<(), RunError> {
    if !key.starts_with("tenon-keyed-") {
        return Ok(());
    }
    let bound: Option<(String, String, String)> = tx
        .query_row(
            "SELECT seal,request,config FROM keyed_claims WHERE actor=?1 AND key=?2",
            params![auth.principal.as_str(), key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((digest, expected_request, expected_config)) = bound else {
        return Ok(());
    };
    if expected_request != hash || expected_config != config {
        return Err(RunError::Denied);
    }
    let seal = SealedEffect::verify_json(
        &read(tx, blobs, &digest)?,
        &digest,
        crate::mcp::MAX_SEAL_BYTES,
    )
    .map_err(|_| Error::Invalid)?;
    let e = seal.effect();
    authority(tx, &seal)?;
    let active:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM views WHERE run_id=?1 AND key=?2 AND collection='effect' AND json_extract(value,'$.to')='dispatching' AND json_extract(value,'$.seal')=?3 AND julianday(?4)>julianday('now'))",params![e.run_id.as_str(),e.effect_id.as_str(),digest,e.expires_at],|r|r.get(0))?;
    let p = journal::projection(tx, e.run_id.as_str())?;
    if !active
        || p.state != Some(RunState::Running)
        || !p.attempt_active
        || p.cancel_requested
        || p.generation != e.generation
    {
        return Err(RunError::Denied);
    }
    let reply_ref =
        artifact::put(tx, blobs, "application/json", &serde_jcs::to_vec(reply)?)?.digest;
    let receipt = upstream_receipt(&seal, hash, reply, &reply_ref, &accepted_at(tx, &reply.id)?);
    let receipt_ref =
        artifact::put(tx, blobs, "application/json", &serde_jcs::to_vec(&receipt)?)?.digest;
    tx.execute(
        "INSERT INTO keyed_acceptances VALUES(?1,?2,?3,?4)",
        params![digest, reply.id.as_str(), receipt_ref, reply_ref],
    )?;
    Ok(())
}

fn dispute(
    tx: &Transaction<'_>,
    blobs: &artifact::Blobs,
    seal: &SealedEffect,
    state: &Value,
    observed: &str,
    authoritative: &str,
    at: &str,
) -> Result<(), RunError> {
    let e = seal.effect();
    let conflict = json!({"version":1,"kind":"admission_receipt_disputed","run_id":e.run_id,"effect_id":e.effect_id,
        "generation":e.generation,"seal":seal.digest(),"principal":e.principal,"observed_ref":observed,
        "authoritative_ref":authoritative,"observed_at":at,"disposition":"unknown"});
    let record = artifact::put(
        tx,
        blobs,
        "application/json",
        &serde_jcs::to_vec(&conflict)?,
    )?
    .digest;
    tx.execute(
        "INSERT INTO keyed_disputes VALUES(?1,?2,?3)",
        params![seal.digest(), record, at],
    )?;
    if state["to"] == "dispatching" {
        plugin_effects::apply_step(tx, seal, Step::Unknown(&record))?;
    }
    Ok(())
}
/// Only immutable acceptance is probed. An absent or expired row cannot cause a new admission.
impl Store {
    pub fn settle_keyed(
        &mut self,
        auth: &Authority,
        seal: &SealedEffect,
        config: &str,
        candidate: Option<&str>,
    ) -> Result<Value, RunError> {
        self.settle_keyed_at(auth, seal, config, candidate, None)
    }
    fn settle_keyed_at(
        &mut self,
        auth: &Authority,
        seal: &SealedEffect,
        config: &str,
        candidate: Option<&str>,
        clock: Option<i64>,
    ) -> Result<Value, RunError> {
        auth.authorize_write(self)?;
        let e = seal.effect();
        if auth.role != Role::Operator
            || auth.workspace.is_some()
            || e.policy_revision != config
            || e.principal != auth.principal
        {
            return Err(RunError::Denied);
        }
        if candidate.is_some_and(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err(RunError::Invalid("invalid receipt digest"));
        }
        if self.open_workspace_root(&e.workspace_id)?.0.revision != e.workspace_revision {
            return Err(RunError::Denied);
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        authority(&tx, seal)?;
        let state:String=tx.query_row("SELECT value FROM views WHERE run_id=?1 AND collection='effect' AND key=?2 AND json_extract(value,'$.seal')=?3",params![e.run_id.as_str(),e.effect_id.as_str(),seal.digest()],|r|r.get(0))?;
        let state: Value = serde_json::from_str(&state)?;
        let disputed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM keyed_disputes WHERE seal=?1)",
            [seal.digest()],
            |r| r.get(0),
        )?;
        if disputed {
            return Err(RunError::Unknown);
        }
        let (key, body) = request(seal)?;
        let hash = runs::fingerprint(&body)?;
        let row: Option<(String, String, String)> = tx
            .query_row(
                "SELECT target,receipt,reply FROM keyed_acceptances WHERE seal=?1",
                [seal.digest()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (target, receipt_ref, reply_ref) = row.ok_or(RunError::Unknown)?;
        let at: String = tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
            r.get(0)
        })?;
        let target: tenon_core::RunId = target.parse().map_err(|_| Error::Invalid)?;
        let admission = accepted_at(&tx, &target)?;
        let reply: RunView = serde_json::from_slice(&read(&tx, &self.blobs, &reply_ref)?)?;
        let receipt = upstream_receipt(seal, &hash, &reply, &reply_ref, &admission);
        let actual: Value = serde_json::from_slice(&read(&tx, &self.blobs, &receipt_ref)?)?;
        let source:Option<(String,String,String,String)>=tx.query_row("SELECT session_id,agent,input_ref,config_revision FROM run_requests WHERE run_id=?1",[target.as_str()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
        let target_input = format!("{:x}", Sha256::digest(serde_json::to_vec(&body.input)?));
        let mismatch = actual != receipt
            || reply.id != target
            || reply.session_id != body.session_id
            || reply.state != RunState::Queued
            || reply.generation.get() != 0
            || reply.last_seq.get() != 1
            || source
                != Some((
                    body.session_id.as_str().into(),
                    body.agent,
                    target_input,
                    config.into(),
                ))
            || candidate.is_some_and(|s| s != receipt_ref);
        if mismatch {
            dispute(
                &tx,
                &self.blobs,
                seal,
                &state,
                candidate.unwrap_or(&receipt_ref),
                &receipt_ref,
                &at,
            )?;
            tx.commit()?;
            return Err(RunError::Unknown);
        }
        let result = json!({"receipt_ref":receipt_ref,"receipt":receipt,"admission":reply});
        if state["to"] == "succeeded" && state["receipt_ref"] == receipt_ref {
            return Ok(result);
        }
        if !matches!(state["to"].as_str(), Some("unknown" | "dispatching")) {
            return Err(RunError::Denied);
        }
        // Compare the original principal, route, key and canonical request against the
        // adapter's independent 24-hour response cache without refreshing its expiry.
        let retained:Option<String>=tx.query_row("SELECT reply FROM idempotency WHERE actor=?1 AND operation=?2 AND key=?3 AND fingerprint=?4 AND expires_at>coalesce(?5,unixepoch())",params![auth.principal.as_str(),DESTINATION,key,hash,clock],|r|r.get(0)).optional()?;
        let saved: Value = serde_json::from_str(&retained.ok_or(RunError::Unknown)?)?;
        let window:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM events WHERE run_id=?1 AND json_extract(envelope,'$.kind')='effect.transition' AND json_extract(envelope,'$.data.to')='dispatching' AND json_extract(envelope,'$.data.seal')=?2 AND julianday(json_extract(envelope,'$.at')) BETWEEN julianday(coalesce(?3,unixepoch()),'unixepoch','-24 hours') AND julianday(coalesce(?3,unixepoch()+1),'unixepoch'))",params![e.run_id.as_str(),seal.digest(),clock],|r|r.get(0))?;
        if !window {
            return Err(RunError::Unknown);
        }
        if saved != result["admission"] {
            dispute(
                &tx,
                &self.blobs,
                seal,
                &state,
                &runs::fingerprint(&saved)?,
                &receipt_ref,
                &at,
            )?;
            tx.commit()?;
            return Err(RunError::Unknown);
        }
        if state["to"] == "dispatching" {
            plugin_effects::apply_step(&tx, seal, Step::Succeeded(&receipt_ref))?;
        } else {
            let p = journal::projection(&tx, e.run_id.as_str())?;
            if p.state != Some(RunState::BlockedUnknown) || p.attempt_active {
                return Err(RunError::Unknown);
            }
            let settled = crate::adjudication::event(
                &e.run_id,
                p.last_seq,
                p.generation,
                &at,
                "effect.transition",
                json!({"effect_id":e.effect_id,"seal":seal.digest(),"from":"unknown","to":"succeeded","receipt_ref":receipt_ref,"reason":"local_admission_proved_by_key"}),
            )?;
            write_event(&tx, &settled, p.generation, Writer::Coordinator)?;
            let resolved = crate::adjudication::event(
                &e.run_id,
                settled.seq,
                p.generation,
                &at,
                "run.transition",
                json!({"from":"blocked_unknown","to":"interrupted","reason":"local_admission_proved_by_key"}),
            )?;
            write_event(
                &tx,
                &resolved,
                p.generation,
                Writer::Reconciliation(&receipt_ref),
            )?;
        }
        tx.commit()?;
        Ok(result)
    }
}

pub(crate) fn close_restored_targets(
    db: &mut Connection,
    blobs: &artifact::Blobs,
) -> Result<(), Error> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let at: String = tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
        r.get(0)
    })?;
    let mut cursor = String::new();
    loop {
        let target:Option<String>=tx.query_row("SELECT a.target FROM keyed_acceptances a JOIN views v ON v.run_id=a.target AND v.key=a.target AND v.collection='run' WHERE a.target>?1 AND json_extract(v.value,'$.state') NOT IN ('succeeded','failed','cancelled') ORDER BY a.target LIMIT 1",[&cursor],|r|r.get(0)).optional()?;
        let Some(target) = target else {
            break;
        };
        cursor.clone_from(&target);
        let target: tenon_core::RunId = target.parse().map_err(|_| Error::Invalid)?;
        let p = journal::projection(&tx, target.as_str())?;
        if matches!(
            p.state,
            Some(
                RunState::Running
                    | RunState::Verifying
                    | RunState::Cancelling
                    | RunState::AwaitingApproval
            )
        ) {
            crate::recovery::recover_run(&tx, blobs, &target, &at, &mut Default::default())?;
        }
        let p = journal::projection(&tx, target.as_str())?;
        if p.state != Some(RunState::BlockedUnknown) {
            runs::cancel(&tx, &target, p).map_err(|_| Error::Invalid)?;
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests;
