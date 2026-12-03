//! Journal-backed dispatches for installed capability-free local tools.
use crate::{Error, Store, Writer, journal, recovery, write_event};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tenon_core::Counter;
use tenon_effects::{Idempotency, Operation, SealedEffect};
use tenon_protocol::{Event, RunState};

pub enum Step<'a> {
    Prepare,
    Grant,
    Deny,
    Revoke,
    Claim,
    Succeeded(&'a str),
    Failed(&'a str),
}

fn policy(db: &Connection, id: &str, revision: &str) -> Result<Vec<u8>, Error> {
    // A disable followed by reactivation of the same bytes changes this epoch.
    let epoch: Option<i64> = db.query_row(
        "SELECT max(a.seq) FROM plugins p JOIN plugin_audit a ON a.id=p.id
         AND a.revision=p.active AND a.action='activate' WHERE p.id=?1 AND p.active=?2",
        params![id, revision],
        |row| row.get(0),
    )?;
    let policy = json!({"profile":"tenon.local-capability-free-tool.v1","activation":epoch.ok_or(Error::Stale)?.to_string()});
    Ok(serde_jcs::to_vec(&policy)?)
}

struct WriterContext<'a, 'db> {
    tx: &'a Transaction<'db>,
    seal: &'a SealedEffect,
    at: String,
}
impl WriterContext<'_, '_> {
    fn append(&self, kind: &str, data: Value, claim_generation: bool) -> Result<(), Error> {
        let e = self.seal.effect();
        let state = journal::projection(self.tx, e.run_id.as_str())?;
        let event = Event {
            version: 1,
            run_id: e.run_id.clone(),
            seq: state.last_seq.next().ok_or(Error::Invalid)?,
            generation: if claim_generation {
                state.generation.next().ok_or(Error::Invalid)?
            } else {
                state.generation
            },
            kind: kind.into(),
            at: self.at.clone(),
            data: serde_json::from_value(data)?,
            caused_by: None,
            effect_id: (kind != "run.transition").then(|| e.effect_id.clone()),
            projection_delta_ref: None,
        };
        write_event(self.tx, &event, state.generation, Writer::Coordinator)
    }
    fn run(&self, from: &str, to: &str, why: &str) -> Result<(), Error> {
        self.append(
            "run.transition",
            json!({"from":from,"to":to,"reason":why}),
            from == "queued" && to == "running",
        )
    }
    fn effect(
        &self,
        from: Option<&str>,
        to: &str,
        why: &str,
        receipt: Option<&str>,
    ) -> Result<(), Error> {
        let mut data = json!({"from":from,"to":to,"reason":why,"effect_id":self.seal.effect().effect_id,"seal":self.seal.digest()});
        if let Some(receipt) = receipt {
            data["receipt_ref"] = json!(receipt)
        }
        self.append("effect.transition", data, false)
    }
    fn decide(&self, decision: &str) -> Result<(), Error> {
        let e = self.seal.effect();
        let data = json!({
            "approval_id": format!("ap_{}",ulid::Ulid::new()),
            "effect_id": e.effect_id,
            "seal": self.seal.digest(),
            "decision": decision,
            "principal": e.principal,
            "expires_at": e.expires_at
        });
        self.append("approval.decision", data, false)
    }
}

impl Store {
    pub fn plugin_policy_revision(&mut self, id: &str, revision: &str) -> Result<String, Error> {
        let bytes = policy(&self.connection, id, revision)?;
        Ok(self.put_artifact("application/json", &bytes)?.digest)
    }

    pub fn plugin_effect_state(&self, seal: &SealedEffect) -> Result<Value, Error> {
        let e = seal.effect();
        let row: String = self
            .connection
            .query_row(
                "SELECT value FROM views WHERE run_id=?1 AND collection='effect'
             AND key=?2 AND json_extract(value,'$.seal')=?3",
                params![e.run_id.as_str(), e.effect_id.as_str(), seal.digest()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error::Stale)?;
        Ok(serde_json::from_str(&row)?)
    }

    /// An abandoned prior claim cannot belong to another live local supervisor:
    /// opening the store acquired the exclusive home lock.
    pub fn recover_plugin_claim(&mut self, seal: &SealedEffect) -> Result<(), Error> {
        if self.plugin_effect_state(seal)?["to"] != "dispatching" {
            return Ok(());
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let at = now(&tx)?;
        recovery::recover_run(&tx, &seal.effect().run_id, &at, &mut Default::default())?;
        tx.commit()?;
        Ok(())
    }

    /// The trusted tool executor must validate capability intersection and operation
    /// schema before requesting a claim. A committed claim is single-use.
    pub fn plugin_step(&mut self, seal: &SealedEffect, step: Step<'_>) -> Result<(), Error> {
        let e = seal.effect();
        let Operation::Plugin {
            component_digest, ..
        } = &e.operation
        else {
            return Err(Error::Invalid);
        };
        if !e.capabilities.is_empty() || e.idempotency != Idempotency::Opaque {
            return Err(Error::Invalid);
        }
        let positive = matches!(step, Step::Prepare | Step::Grant | Step::Claim);
        if positive && self.open_workspace_root(&e.workspace_id)?.0.revision != e.workspace_revision
        {
            return Err(Error::Stale);
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = journal::projection(&tx, e.run_id.as_str())?;
        let at = now(&tx)?;
        let ctx = WriterContext { tx: &tx, seal, at };
        if matches!(step, Step::Prepare) {
            if state.state.is_some() || Counter::default().next() != Some(e.generation) {
                return Err(Error::Stale);
            }
        } else {
            if state.generation != e.generation || !state.attempt_active || state.cancel_requested {
                return Err(Error::Stale);
            }
            let bound: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM views WHERE run_id=?1 AND collection='run'
                 AND key='admission' AND json_extract(value,'$.pinned_revisions.plugin_seal')=?2)",
                params![e.run_id.as_str(), seal.digest()],
                |r| r.get(0),
            )?;
            if !bound {
                return Err(Error::Stale);
            }
        }
        if positive {
            let current: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM local_owner o,workspaces w,plugins p
                 JOIN plugin_versions v ON p.id=v.id AND p.active=v.revision
                 WHERE o.principal=?1 AND w.id=?2 AND w.revision=?3 AND p.id=?4
                 AND p.active=?5 AND v.component_digest=?6 AND julianday(?7)>julianday('now'))",
                params![
                    e.principal.as_str(),
                    e.workspace_id.as_str(),
                    e.workspace_revision,
                    e.adapter_id,
                    e.adapter_revision,
                    component_digest,
                    e.expires_at
                ],
                |r| r.get(0),
            )?;
            if !current
                || format!(
                    "{:x}",
                    Sha256::digest(policy(&tx, &e.adapter_id, &e.adapter_revision)?)
                ) != e.policy_revision
            {
                return Err(Error::Stale);
            }
        }
        match step {
            Step::Prepare => {
                let pins = json!({
                    "plugin_seal": seal.digest(),
                    "plugin": e.adapter_revision,
                    "workspace": e.workspace_revision,
                    "policy": e.policy_revision
                });
                ctx.append("run.transition",json!({"from":null,"to":"queued","reason":"local_tool_admitted","pinned_revisions":pins}),false)?;
                ctx.run("queued", "running", "local_owner")?;
                ctx.effect(None, "prepared", "sealed", None)?;
                ctx.effect(
                    Some("prepared"),
                    "awaiting_approval",
                    "explicit_grant_required",
                    None,
                )?;
                ctx.run("running", "awaiting_approval", "explicit_grant_required")?;
            }
            Step::Grant => {
                ctx.decide("grant")?;
                ctx.effect(
                    Some("awaiting_approval"),
                    "authorized",
                    "local_owner_grant",
                    None,
                )?;
                ctx.run("awaiting_approval", "running", "local_owner_grant")?;
            }
            Step::Deny => {
                ctx.decide("deny")?;
                ctx.effect(
                    Some("awaiting_approval"),
                    "denied",
                    "local_owner_deny",
                    None,
                )?;
                ctx.run("awaiting_approval", "failed", "local_owner_deny")?;
            }
            Step::Revoke => {
                ctx.decide("deny")?;
                ctx.effect(Some("authorized"), "unsent", "local_owner_revocation", None)?;
                ctx.run("running", "failed", "local_owner_revocation")?;
            }
            Step::Claim => {
                if state.state != Some(RunState::Running) {
                    return Err(Error::Stale);
                }
                let decision: Option<String> = tx.query_row(
                    "SELECT json_extract(envelope,'$.data.decision') FROM events WHERE run_id=?1
                     AND json_extract(envelope,'$.kind')='approval.decision'
                     AND json_extract(envelope,'$.generation')=?2 AND json_extract(envelope,'$.data.effect_id')=?3
                     AND json_extract(envelope,'$.data.seal')=?4 AND json_extract(envelope,'$.data.principal')=?5
                     AND json_extract(envelope,'$.data.expires_at')=?6 ORDER BY seq DESC LIMIT 1",
                    params![e.run_id.as_str(), String::from(e.generation), e.effect_id.as_str(),
                            seal.digest(), e.principal.as_str(), e.expires_at],
                    |row| row.get(0),
                ).optional()?;
                if decision.as_deref() != Some("grant") {
                    return Err(Error::Stale);
                }
                ctx.effect(
                    Some("authorized"),
                    "intent_recorded",
                    "local_tool_intent",
                    None,
                )?;
                ctx.effect(
                    Some("intent_recorded"),
                    "dispatching",
                    "local_tool_claim",
                    None,
                )?;
            }
            Step::Succeeded(receipt) | Step::Failed(receipt) => {
                let outcome = if matches!(step, Step::Succeeded(_)) {
                    "succeeded"
                } else {
                    "failed"
                };
                ctx.effect(
                    Some("dispatching"),
                    outcome,
                    "local_tool_receipt",
                    Some(receipt),
                )?;
                ctx.run("running", outcome, "local_tool_receipt")?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
fn now(db: &Connection) -> Result<String, Error> {
    Ok(
        db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
            r.get(0)
        })?,
    )
}

/// A restored journal is history. Revoke unclaimed grants and quarantine any
/// claimed tool effect before the restored database becomes visible.
pub(crate) fn recover_restored_tools(db: &mut Connection) -> Result<(), Error> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let at = now(&tx)?;
    let mut cursor = String::new();
    loop {
        let next: Option<String> = tx
            .query_row(
                "SELECT a.run_id FROM views a JOIN views r ON a.run_id=r.run_id
             WHERE a.collection='run' AND a.key='admission' AND a.run_id>?1
             AND json_extract(a.value,'$.pinned_revisions.plugin_seal') IS NOT NULL
             AND r.collection='run' AND r.key=r.run_id
             AND json_extract(r.value,'$.attempt_active')=1 ORDER BY a.run_id LIMIT 1",
                [&cursor],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = next else { break };
        recovery::recover_run(
            &tx,
            &id.parse().map_err(|_| Error::Invalid)?,
            &at,
            &mut Default::default(),
        )?;
        cursor = id;
    }
    tx.commit()?;
    Ok(())
}
