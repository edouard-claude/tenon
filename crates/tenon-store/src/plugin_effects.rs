//! Journal-backed dispatches for installed capability-free local tools.
use crate::{Error, Store, Writer, journal, recovery, runs, write_event};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tenon_core::Counter;
use tenon_effects::{Idempotency, Operation, SealedEffect};
use tenon_protocol::{Event, RunState};

pub enum Step<'a> {
    Prepare,
    PrepareNode {
        node: &'a str,
        ordinal: u8,
        workflow_revision: &'a str,
    },
    ClaimNode {
        node: &'a str,
        ordinal: u8,
    },
    CloseNode,
    Grant,
    Deny,
    Revoke,
    Claim,
    NativeReserve,
    NativeClaim,
    Succeeded(&'a str),
    Failed(&'a str),
    Unknown(&'a str),
    Unsent(&'a str),
    CommandNeverStarted(&'a str),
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
            "approval_id": if matches!(decision,"grant"|"deny"){approval_id(self.seal)}else{format!("ap_{}",ulid::Ulid::new())},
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
        self.sealed_effect_state(seal)
    }
    pub fn sealed_effect_state(&self, seal: &SealedEffect) -> Result<Value, Error> {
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
        self.recover_abandoned_claim(seal)
    }

    /// The caller has established that no executor still owns this exact claim.
    pub fn recover_abandoned_claim(&mut self, seal: &SealedEffect) -> Result<(), Error> {
        if self.sealed_effect_state(seal)?["to"] != "dispatching" {
            return Ok(());
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let at = now(&tx)?;
        recovery::recover_run(
            &tx,
            &self.blobs,
            &seal.effect().run_id,
            &at,
            &mut Default::default(),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The trusted tool executor must validate capability intersection and operation
    /// schema before requesting a claim. A committed claim is single-use.
    pub fn plugin_step(&mut self, seal: &SealedEffect, step: Step<'_>) -> Result<(), Error> {
        if matches!(seal.effect().operation, Operation::DelegatedTurn { .. })
            && !matches!(step, Step::Grant | Step::Deny | Step::Revoke)
        {
            return Err(Error::Invalid);
        }
        self.check_plugin_root(seal, &step)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        apply_step(&tx, seal, step)?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn check_plugin_root(
        &self,
        seal: &SealedEffect,
        step: &Step<'_>,
    ) -> Result<(), Error> {
        let e = seal.effect();
        let positive = checks_authority(step);
        if positive && self.open_workspace_root(&e.workspace_id)?.0.revision != e.workspace_revision
        {
            return Err(Error::Stale);
        }
        Ok(())
    }
    pub fn pending_plugin_seal(&self, run: &tenon_core::RunId) -> Result<Option<String>, Error> {
        if let Some(seal) = self.pending_tool_seal(run, "$.pinned_revisions.plugin_seal")? {
            return Ok(Some(seal));
        }
        Ok(self
            .connection
            .query_row(
                "SELECT json_extract(e.value,'$.seal')
               FROM views n JOIN views e ON e.run_id=n.run_id AND e.collection='effect'
                AND json_extract(e.value,'$.seal')=json_extract(n.value,'$.output_ref')
               JOIN views p ON p.run_id=n.run_id AND p.collection='run' AND p.key=p.run_id
              WHERE n.collection='node' AND n.run_id=?1
                AND json_extract(n.value,'$.reason')='tool_approval_required'
                AND json_extract(e.value,'$.to')='awaiting_approval'
                AND json_extract(p.value,'$.state') IN ('running','awaiting_approval')
              ORDER BY n.key LIMIT 1",
                [run.as_str()],
                |row| row.get(0),
            )
            .optional()?)
    }
    pub fn pending_delegation_seal(
        &self,
        run: &tenon_core::RunId,
    ) -> Result<Option<String>, Error> {
        self.pending_tool_seal(run, "$.pinned_revisions.codex_seal")
    }
    pub fn pending_command_seal(&self, run: &tenon_core::RunId) -> Result<Option<String>, Error> {
        self.pending_tool_seal(run, "$.pinned_revisions.command_seal")
    }
    pub fn pending_keyed_seal(&self, run: &tenon_core::RunId) -> Result<Option<String>, Error> {
        self.pending_tool_seal(run, "$.pinned_revisions.keyed_seal")
    }
    pub fn pending_mcp_seal(&self, run: &tenon_core::RunId) -> Result<Option<String>, Error> {
        self.pending_tool_seal(run, "$.pinned_revisions.mcp_seal")
    }
    fn pending_tool_seal(
        &self,
        run: &tenon_core::RunId,
        path: &str,
    ) -> Result<Option<String>, Error> {
        Ok(self.connection.query_row("SELECT json_extract(a.value,?2) FROM views a
            JOIN views r ON r.run_id=a.run_id AND r.collection='run' AND r.key=r.run_id
            WHERE a.run_id=?1 AND a.collection='run' AND a.key='admission' AND json_extract(r.value,'$.state')='awaiting_approval'",[run.as_str(),path],|r|r.get(0)).optional()?.flatten())
    }
    pub fn approve_plugin_run(
        &mut self,
        id: &tenon_core::RunId,
        seal: &SealedEffect,
        body: &ApproveRequest,
        key: &str,
    ) -> Result<crate::runs::RunView, crate::runs::RunError> {
        use crate::runs::{self, Authority, RunError};
        let actor = Authority::local(self)?;
        let effect = seal.effect();
        if &effect.run_id != id
            || actor.principal != effect.principal
            || body.seal != seal.digest()
            || body.approval_id != approval_id(seal)
        {
            return Err(RunError::Denied);
        }
        let step = match body.decision {
            ApprovalChoice::Grant => Step::Grant,
            ApprovalChoice::Deny => Step::Deny,
        };
        self.check_plugin_root(seal, &step)
            .map_err(|_| RunError::Denied)?;
        let op = format!("/v1/runs/{}/approve", id.as_str());
        let hash = runs::fingerprint(body)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(view) = runs::cached(&tx, &actor, &op, key, &hash)? {
            return Ok(view);
        }
        let p = journal::projection(&tx, id.as_str())?;
        if p.last_seq != body.expected_seq || p.state != Some(RunState::AwaitingApproval) {
            return Err(RunError::Conflict("stale approval"));
        }
        apply_step(&tx, seal, step).map_err(|e| match e {
            Error::Stale => RunError::Conflict("approval expired, revoked or stale"),
            other => other.into(),
        })?;
        let result = runs::view(&tx, id, &actor)?;
        runs::remember(&tx, &actor, &op, key, &hash, &result)?;
        tx.commit()?;
        Ok(result)
    }
}
pub fn approval_id(seal: &SealedEffect) -> String {
    format!(
        "ap_{}",
        seal.effect()
            .effect_id
            .as_str()
            .split_once('_')
            .expect("typed effect id")
            .1
    )
}
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalChoice {
    Grant,
    Deny,
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveRequest {
    pub expected_seq: Counter,
    pub approval_id: String,
    pub seal: String,
    pub decision: ApprovalChoice,
}
fn checks_authority(step: &Step<'_>) -> bool {
    matches!(
        step,
        Step::Prepare
            | Step::PrepareNode { .. }
            | Step::Grant
            | Step::Claim
            | Step::NativeClaim
            | Step::ClaimNode { .. }
    )
}
/// Verify the same owner, workspace and activation/catalog revision at both grant and dispatch.
fn current_installed_tool(tx: &Transaction<'_>, seal: &SealedEffect) -> Result<(), Error> {
    let e = seal.effect();
    match &e.operation {
        Operation::Mcp { .. } => {
            let current: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM local_owner o,workspaces w,mcp_connections c
               WHERE o.principal=?1 AND w.id=?2 AND w.revision=?3 AND c.name=?4 AND c.enabled=1
               AND c.revision=?5 AND c.catalog_ref=?6 AND julianday(?7)>julianday('now'))",
                params![
                    e.principal.as_str(),
                    e.workspace_id.as_str(),
                    e.workspace_revision,
                    e.adapter_id,
                    e.adapter_revision,
                    e.policy_revision,
                    e.expires_at
                ],
                |r| r.get(0),
            )?;
            if !current {
                return Err(Error::Stale);
            }
        }
        Operation::Plugin {
            component_digest, ..
        } => {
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
                    Sha256::digest(policy(tx, &e.adapter_id, &e.adapter_revision)?)
                ) != e.policy_revision
            {
                return Err(Error::Stale);
            }
        }
        _ => return Err(Error::Invalid),
    }
    Ok(())
}
pub(crate) fn apply_step(
    tx: &Transaction<'_>,
    seal: &SealedEffect,
    step: Step<'_>,
) -> Result<(), Error> {
    let e = seal.effect();
    let keyed = crate::keyed::is_local(seal);
    let mcp = matches!(e.operation, Operation::Mcp { .. });
    let delegated = matches!(e.operation, Operation::DelegatedTurn { .. });
    let command = matches!(e.operation, Operation::Process { .. });
    let (pin, adapter_pin) = match e.operation {
        Operation::Process { .. } => ("command_seal", "command_profile"),
        Operation::Mcp { .. } if keyed => ("keyed_seal", "keyed_adapter"),
        Operation::Mcp { .. } => ("mcp_seal", "mcp_connection"),
        Operation::DelegatedTurn { .. } => ("codex_seal", "codex_backend"),
        _ => ("plugin_seal", "plugin"),
    };
    match &e.operation {
        Operation::Process { command_id, .. }
            if command_id == &e.adapter_id
                && e.capabilities == ["process_run"]
                && !matches!(
                    step,
                    Step::PrepareNode { .. } | Step::ClaimNode { .. } | Step::CloseNode
                ) => {}
        Operation::DelegatedTurn {
            backend_profile, ..
        } if backend_profile == &e.adapter_id
            && e.capabilities == ["delegated_turn"]
            && !matches!(
                step,
                Step::PrepareNode { .. } | Step::ClaimNode { .. } | Step::CloseNode
            ) => {}
        Operation::Mcp { connection_id, .. }
            if connection_id == &e.adapter_id
                && e.capabilities == ["mcp_invoke"]
                && !matches!(
                    step,
                    Step::PrepareNode { .. } | Step::ClaimNode { .. } | Step::CloseNode
                ) => {}
        Operation::Plugin { .. }
            if e.capabilities.is_empty() && !matches!(step, Step::Unknown(_)) => {}
        _ => return Err(Error::Invalid),
    }
    if !keyed && e.idempotency != Idempotency::Opaque {
        return Err(Error::Invalid);
    }
    let state = journal::projection(tx, e.run_id.as_str())?;
    let at = now(tx)?;
    let ctx = WriterContext { tx, seal, at };
    if matches!(step, Step::CommandNeverStarted(_)) && !command {
        return Err(Error::Invalid);
    }
    let native = matches!(
        e.operation,
        Operation::Mcp { .. } | Operation::Plugin { .. }
    ) && !keyed
        && native_tool_context(tx, seal)?.is_some();
    if matches!(step, Step::NativeClaim | Step::NativeReserve) && !native {
        return Err(Error::Stale);
    }
    if matches!(e.operation, Operation::Plugin { .. }) && matches!(step, Step::Unsent(_)) && !native
    {
        return Err(Error::Invalid);
    }
    let external_settlement = (mcp || delegated || command || native)
        && matches!(
            step,
            Step::Unsent(_)
                | Step::CommandNeverStarted(_)
                | Step::Unknown(_)
                | Step::Succeeded(_)
                | Step::Failed(_)
        );
    let cancel_settlement =
        external_settlement && state.state == Some(RunState::Cancelling) && state.cancel_requested;
    let mut standalone = true;
    if matches!(step, Step::Prepare) {
        if state.state.is_some() || Counter::default().next() != Some(e.generation) {
            return Err(Error::Stale);
        }
    } else {
        if state.generation != e.generation
            || !state.attempt_active
            || (state.cancel_requested && !cancel_settlement && !matches!(step, Step::CloseNode))
        {
            return Err(Error::Stale);
        }
        let bound: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM views WHERE run_id=?1 AND collection='run'
                 AND key='admission' AND json_extract(value,?3)=?2)",
            params![
                e.run_id.as_str(),
                seal.digest(),
                format!("$.pinned_revisions.{pin}")
            ],
            |r| r.get(0),
        )?;
        standalone = bound;
        if (mcp || delegated || command) && !standalone && !native {
            return Err(Error::Stale);
        }
        if native {
            if standalone
                || !matches!(
                    step,
                    Step::NativeReserve
                        | Step::NativeClaim
                        | Step::Succeeded(_)
                        | Step::Failed(_)
                        | Step::Unknown(_)
                        | Step::Unsent(_)
                )
            {
                return Err(Error::Stale);
            }
        } else if !standalone {
            match step {
                Step::PrepareNode {
                    node,
                    ordinal,
                    workflow_revision,
                } => {
                    let active:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM views n JOIN views a ON a.run_id=n.run_id
                            WHERE n.run_id=?1 AND n.collection='node' AND n.key=?2 AND json_extract(n.value,'$.to')='running'
                            AND json_extract(n.value,'$.workflow_revision')=?3 AND a.collection='run' AND a.key='admission'
                            AND json_extract(a.value,'$.pinned_revisions.workflow')=?3 AND json_extract(a.value,'$.pinned_revisions.workspace')=?4 AND json_extract(n.value,'$.ordinal')=?5)",
                            params![e.run_id.as_str(),node,workflow_revision,e.workspace_revision,ordinal.to_string()],|r|r.get(0))?;
                    if !active || state.state != Some(RunState::Running) {
                        return Err(Error::Stale);
                    }
                }
                _ => {
                    let key:Option<String>=tx.query_row("SELECT key || ':' || json_extract(value,'$.ordinal') FROM views WHERE run_id=?1 AND collection='node'
                            AND json_extract(value,'$.to')='waiting_gate' AND json_extract(value,'$.reason')='tool_approval_required'
                            AND json_extract(value,'$.output_ref')=?2",params![e.run_id.as_str(),seal.digest()],|r|r.get(0)).optional()?;
                    let key = key.ok_or(Error::Stale)?;
                    if matches!(step, Step::Claim)
                        || matches!(step,Step::ClaimNode{node,ordinal} if key!=format!("{node}:{ordinal}"))
                    {
                        return Err(Error::Stale);
                    }
                }
            }
        } else if matches!(
            step,
            Step::PrepareNode { .. } | Step::ClaimNode { .. } | Step::CloseNode
        ) {
            return Err(Error::Stale);
        }
    }
    if checks_authority(&step) {
        match &e.operation {
            Operation::Process { .. } => {
                let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM command_proposals p JOIN command_profiles c ON c.name=p.command AND c.epoch=p.epoch, workspaces w, local_owner o
                     WHERE p.seal=?1 AND c.name=?2 AND c.revision=?3 AND c.enabled=1 AND w.id=?4 AND w.revision=?5 AND o.principal=?6 AND julianday(?7)>julianday('now'))",
                    params![seal.digest(),e.adapter_id,e.adapter_revision,e.workspace_id.as_str(),e.workspace_revision,e.principal.as_str(),e.expires_at],|r|r.get(0))?;
                if !valid {
                    return Err(Error::Stale);
                }
            }
            Operation::DelegatedTurn { .. } => {
                let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM codex_turns d,local_owner o,workspaces w WHERE d.seal=?1 AND d.run_id=?2 AND d.effect_id=?3 AND d.owner=o.principal AND o.principal=?4 AND d.workspace=w.id AND w.id=?5 AND d.workspace_revision=w.revision AND w.revision=?6 AND d.backend_revision=?7 AND d.policy_revision=?8 AND julianday(?9)>julianday('now'))",
                    params![seal.digest(),e.run_id.as_str(),e.effect_id.as_str(),e.principal.as_str(),e.workspace_id.as_str(),e.workspace_revision,e.adapter_revision,e.policy_revision,e.expires_at],|r|r.get(0))?;
                if !valid {
                    return Err(Error::Stale);
                }
            }
            Operation::Mcp { .. } if keyed => {
                crate::keyed::authority(tx, seal)?;
                if e.expires_at <= ctx.at {
                    return Err(Error::Stale);
                }
            }
            Operation::Mcp { .. } | Operation::Plugin { .. } => current_installed_tool(tx, seal)?,
            _ => return Err(Error::Invalid),
        }
    }
    let close_delegation = delegated && matches!(step, Step::Deny | Step::Revoke);
    match step {
        Step::Prepare => {
            let pins = json!({
                (pin): seal.digest(),
                (adapter_pin): e.adapter_revision,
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
        Step::PrepareNode {
            node,
            ordinal,
            workflow_revision,
        } => {
            ctx.effect(None, "prepared", "workflow_tool_sealed", None)?;
            ctx.effect(
                Some("prepared"),
                "awaiting_approval",
                "explicit_grant_required",
                None,
            )?;
            ctx.append("node.transition",json!({"from":"running","to":"waiting_gate","reason":"tool_approval_required","node_id":node,
                    "ordinal":ordinal.to_string(),"workflow_revision":workflow_revision,"output_ref":seal.digest()}),false)?;
        }
        Step::CloseNode => {
            let source:String=tx.query_row("SELECT json_extract(value,'$.to') FROM views WHERE run_id=?1 AND collection='effect' AND key=?2 AND json_extract(value,'$.seal')=?3",params![e.run_id.as_str(),e.effect_id.as_str(),seal.digest()],|r|r.get(0))?;
            if !matches!(source.as_str(), "authorized" | "awaiting_approval") {
                return Err(Error::Stale);
            }
            ctx.effect(Some(&source), "unsent", "authority_closed", None)?;
        }
        Step::Grant => {
            ctx.decide("grant")?;
            ctx.effect(
                Some("awaiting_approval"),
                "authorized",
                "local_owner_grant",
                None,
            )?;
            if standalone {
                ctx.run("awaiting_approval", "running", "local_owner_grant")?;
            }
        }
        Step::Deny => {
            ctx.decide("deny")?;
            ctx.effect(
                Some("awaiting_approval"),
                "denied",
                "local_owner_deny",
                None,
            )?;
            if standalone {
                ctx.run("awaiting_approval", "failed", "local_owner_deny")?;
            }
        }
        Step::Revoke => {
            ctx.decide("deny")?;
            ctx.effect(Some("authorized"), "unsent", "local_owner_revocation", None)?;
            if standalone {
                ctx.run("running", "failed", "local_owner_revocation")?;
            }
        }
        Step::NativeReserve => {
            if state.state != Some(RunState::Running) {
                return Err(Error::Stale);
            }
            ctx.effect(
                Some("authorized"),
                "intent_recorded",
                "native_tool_intent",
                None,
            )?;
        }
        Step::Claim | Step::ClaimNode { .. } | Step::NativeClaim => {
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
            if !native {
                ctx.effect(
                    Some("authorized"),
                    "intent_recorded",
                    "local_tool_intent",
                    None,
                )?;
            }
            ctx.effect(
                Some("intent_recorded"),
                "dispatching",
                if native {
                    "native_tool_dispatch"
                } else {
                    "local_tool_claim"
                },
                None,
            )?;
        }
        Step::Unknown(receipt) => {
            ctx.effect(
                Some("dispatching"),
                "unknown",
                if command {
                    "process_outcome_unknown"
                } else if delegated {
                    "delegated_outcome_unknown"
                } else {
                    "mcp_reply_unknown"
                },
                Some(receipt),
            )?;
            ctx.run(
                if cancel_settlement {
                    "cancelling"
                } else {
                    "running"
                },
                "blocked_unknown",
                if command {
                    "process_outcome_unknown"
                } else if delegated {
                    "delegated_outcome_unknown"
                } else {
                    "mcp_reply_unknown"
                },
            )?;
        }
        Step::Unsent(receipt) | Step::CommandNeverStarted(receipt) => {
            let before = if matches!(step, Step::CommandNeverStarted(_)) {
                "dispatching"
            } else if native {
                "intent_recorded"
            } else {
                "authorized"
            };
            let reason = if command {
                "process_unsent"
            } else if delegated {
                "delegated_unsent"
            } else if native {
                "installed_tool_unsent"
            } else {
                "mcp_predispatch_failure"
            };
            ctx.effect(Some(before), "unsent", reason, Some(receipt))?;
            if cancel_settlement {
                ctx.run("cancelling", "cancelled", reason)?;
            } else {
                ctx.run("running", "failed", reason)?;
            }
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
                if native {
                    "native_tool_result"
                } else {
                    "local_tool_receipt"
                },
                Some(receipt),
            )?;
            if cancel_settlement {
                ctx.run("cancelling", "cancelled", "local_tool_receipt")?;
            } else if standalone || (native && outcome == "failed") {
                ctx.run("running", outcome, "local_tool_receipt")?;
            }
        }
    }
    if close_delegation {
        tx.execute(
            "UPDATE codex_turns SET phase='unsent' WHERE seal=?1 AND phase IN ('new','bound')",
            [seal.digest()],
        )?;
    }
    Ok(())
}
pub(crate) fn now(db: &Connection) -> Result<String, Error> {
    Ok(
        db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
            r.get(0)
        })?,
    )
}

