use super::*;
use crate::contracts;
use sha2::{Digest, Sha256};
use tenon_effects::{Effect, Idempotency, Operation, SealedEffect};
use tenon_kernel::contract::Evaluation;
const MAX_SEAL: usize = 16 << 10;

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Approval,
    Correction,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    stage: Stage,
    seal: String,
    cycle: u8,
    candidate_ref: String,
    evidence_refs: Vec<String>,
    outstanding: Vec<String>,
    report_ref: Option<String>,
}
pub struct Check<'a> {
    pub run: &'a RunId,
    pub node: &'a str,
    pub generation: Counter,
    pub ordinal: u8,
    pub checkpoint: &'a str,
}
pub struct PendingVerification {
    pub verifier_name: String,
    pub criteria: Vec<tenon_protocol::contract::Criterion>,
    pub max_corrections: u8,
    pub node: String,
    pub ordinal: u8,
    pub checkpoint: String,
    pub correction: bool,
    pub cycle: u8,
    pub contract: String,
    pub verifier: String,
    pub expires_at: String,
    pub seal: String,
    pub candidate_ref: String,
    pub candidate: Value,
    pub outstanding: Vec<String>,
}
pub(super) fn pending(
    store: &Store,
    check: Check<'_>,
    scope: &Scope,
    contract: &str,
) -> Result<Option<PendingVerification>, Error> {
    let Check {
        run,
        node,
        ordinal,
        checkpoint,
        generation,
    } = check;
    let req = read(store, checkpoint)?;
    let pinned = contracts::load(store, contract)?.contract;
    let seal = SealedEffect::verify_json(&store.read_artifact(&req.seal)?, &req.seal, MAX_SEAL)?;
    let effect = seal.effect();
    let verifier_matches = matches!(&effect.operation,
        Operation::Verifier { contract_revision, verifier_revision, candidate_ref, evidence_refs }
        if contract_revision == contract && verifier_revision == &pinned.verifier_revision
            && candidate_ref == &req.candidate_ref && (req.stage == Stage::Correction || evidence_refs == &req.evidence_refs));
    if !verifier_matches
        || effect.run_id != *run
        || effect.generation != generation
        || effect.principal != scope.principal
        || effect.workspace_id != scope.workspace
        || effect.workspace_revision != scope.workspace_revision
        || !store
            .open_workspace_root(&scope.workspace)
            .is_ok_and(|(w, _)| w.revision == scope.workspace_revision)
        || effect
            .expires_at
            .parse::<DateTime<Utc>>()
            .map_err(|_| Error::Stale)?
            <= timestamp()
    {
        return Ok(None);
    }
    let candidate = get(store, &req.candidate_ref)?;
    Ok(Some(PendingVerification {
        verifier_name: pinned.verifier,
        criteria: pinned.criteria,
        max_corrections: pinned.max_corrections,
        node: node.into(),
        ordinal,
        checkpoint: checkpoint.into(),
        correction: req.stage == Stage::Correction,
        cycle: req.cycle,
        contract: contract.into(),
        verifier: seal.effect().adapter_revision.clone(),
        expires_at: seal.effect().expires_at.clone(),
        seal: req.seal,
        candidate_ref: req.candidate_ref,
        candidate,
        outstanding: req.outstanding,
    }))
}
fn read(store: &Store, digest: &str) -> Result<Request, Error> {
    Ok(serde_json::from_value(get(store, digest)?)?)
}
pub(super) fn shape(store: &Store, def: &Workflow) -> Result<(), Error> {
    let verifiers: Vec<_> = def
        .nodes
        .iter()
        .filter(|n| matches!(n.kind, NodeKind::Verify))
        .collect();
    let Some(contract) = def.contract_revision.as_deref() else {
        return if verifiers.is_empty() {
            Ok(())
        } else {
            Err(Error::Unsupported)
        };
    };
    let c = contracts::load(store, contract)?;
    let [node] = verifiers.as_slice() else {
        return Err(Error::Unsupported);
    };
    if node.target != c.contract.verifier
        || node.inputs.len() != 1
        || !node.inputs.contains_key("candidate")
        || def
            .nodes
            .iter()
            .any(|n| (n.id != node.id) != def.edges.iter().any(|e| e.from == n.id))
    {
        return Err(Error::Unsupported);
    }
    Ok(())
}
struct Journal<'a> {
    store: &'a mut Store,
    run: &'a RunId,
    generation: Counter,
    cursor: Counter,
    events: Vec<Event>,
}
impl<'a> Journal<'a> {
    fn new(store: &'a mut Store, run: &'a RunId) -> Result<Self, Error> {
        let p = store.run_projection(run)?;
        Ok(Self {
            store,
            run,
            generation: p.generation,
            cursor: p.last_seq,
            events: vec![],
        })
    }
    fn push(&mut self, kind: &str, data: Value) -> Result<(), Error> {
        self.cursor = self.cursor.next().ok_or(Error::Limit)?;
        self.events
            .push(event(self.run, self.cursor, self.generation, kind, data)?);
        Ok(())
    }
    fn effect(
        &mut self,
        sealed: &SealedEffect,
        from: Option<&str>,
        to: &str,
        receipt: Option<&str>,
    ) -> Result<(), Error> {
        let mut data = json!({"from":from,"to":to,"reason":"deterministic_verifier","effect_id":sealed.effect().effect_id,"seal":sealed.digest()});
        if let Some(r) = receipt {
            data["receipt_ref"] = json!(r)
        }
        self.push("effect.transition", data)
    }
    fn commit(self) -> Result<(), Error> {
        Ok(self.store.append_run_batch(&self.events, self.generation)?)
    }
}
struct Position<'a> {
    run: &'a RunId,
    node: &'a str,
    ordinal: u8,
    workflow: &'a str,
    contract: &'a str,
    workspace: &'a WorkspaceId,
    deadline: DateTime<Utc>,
}
impl Position<'_> {
    fn node(&self, from: &str, to: &str, reason: &str, output: &str) -> Value {
        json!({"from":from,"to":to,"reason":reason,"ordinal":self.ordinal.to_string(),"node_id":self.node,"workflow_revision":self.workflow,"output_ref":output})
    }
    fn propose(
        &self,
        store: &mut Store,
        candidate: &Value,
        prior: Option<&Request>,
    ) -> Result<String, Error> {
        if self.deadline <= timestamp() {
            return Err(Error::Denied);
        }
        limit(candidate)?;
        let candidate_ref = put(store, candidate)?;
        let contract = contracts::load(store, self.contract)?.contract;
        let cycle = prior.map_or(0, |r| r.cycle);
        if cycle > contract.max_corrections
            || prior.is_some_and(|r| r.candidate_ref == candidate_ref)
        {
            return Err(Error::Stale);
        }
        let evidence = prior.map(|r| r.evidence_refs.clone()).unwrap_or_default();
        let effect = Effect {
            version: 1,
            principal: store.owner_id()?,
            workspace_id: self.workspace.clone(),
            workspace_revision: store.open_workspace_root(self.workspace)?.0.revision,
            run_id: self.run.clone(),
            generation: store.run_projection(self.run)?.generation,
            effect_id: format!("fx_{}", ulid::Ulid::new())
                .parse()
                .map_err(|_| Error::Stale)?,
            operation: Operation::Verifier {
                contract_revision: self.contract.to_owned(),
                verifier_revision: contract.verifier_revision.clone(),
                candidate_ref: candidate_ref.clone(),
                evidence_refs: evidence.clone(),
            },
            adapter_id: contract.verifier,
            adapter_revision: contract.verifier_revision,
            policy_revision: format!(
                "{:x}",
                Sha256::digest(b"tenon.local-readonly-verification.v1")
            ),
            capabilities: vec![],
            expires_at: self.deadline.to_rfc3339_opts(SecondsFormat::Millis, true),
            idempotency: Idempotency::ReadOnly,
        };
        let sealed = SealedEffect::prepare(&effect, MAX_SEAL)?;
        store.put_artifact("application/json", sealed.canonical())?;
        let request = Request {
            stage: Stage::Approval,
            seal: sealed.digest().into(),
            cycle,
            candidate_ref,
            evidence_refs: evidence,
            outstanding: prior.map(|r| r.outstanding.clone()).unwrap_or_default(),
            report_ref: prior.and_then(|r| r.report_ref.clone()),
        };
        let checkpoint = put(store, &serde_json::to_value(request)?)?;
        let mut journal = Journal::new(store, self.run)?;
        journal.effect(&sealed, None, "prepared", None)?;
        journal.effect(&sealed, Some("prepared"), "awaiting_approval", None)?;
        journal.push(
            "node.transition",
            self.node(
                if prior.is_some() {
                    "waiting_gate"
                } else {
                    "running"
                },
                "waiting_gate",
                "verification_requested",
                &checkpoint,
            ),
        )?;
        journal.commit()?;
        Ok(checkpoint)
    }
}

