//! Privileged local owner adjudication. Evidence, the receipt, the resolution and the
//! idempotency reply are committed together. This operation never executes or resumes a run.
use crate::{
    Error, Store, Writer, artifact, journal,
    runs::{self, Authority, Role, RunError, RunView},
    write_event,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tenon_core::{Counter, EffectId, RunId};
use tenon_effects::SealedEffect;
use tenon_protocol::{Event, RunState};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Disposition {
    Succeeded,
    Failed,
    Unsent,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    /// An observed receipt, authoritative status or other basis for the external disposition.
    pub observation: String,
    /// How the reviewing operator established the external runner and its descendants stopped.
    pub quiescence: String,
    /// The risk accepted by the adjudicating principal and any evidence limitations.
    pub risk_attribution: String,
}
impl Evidence {
    pub fn digest(&self) -> Result<String, RunError> {
        Ok(format!("{:x}", Sha256::digest(serde_jcs::to_vec(self)?)))
    }
    fn valid(&self) -> bool {
        [&self.observation, &self.quiescence, &self.risk_attribution]
            .iter()
            .all(|s| !s.trim().is_empty() && s.len() <= 16384)
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adjudication {
    pub expected_seq: Counter,
    pub effect_id: EffectId,
    pub seal: String,
    pub disposition: Disposition,
    pub evidence_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
}
pub(crate) fn event(
    id: &RunId,
    seq: Counter,
    generation: Counter,
    at: &str,
    kind: &str,
    data: Value,
) -> Result<Event, RunError> {
    Ok(Event {
        version: 1,
        run_id: id.clone(),
        seq: seq.next().ok_or(Error::Invalid)?,
        generation,
        at: at.into(),
        kind: kind.into(),
        caused_by: None,
        effect_id: data
            .get("effect_id")
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()?,
        data: serde_json::from_value(data)?,
        projection_delta_ref: None,
    })
}

impl Store {
    pub fn adjudicate(
        &mut self,
        authority: &Authority,
        id: &RunId,
        body: &Adjudication,
        key: &str,
    ) -> Result<RunView, RunError> {
        if authority.role != Role::Operator
            || authority.workspace.is_some()
            || authority.principal != self.owner_id()?
        {
            return Err(RunError::Denied);
        }
        let proof = match &body.evidence {
            Some(e) => e.clone(),
            None => serde_json::from_slice(
                &self
                    .read_artifact(&body.evidence_ref)
                    .map_err(|_| RunError::Invalid("unknown or invalid evidence"))?,
            )
            .map_err(|_| RunError::Invalid("invalid evidence document"))?,
        };
        if !proof.valid() || proof.digest()? != body.evidence_ref {
            return Err(RunError::Invalid("invalid evidence or evidence digest"));
        }
        let bytes = self
            .read_artifact(&body.seal)
            .map_err(|_| RunError::Invalid("unknown effect seal"))?;
        let seal = SealedEffect::verify_json(&bytes, &body.seal, 1 << 20)
            .map_err(|_| RunError::Invalid("invalid original seal"))?;
        let original = seal.effect();
        if &original.run_id != id || original.effect_id != body.effect_id {
            return Err(RunError::Invalid("seal belongs to a different effect"));
        }
        let op = format!("/v1/runs/{}/reconcile", id.as_str());
        let hash = runs::fingerprint(
            &json!({"expected_seq":body.expected_seq,"effect_id":body.effect_id,"seal":body.seal,"disposition":body.disposition,"evidence_ref":body.evidence_ref}),
        )?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(saved) = runs::cached(&tx, authority, &op, key, &hash)? {
            return Ok(saved);
        }
        let p = journal::projection(&tx, id.as_str())?;
        if p.state != Some(RunState::BlockedUnknown)
            || p.attempt_active
            || p.last_seq != body.expected_seq
        {
            return Err(RunError::Conflict(
                "run or projection no longer eligible for adjudication",
            ));
        }
        let current:Option<String>=tx.query_row("SELECT json_extract(value,'$.to') FROM views WHERE run_id=?1 AND collection='effect' AND key=?2 AND json_extract(value,'$.seal')=?3",
            params![id.as_str(),body.effect_id.as_str(),body.seal],|r|r.get(0)).optional()?;
        if current.as_deref() != Some("unknown") {
            return Err(RunError::Conflict(
                "effect no longer has unknown disposition",
            ));
        }
        let live_children:bool=tx.query_row("SELECT exists(SELECT 1 FROM workflow_children c JOIN views v ON v.run_id=c.child AND v.collection='run' AND v.key=c.child WHERE c.parent=?1 AND json_extract(v.value,'$.state') NOT IN ('cancelled','failed','succeeded'))",[id.as_str()],|r|r.get(0))?;
        if live_children {
            return Err(RunError::Conflict(
                "child execution requires resolution first",
            ));
        }
        let at: String = tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
            r.get(0)
        })?;
        artifact::put(
            &tx,
            &self.blobs,
            "application/json",
            &serde_jcs::to_vec(&proof)?,
        )?;
        let receipt = json!({"version":1,"kind":"operator_adjudication","actor":authority.principal,
            "run_id":id,"effect_id":body.effect_id,"seal":body.seal,"generation":original.generation,
            "disposition":body.disposition,"evidence_ref":body.evidence_ref,"observed_at":at});
        let receipt = artifact::put(
            &tx,
            &self.blobs,
            "application/json",
            &serde_jcs::to_vec(&receipt)?,
        )?;
        let settled = event(
            id,
            p.last_seq,
            p.generation,
            &at,
            "effect.transition",
            json!({"from":"unknown","to":body.disposition,"reason":"operator_adjudication","effect_id":body.effect_id,"seal":body.seal,"receipt_ref":receipt.digest}),
        )?;
        write_event(&tx, &settled, p.generation, Writer::Coordinator)?;
        let unresolved:bool=tx.query_row("SELECT exists(SELECT 1 FROM views WHERE run_id=?1 AND collection='effect' AND json_extract(value,'$.to') IN ('dispatching','unknown'))",[id.as_str()],|r|r.get(0))?;
        if !unresolved {
            let resolved = event(
                id,
                settled.seq,
                p.generation,
                &at,
                "run.transition",
                json!({"from":"blocked_unknown","to":"interrupted","reason":"audited_quiescence"}),
            )?;
            write_event(
                &tx,
                &resolved,
                p.generation,
                Writer::Reconciliation(&receipt.digest),
            )?;
        }
        let result = runs::view(&tx, id, authority)?;
        runs::remember(&tx, authority, &op, key, &hash, &result)?;
        tx.commit()?;
        Ok(result)
    }
}