/// A restored journal is history. Revoke unclaimed grants and quarantine any
/// claimed tool effect before the restored database becomes visible.
pub(crate) fn recover_restored_tools(
    db: &mut Connection,
    blobs: &crate::artifact::Blobs,
) -> Result<(), Error> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let at = now(&tx)?;
    let mut cursor = String::new();
    loop {
        let next: Option<String> = tx
            .query_row(
                "SELECT a.run_id FROM views a JOIN views r ON a.run_id=r.run_id
             WHERE a.collection='run' AND a.key='admission' AND a.run_id>?1
             AND coalesce(json_extract(a.value,'$.pinned_revisions.plugin_seal'),json_extract(a.value,'$.pinned_revisions.mcp_seal'),json_extract(a.value,'$.pinned_revisions.codex_seal'),json_extract(a.value,'$.pinned_revisions.command_seal'),json_extract(a.value,'$.pinned_revisions.keyed_seal')) IS NOT NULL
             AND r.collection='run' AND r.key=r.run_id
             AND json_extract(r.value,'$.attempt_active')=1 ORDER BY a.run_id LIMIT 1",
                [&cursor],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = next else { break };
        recovery::recover_run(
            &tx,
            blobs,
            &id.parse().map_err(|_| Error::Invalid)?,
            &at,
            &mut Default::default(),
        )?;
        cursor = id;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn native_tool_context(
    db: &Connection,
    seal: &SealedEffect,
) -> Result<Option<String>, Error> {
    Ok(db
        .query_row(
            "SELECT json_extract(envelope,'$.data.pinned_revisions.native_context')
        FROM events WHERE run_id=?1 AND json_extract(envelope,'$.data.reason')='native_tool_review'
        AND json_extract(envelope,'$.data.pinned_revisions.native_tool')=?2 LIMIT 1",
            params![seal.effect().run_id.as_str(), seal.digest()],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn link_native_receipt(
    db: &Connection,
    blobs: &crate::artifact::Blobs,
    seal: &SealedEffect,
    receipt: &mut Value,
) -> Result<(), Error> {
    if let Some(reference) = native_tool_context(db, seal)? {
        #[derive(serde::Deserialize)]
        struct ProviderCall {
            provider_receipt: String,
            call_id: String,
        }
        let artifact = crate::artifact::lookup(db, &reference)?.ok_or(Error::ArtifactNotFound)?;
        let call: ProviderCall = serde_json::from_slice(&blobs.read(&artifact)?)?;
        receipt["provider_receipt_ref"] = json!(call.provider_receipt);
        receipt["tool_call_id"] = json!(call.call_id);
    }
    Ok(())
}

pub(crate) fn native_write_marker(
    db: &Connection,
    run: &tenon_core::RunId,
) -> Result<Option<(String, String)>, Error> {
    let entry:Option<(String,Option<String>)>=db.query_row("SELECT coalesce(json_extract(envelope,'$.data.reason'),''), coalesce(json_extract(envelope,'$.data.seal'),json_extract(envelope,'$.data.pinned_revisions.native_write'),json_extract(envelope,'$.data.pinned_revisions.native_tool')) FROM events WHERE run_id=?1 ORDER BY seq DESC LIMIT 1",[run.as_str()],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    Ok(entry.and_then(|(phase, seal)| {
        seal.filter(|_| {
            matches!(
                phase.as_str(),
                "native_write_review"
                    | "native_write_granted"
                    | "native_write_result"
                    | "native_tool_review"
                    | "native_tool_granted"
                    | "native_tool_result"
            )
        })
        .map(|s| (phase, s))
    }))
}

impl Store {
    pub fn native_tool_context(&self, seal: &SealedEffect) -> Result<Option<String>, Error> {
        native_tool_context(&self.connection, seal)
    }
    pub fn link_native_tool_receipt(
        &self,
        seal: &SealedEffect,
        receipt: &mut Value,
    ) -> Result<(), Error> {
        link_native_receipt(&self.connection, &self.blobs, seal, receipt)
    }
    pub fn pending_native_write(&self, run: &tenon_core::RunId) -> Result<Option<String>, Error> {
        Ok(native_write_marker(&self.connection, run)?
            .filter(|(s, _)| matches!(s.as_str(), "native_write_review" | "native_tool_review"))
            .map(|(_, s)| s))
    }
    pub fn expire_native_review(&mut self, run: &tenon_core::RunId) -> Result<bool, Error> {
        let Some(digest) = self.pending_native_write(run)? else {
            return Ok(false);
        };
        let seal = SealedEffect::verify_json(&self.read_artifact(&digest)?, &digest, 1 << 20)
            .map_err(|_| Error::Invalid)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let at: String = tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
            r.get(0)
        })?;
        if seal.effect().expires_at > at {
            return Ok(false);
        }
        let reason = if matches!(seal.effect().operation, Operation::Write { .. }) {
            "native_write_expired"
        } else {
            "native_tool_expired"
        };
        let ctx = WriterContext {
            tx: &tx,
            seal: &seal,
            at,
        };
        ctx.effect(Some("awaiting_approval"), "unsent", reason, None)?;
        ctx.run("awaiting_approval", "failed", reason)?;
        tx.commit()?;
        Ok(true)
    }

    /// Sweep a bounded page so waiting reviews expire even without operator traffic.
    pub fn expire_native_reviews(
        &mut self,
        after: Option<&tenon_core::RunId>,
    ) -> Result<Option<tenon_core::RunId>, Error> {
        let ids=self.connection.prepare("SELECT e.run_id FROM views e JOIN views r ON r.run_id=e.run_id AND r.collection='run' AND r.key=r.run_id
            WHERE e.collection='effect' AND e.run_id>?1 AND json_extract(r.value,'$.state')='awaiting_approval'
            AND json_extract(e.value,'$.reason') IN ('exact_write_grant_required','exact_tool_grant_required')
            ORDER BY e.run_id LIMIT 8")?.query_map([after.map_or("",tenon_core::RunId::as_str)],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut next = None;
        let full = ids.len() == 8;
        for id in ids {
            let run = id.parse().map_err(|_| Error::Invalid)?;
            self.expire_native_review(&run)?;
            next = Some(run);
        }
        Ok(if full { next } else { None })
    }

    pub fn ready_native_write(
        &self,
        selected: Option<&tenon_core::RunId>,
    ) -> Result<Option<(tenon_core::RunId, String)>, Error> {
        let row:Option<(String,String)>=self.connection.query_row(
            "SELECT v.run_id,json_extract(v.value,'$.seal') FROM views v
             JOIN views r ON r.run_id=v.run_id AND r.collection='run' AND r.key=r.run_id
             WHERE v.collection='effect' AND (?1 IS NULL OR v.run_id=?1)
             AND json_extract(r.value,'$.state')='running'
             AND json_extract(v.value,'$.reason') IN ('native_write_granted','native_write_result','native_tool_granted','native_tool_result')
             AND json_extract(v.value,'$.seal')=(SELECT json_extract(envelope,'$.data.seal') FROM events e
               WHERE e.run_id=v.run_id ORDER BY seq DESC LIMIT 1)
             ORDER BY v.run_id LIMIT 1",[selected.map(tenon_core::RunId::as_str)],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        row.map(|(run, seal)| Ok((run.parse().map_err(|_| Error::Invalid)?, seal)))
            .transpose()
    }
    pub fn decide_native_write(
        &mut self,
        id: &tenon_core::RunId,
        seal: &SealedEffect,
        body: &ApproveRequest,
        key: &str,
    ) -> Result<runs::RunView, runs::RunError> {
        use runs::RunError;
        let auth = runs::Authority::local(self)?;
        let e = seal.effect();
        let installed = matches!(
            e.operation,
            Operation::Mcp { .. } | Operation::Plugin { .. }
        ) && self.native_tool_context(seal)?.is_some();
        if e.run_id != *id
            || e.principal != auth.principal
            || !(installed
                || (matches!(e.operation, Operation::Write { .. })
                    && e.adapter_id == "workspace_write"))
            || seal.digest() != body.seal
            || approval_id(seal) != body.approval_id
        {
            return Err(RunError::Denied);
        }
        let op = format!("/v1/runs/{}/approve", id.as_str());
        let hash = runs::fingerprint(body)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(view) = runs::cached(&tx, &auth, &op, key, &hash)? {
            return Ok(view);
        }
        let p = journal::projection(&tx, id.as_str())?;
        if p.generation != e.generation
            || p.last_seq != body.expected_seq
            || p.state != Some(RunState::AwaitingApproval)
            || p.cancel_requested
            || native_write_marker(&tx, id)?
                != Some((
                    (if installed {
                        "native_tool_review"
                    } else {
                        "native_write_review"
                    })
                    .into(),
                    body.seal.clone(),
                ))
        {
            return Err(RunError::Conflict("stale native tool approval"));
        }
        let at: String = tx.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
            r.get(0)
        })?;
        let ctx = WriterContext { tx: &tx, seal, at };
        match body.decision {
            ApprovalChoice::Grant => {
                if e.expires_at <= ctx.at {
                    return Err(RunError::Conflict("native tool approval expired"));
                }
                if installed {
                    current_installed_tool(&tx, seal).map_err(|e| match e {
                        Error::Stale => RunError::Conflict("installed tool revision changed"),
                        other => other.into(),
                    })?;
                }
                ctx.decide("grant")?;
                ctx.run(
                    "awaiting_approval",
                    "running",
                    if installed {
                        "native_tool_approved"
                    } else {
                        "native_write_approved"
                    },
                )?;
                ctx.effect(
                    Some("awaiting_approval"),
                    "authorized",
                    if installed {
                        "native_tool_granted"
                    } else {
                        "native_write_granted"
                    },
                    None,
                )?;
            }
            ApprovalChoice::Deny => {
                ctx.decide("deny")?;
                ctx.effect(
                    Some("awaiting_approval"),
                    "denied",
                    if installed {
                        "native_tool_denied"
                    } else {
                        "native_write_denied"
                    },
                    None,
                )?;
                ctx.run(
                    "awaiting_approval",
                    "failed",
                    if installed {
                        "native_tool_denied"
                    } else {
                        "native_write_denied"
                    },
                )?;
            }
        }
        let view = runs::view(&tx, id, &auth)?;
        runs::remember(&tx, &auth, &op, key, &hash, &view)?;
        tx.commit()?;
        Ok(view)
    }
}