impl Coordinator<'_> {
    pub(super) fn prepare_verifier(
        &mut self,
        id: &ExecutionId,
        inputs: &Value,
    ) -> Result<(), Error> {
        let position = Position {
            run: self.run,
            node: &id.node,
            ordinal: id.ordinal,
            workflow: self.revision,
            contract: self
                .graph
                .contract_revision
                .as_deref()
                .ok_or(Error::Unsupported)?,
            workspace: self.workspace,
            deadline: self.now() + self.remaining(&id.node),
        };
        let reference = position.propose(
            self.store,
            inputs.get("candidate").ok_or(Error::Stale)?,
            None,
        )?;
        self.engine.wait_for_gate(id)?;
        let state = self.nodes.get_mut(&id.node).ok_or(Error::Stale)?;
        state.phase = NodePhase::WaitingGate;
        state.verification_ref = Some(reference);
        Ok(())
    }
    pub(super) fn poll_verifier(&mut self, close: bool) -> Result<(), Error> {
        // Contract publication permits a single terminal verification node.
        let Some((id, ordinal, reference)) = self.nodes.iter().find_map(|(id, n)| {
            n.verification_ref
                .as_ref()
                .map(|r| (id.clone(), n.ordinal, r.clone()))
        }) else {
            return Ok(());
        };
        let check = read(self.store, &reference)?;
        let expired = self.expired(&id);
        if check.stage == Stage::Correction && !close && !expired {
            return Ok(());
        }
        let seal = SealedEffect::verify_json(
            &self.store.read_artifact(&check.seal)?,
            &check.seal,
            MAX_SEAL,
        )?;
        let disposition = self.store.sealed_effect_state(&seal)?["to"]
            .as_str()
            .ok_or(Error::Stale)?
            .to_string();
        let unknown = matches!(disposition.as_str(), "dispatching" | "unknown");
        if check.stage == Stage::Approval && disposition == "awaiting_approval" {
            if !close && !expired {
                return Ok(());
            }
            let mut journal = Journal::new(self.store, self.run)?;
            journal.effect(&seal, Some("awaiting_approval"), "unsent", None)?;
            journal.commit()?;
        }
        let exec = ExecutionId {
            node: id.clone(),
            ordinal,
        };
        if unknown {
            self.engine.complete(&exec, Completion::Unknown)?;
            self.node(
                &id,
                NodePhase::BlockedUnknown,
                ordinal,
                "verifier_unknown",
                None,
            )
        } else {
            self.engine.decide_gate(&exec, false)?;
            self.node(&id, NodePhase::Failed, ordinal, "verification_closed", None)
        }
    }
}

pub fn decide(
    store: &mut Store,
    check: Check<'_>,
    replacement: Option<Value>,
) -> Result<(), Error> {
    let p = store.run_projection(check.run)?;
    if p.generation != check.generation
        || p.cancel_requested
        || !p.attempt_active
        || !matches!(
            p.state,
            Some(RunState::Running | RunState::AwaitingApproval)
        )
    {
        return Err(Error::Stale);
    }
    let admission = store
        .events_after(check.run, Counter::default(), 1)?
        .into_iter()
        .next()
        .ok_or(Error::Stale)?;
    let scope = scope(store, check.run, &admission)?;
    if store.owner_id()? != scope.principal
        || store.open_workspace_root(&scope.workspace)?.0.revision != scope.workspace_revision
    {
        return Err(Error::Denied);
    }
    let definition = definition(store, &scope)?;
    let graph = definition.workflow();
    shape(store, graph)?;
    let node = graph
        .nodes
        .iter()
        .find(|n| n.id == check.node && matches!(n.kind, NodeKind::Verify))
        .ok_or(Error::Stale)?;
    let states = history(store, check.run, &scope.revision)?;
    let progress = states.get(&node.id).ok_or(Error::Stale)?;
    if progress.phase != NodePhase::WaitingGate
        || progress.ordinal != check.ordinal
        || progress.verification_ref.as_deref() != Some(check.checkpoint)
    {
        return Err(Error::Stale);
    }
    let contract = graph.contract_revision.as_deref().ok_or(Error::Stale)?;
    let outer = admission
        .at
        .parse::<DateTime<Utc>>()
        .map_err(|_| Error::Stale)?
        + chrono::Duration::hours(1);
    let deadline = node
        .timeout_seconds
        .zip(progress.started_at)
        .map_or(outer, |(s, at)| {
            outer.min(at + chrono::Duration::seconds(s.into()))
        });
    if timestamp() >= deadline {
        return Err(Error::Denied);
    }
    let position = Position {
        run: check.run,
        node: check.node,
        ordinal: check.ordinal,
        workflow: &scope.revision,
        workspace: &scope.workspace,
        contract,
        deadline,
    };
    let req = read(store, check.checkpoint)?;
    match (req.stage == Stage::Approval, replacement) {
        (true, None) => {
            // An accepted candidate cannot hide an unhandled failure in a parallel branch.
            let mut engine =
                WorkflowExecution::new(graph, scope.inputs).map_err(|_| Error::Stale)?;
            for (id, current) in &states {
                engine.restore_node(id, current.phase, current.ordinal, None)?;
            }
            engine.restore_node(check.node, NodePhase::Succeeded, check.ordinal, None)?;
            let accepted_outcome = match engine.state() {
                ExecutionState::RunnerSucceeded => RunState::Succeeded,
                ExecutionState::Failed => RunState::Failed,
                _ => return Err(Error::Stale),
            };
            execute(store, &position, &req, accepted_outcome)
        }
        (false, Some(value)) => {
            position.propose(store, &value, Some(&req))?;
            Ok(())
        }
        _ => Err(Error::Stale),
    }
}

fn execute(
    store: &mut Store,
    pos: &Position<'_>,
    req: &Request,
    accepted_outcome: RunState,
) -> Result<(), Error> {
    let registered = contracts::load(store, pos.contract)?;
    let seal = SealedEffect::verify_json(&store.read_artifact(&req.seal)?, &req.seal, MAX_SEAL)?;
    let e = seal.effect();
    let expected = matches!(&e.operation,Operation::Verifier{contract_revision,verifier_revision,candidate_ref,evidence_refs}
        if contract_revision==pos.contract && verifier_revision==&registered.contract.verifier_revision && candidate_ref==&req.candidate_ref && evidence_refs==&req.evidence_refs);
    let projection = store.run_projection(pos.run)?;
    if !expected
        || e.run_id != *pos.run
        || e.generation != projection.generation
        || e.workspace_id != *pos.workspace
        || e.principal != store.owner_id()?
        || e.workspace_revision != store.open_workspace_root(pos.workspace)?.0.revision
        || e.expires_at
            .parse::<DateTime<Utc>>()
            .map_err(|_| Error::Stale)?
            <= timestamp()
    {
        return Err(Error::Denied);
    }
    let mut journal = Journal::new(store, pos.run)?;
    if projection.state == Some(RunState::AwaitingApproval) {
        journal.push(
            "run.transition",
            json!({"from":"awaiting_approval","to":"running","reason":"verification_granted"}),
        )?
    }
    journal.push("approval.decision",json!({"approval_id":format!("ap_{}",ulid::Ulid::new()),"effect_id":e.effect_id,"seal":seal.digest(),"principal":e.principal,"decision":"grant","expires_at":e.expires_at}))?;
    journal.effect(&seal, Some("awaiting_approval"), "authorized", None)?;
    journal.effect(&seal, Some("authorized"), "intent_recorded", None)?;
    journal.effect(&seal, Some("intent_recorded"), "dispatching", None)?;
    journal.commit()?;
    let report = contracts::evaluate(
        store,
        &registered,
        pos.contract,
        &req.candidate_ref,
        req.cycle,
    )?;
    let report_ref = put(store, &report.data)?;
    let (phase, reason, output, next) = match report.evaluation {
        Evaluation::Accepted => (
            "succeeded",
            "contract_accepted",
            req.candidate_ref.clone(),
            accepted_outcome,
        ),
        Evaluation::Exhausted { .. } => (
            "failed",
            "contract_exhausted",
            report_ref.clone(),
            RunState::Failed,
        ),
        Evaluation::Correct {
            next_ordinal,
            criteria,
        } => {
            let request = Request {
                stage: Stage::Correction,
                cycle: next_ordinal,
                seal: req.seal.clone(),
                candidate_ref: req.candidate_ref.clone(),
                outstanding: criteria,
                evidence_refs: report.evidence,
                report_ref: Some(report_ref.clone()),
            };
            (
                "waiting_gate",
                "correction_requested",
                put(store, &serde_json::to_value(request)?)?,
                RunState::Running,
            )
        }
        Evaluation::Stale => return Err(Error::Stale),
    };
    let receipt = put(
        store,
        &json!({"version":1,"seal":seal.digest(),"run_id":e.run_id,"effect_id":e.effect_id,"generation":e.generation,
        "result_ref":report_ref,"adapter_id":e.adapter_id,"adapter_revision":e.adapter_revision,
        "observed_at":timestamp().to_rfc3339_opts(SecondsFormat::Millis,true),"candidate_ref":req.candidate_ref,"contract_revision":pos.contract,"disposition":"succeeded","evaluation":reason}),
    )?;
    let mut journal = Journal::new(store, pos.run)?;
    journal.effect(&seal, Some("dispatching"), "succeeded", Some(&receipt))?;
    journal.push(
        "run.transition",
        json!({"from":"running","to":"verifying","reason":"deterministic_verifier"}),
    )?;
    journal.push("verification.result", report.data)?;
    journal.push(
        "node.transition",
        pos.node("waiting_gate", phase, reason, &output),
    )?;
    journal.push(
        "run.transition",
        json!({"from":"verifying","to":next,"reason":"verification_recorded"}),
    )?;
    journal.commit()
}

pub fn evidence(store: &Store, run: &RunId) -> Result<Value, Error> {
    let admission = store
        .events_after(run, Counter::default(), 1)?
        .into_iter()
        .next()
        .ok_or(Error::Stale)?;
    if scope(store, run, &admission)?.principal != store.owner_id()? {
        return Err(Error::Denied);
    }
    let report = store.latest_verification_report(run)?.ok_or(Error::Stale)?;
    let typed: tenon_protocol::record::VerificationResult = serde_json::from_value(report.clone())?;
    let mut evidence = BTreeMap::new();
    for result in typed.criteria {
        for digest in result.evidence_refs {
            evidence.insert(digest.clone(), get(store, &digest)?);
        }
    }
    Ok(json!({"report":report,"evidence":evidence}))
}
