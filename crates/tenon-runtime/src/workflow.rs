//! Durable execution of immutable local workflow revisions.
mod agents;
mod tools;
pub mod verify;
use crate::config::ConfigRevision;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tenon_core::{Counter, PrincipalId, RunId, WorkspaceId};
use tenon_kernel::workflow::{
    Completion, ExecutionId, ExecutionState, NodePhase, Step, WorkflowExecution,
};
use tenon_protocol::{
    Event, RunState, json as wire,
    workflow::{NodeKind, Workflow},
};
use tenon_store::{Store, definitions::WorkflowDefinition};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid durable workflow state or stale gate decision")]
    Stale,
    #[error("workflow scope is no longer authorized")]
    Denied,
    #[error("workflow executor does not support this target or contract")]
    Unsupported,
    #[error("workflow exceeds the execution budget")]
    Limit,
    #[error(transparent)]
    Store(#[from] tenon_store::Error),
    #[error(transparent)]
    Definition(#[from] tenon_store::definitions::DefinitionError),
    #[error(transparent)]
    Schedule(#[from] tenon_store::schedules::ScheduleStoreError),
    #[error(transparent)]
    Plugin(#[from] crate::plugin_tools::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Run(#[from] tenon_store::runs::RunError),
    #[error(transparent)]
    Seal(#[from] tenon_effects::SealError),
    #[error(transparent)]
    Contract(#[from] crate::contracts::Error),
    #[error(transparent)]
    Kernel(#[from] tenon_kernel::workflow::FeedbackError),
}
#[derive(Serialize, Deserialize)]
struct Scope {
    #[serde(default)]
    config: Option<String>,
    principal: PrincipalId,
    workspace: WorkspaceId,
    workspace_revision: String,
    workflow: String,
    revision: String,
    inputs: Value,
}
fn stored_time(raw: &str) -> Result<Timestamp, Error> {
    // A leap-second instant reads as the start of the following second.
    tenon_store::schedules::parse_rfc3339(raw)
        .map(|at| at.timestamp())
        .map_err(|_| Error::Stale)
}
fn workflow_deadline(admitted_at: &str) -> Result<Timestamp, Error> {
    stored_time(admitted_at)?
        .checked_add(SignedDuration::from_hours(1))
        .map_err(|_| Error::Limit)
}
fn node_deadline(outer: Timestamp, started: Option<Timestamp>, timeout: Option<u32>) -> Timestamp {
    started.zip(timeout).map_or(outer, |(at, seconds)| {
        outer.min(
            at.checked_add(SignedDuration::from_secs(seconds.into()))
                .unwrap_or(Timestamp::MAX),
        )
    })
}
fn limit(value: &Value) -> Result<(), Error> {
    if wire::canonical(value)?.len() > 64 << 10 {
        Err(Error::Limit)
    } else {
        Ok(())
    }
}
fn definition(store: &Store, scope: &Scope) -> Result<WorkflowDefinition, Error> {
    let view = store.workflow(&scope.workflow, Some(&scope.revision))?;
    let def = WorkflowDefinition::parse(&wire::canonical(&view.definition)?)?;
    if def.revision() != scope.revision {
        return Err(Error::Stale);
    }
    Ok(def)
}
fn validate(
    scope: &Scope,
    def: &Workflow,
    store: &Store,
    cfg: Option<&ConfigRevision>,
) -> Result<(), Error> {
    if scope.principal != store.owner_id()?
        || store.open_workspace_root(&scope.workspace)?.0.revision != scope.workspace_revision
    {
        return Err(Error::Denied);
    }
    verify::shape(store, def)?;
    let mut children = 0u32;
    let mut reservation = 0u32;
    for n in &def.nodes {
        match n.kind {
            NodeKind::Agent => {
                if scope.config.as_deref() != cfg.map(|c| c.revision()) {
                    return Err(Error::Denied);
                }
                let agent = agents::validate_profile(cfg, &n.target)?;
                children += 1;
                reservation = reservation.saturating_add(agent.limits.max_tokens);
                if children > 32 || reservation > 65536 {
                    return Err(Error::Limit);
                }
            }
            NodeKind::Gate | NodeKind::Verify => {}
            NodeKind::Tool => tools::validate_target(store, &n.target)?,
        }
    }
    if def.nodes.iter().any(|node| node.inputs.len() > 16) {
        return Err(Error::Limit);
    }
    limit(&scope.inputs)
}
fn put(store: &mut Store, v: &Value) -> Result<String, Error> {
    let bytes = wire::canonical(v)?;
    if bytes.len() > 1 << 20 {
        return Err(Error::Limit);
    }
    Ok(store.put_artifact("application/json", &bytes)?.digest)
}
fn get(store: &Store, digest: &str) -> Result<Value, Error> {
    let bytes = store.read_artifact(digest)?;
    if bytes.len() > 1 << 20 {
        return Err(Error::Limit);
    }
    Ok(wire::parse_strict(&bytes)?)
}
fn event(
    run: &RunId,
    seq: Counter,
    generation: Counter,
    kind: &str,
    data: Value,
) -> Result<Event, Error> {
    Ok(Event {
        version: 1,
        run_id: run.clone(),
        seq,
        generation,
        kind: kind.into(),
        at: format!("{:.3}", Timestamp::now()),
        data: serde_json::from_value(data)?,
        caused_by: None,
        effect_id: None,
        projection_delta_ref: None,
    })
}
fn append(store: &mut Store, run: &RunId, kind: &str, data: Value) -> Result<(), Error> {
    let p = store.run_projection(run)?;
    let generation =
        if kind == "run.transition" && data["from"] == "queued" && data["to"] == "running" {
            p.generation.next().ok_or(Error::Limit)?
        } else {
            p.generation
        };
    let mut e = event(
        run,
        p.last_seq.next().ok_or(Error::Limit)?,
        generation,
        kind,
        data,
    )?;
    if e.data["reason"]
        .as_str()
        .is_some_and(|s| s == "owner_grant" || s == "owner_deny")
    {
        e.caused_by = Some(store.owner_id()?.as_str().into());
    }
    store.append(&e, p.generation)?;
    Ok(())
}
fn transition(store: &mut Store, run: &RunId, to: RunState, why: &str) -> Result<(), Error> {
    let from = store.run_projection(run)?.state.ok_or(Error::Stale)?;
    if from != to {
        append(
            store,
            run,
            "run.transition",
            json!({"from":from,"to":to,"reason":why}),
        )?
    }
    Ok(())
}

pub fn admit(
    store: &mut Store,
    id: &str,
    revision: &str,
    workspace: &WorkspaceId,
    inputs: Value,
) -> Result<RunId, Error> {
    admit_with_config(store, id, revision, workspace, inputs, None)
}
pub fn admit_with_config(
    store: &mut Store,
    id: &str,
    revision: &str,
    workspace: &WorkspaceId,
    inputs: Value,
    cfg: Option<&ConfigRevision>,
) -> Result<RunId, Error> {
    let e = admission_event(store, id, revision, workspace, inputs, cfg)?;
    store.append(&e, Counter::default())?;
    Ok(e.run_id)
}

fn admission_event(
    store: &mut Store,
    id: &str,
    revision: &str,
    workspace: &WorkspaceId,
    inputs: Value,
    cfg: Option<&ConfigRevision>,
) -> Result<Event, Error> {
    let scope = Scope {
        config: cfg.map(|c| c.revision().to_owned()),
        principal: store.owner_id()?,
        workspace: workspace.clone(),
        workspace_revision: store.open_workspace_root(workspace)?.0.revision,
        workflow: id.into(),
        revision: revision.into(),
        inputs,
    };
    let def = definition(store, &scope)?;
    validate(&scope, def.workflow(), store, cfg)?;
    let metadata = put(store, &serde_json::to_value(&scope)?)?;
    let run = format!("run_{}", ulid::Ulid::new())
        .parse()
        .map_err(|_| Error::Stale)?;
    let zero = Counter::default();
    let mut e = event(
        &run,
        zero.next().ok_or(Error::Limit)?,
        zero,
        "run.transition",
        json!({"from":null,"to":"queued","reason":"workflow_admitted","pinned_revisions":{"workflow":revision,"workflow_launch":metadata,"workspace":scope.workspace_revision}}),
    )?;
    if let Some(config) = &scope.config {
        e.data.get_mut("pinned_revisions").ok_or(Error::Stale)?["config"] = json!(config)
    }
    e.caused_by = Some(workspace.as_str().into());
    Ok(e)
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionLaunch {
    pub revision: String,
    pub session_id: tenon_core::SessionId,
    pub inputs: serde_json::Map<String, Value>,
}

pub fn admit_in_session(
    store: &mut Store,
    name: &str,
    request: SessionLaunch,
    key: &str,
    cfg: Option<&ConfigRevision>,
) -> Result<tenon_store::runs::RunView, Error> {
    let workspace = store.workflow_session_workspace(&request.session_id)?;
    let operation = format!("/v1/workflows/{name}/run");
    let fingerprint = store.workflow_request_fingerprint(
        &operation,
        &request.session_id,
        &request.revision,
        &request.inputs,
    )?;
    if let Some(saved) = store.previous_workflow_run(&operation, key, &fingerprint)? {
        return Ok(saved);
    }
    let event = admission_event(
        store,
        name,
        &request.revision,
        &workspace,
        Value::Object(request.inputs),
        cfg,
    )?;
    Ok(store.commit_workflow_session(
        &event,
        &request.session_id,
        &operation,
        key,
        &fingerprint,
        cfg.and_then(|c| c.config().limits.max_queued)
            .unwrap_or(128),
    )?)
}

fn scope(store: &Store, run: &RunId, admission: &Event) -> Result<Scope, Error> {
    if let Some(digest) = admission.data["pinned_revisions"]["workflow_launch"].as_str() {
        let scope: Scope = serde_json::from_value(get(store, digest)?)?;
        if scope.revision != admission.data["pinned_revisions"]["workflow"]
            || scope.workspace_revision != admission.data["pinned_revisions"]["workspace"]
        {
            return Err(Error::Stale);
        }
        return Ok(scope);
    }
    let s = store.scheduled_launch(run)?.ok_or(Error::Stale)?;
    if s.policy_revision
        != format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(b"tenon.local_owner.schedule_admission.v1")
        )
    {
        return Err(Error::Denied);
    }
    Ok(Scope {
        config: admission.data["pinned_revisions"]["config"]
            .as_str()
            .map(str::to_owned),
        principal: s.principal,
        workspace: s.definition.workspace_id,
        workspace_revision: s.workspace_revision,
        workflow: s.workflow_id,
        revision: s.definition.workflow_revision,
        inputs: Value::Object(s.definition.inputs),
    })
}

#[derive(Serialize)]
struct Progress {
    phase: NodePhase,
    ordinal: u8,
    output_ref: Option<String>,
    tool_seal: Option<String>,
    verification_ref: Option<String>,
    started_at: Option<Timestamp>,
}
type Nodes = BTreeMap<String, Progress>;
fn history(store: &Store, run: &RunId, revision: &str) -> Result<Nodes, Error> {
    let mut result = Nodes::new();
    let mut seq = Counter::default();
    loop {
        let batch = store.events_after(run, seq, 128)?;
        if batch.is_empty() {
            return Ok(result);
        }
        for e in batch {
            seq = e.seq;
            if seq.get() > 16384 {
                return Err(Error::Limit);
            }
            if e.kind != "node.transition" {
                continue;
            }
            let n: tenon_protocol::record::NodeTransition =
                serde_json::from_value(Value::Object(e.data.clone()))?;
            if n.workflow_revision != revision {
                return Err(Error::Stale);
            }
            let prev = result.get(&n.node_id);
            let phase: NodePhase = serde_json::from_value(e.data["to"].clone())?;
            let ordinal = u8::try_from(n.ordinal.get()).map_err(|_| Error::Stale)?;
            let started_at = if phase == NodePhase::Running {
                Some(stored_time(&e.at)?)
            } else {
                prev.and_then(|p| p.started_at)
            };
            result.insert(
                n.node_id,
                Progress {
                    phase,
                    ordinal,
                    tool_seal: if n.reason == "tool_approval_required" {
                        n.output_ref.clone()
                    } else {
                        None
                    },
                    verification_ref: if matches!(
                        n.reason.as_str(),
                        "verification_requested" | "correction_requested"
                    ) {
                        n.output_ref.clone()
                    } else {
                        None
                    },
                    output_ref: if matches!(
                        n.reason.as_str(),
                        "tool_approval_required"
                            | "verification_requested"
                            | "correction_requested"
                    ) {
                        None
                    } else {
                        n.output_ref
                    },
                    started_at,
                },
            );
        }
    }
}

pub(crate) fn admitted_definition(
    store: &Store,
    run: &RunId,
    admission: &Event,
) -> Result<Value, Error> {
    let launch = scope(store, run, admission)?;
    if launch.principal != store.owner_id()? {
        return Err(Error::Denied);
    }
    let view = store.workflow(&launch.workflow, Some(&launch.revision))?;
    Ok(view.definition)
}

/// A human decision on a pinned gate node, separate from effect approvals.
#[derive(Serialize)]
pub struct PendingGate {
    pub node: String,
    pub prompt: String,
    pub ordinal: u8,
}

#[derive(Default)]
pub struct PendingReviews {
    pub gates: Vec<PendingGate>,
    pub verification: Option<verify::PendingVerification>,
}

pub fn pending_gates(store: &Store, run: &RunId) -> Result<Vec<PendingGate>, Error> {
    Ok(pending_reviews(store, run)?.gates)
}

pub fn pending_reviews(store: &Store, run: &RunId) -> Result<PendingReviews, Error> {
    let p = store.run_projection(run)?;
    if p.state.is_none() {
        return Err(Error::Stale);
    }
    if !p.attempt_active
        || p.cancel_requested
        || !matches!(
            p.state,
            Some(RunState::Running | RunState::AwaitingApproval | RunState::Verifying)
        )
    {
        return Ok(PendingReviews::default());
    }
    let first = store
        .events_after(run, Counter::default(), 1)?
        .pop()
        .ok_or(Error::Stale)?;
    let mut reviews = PendingReviews::default();
    if first.data["pinned_revisions"]["workflow"].is_null() {
        return Ok(reviews);
    }
    let launch = scope(store, run, &first)?;
    if launch.principal != store.owner_id()? {
        return Err(Error::Denied);
    }
    let def = definition(store, &launch)?;
    let workflow = def.workflow();
    let nodes = history(store, run, &launch.revision)?;
    for node in &workflow.nodes {
        let Some(progress) = nodes
            .get(&node.id)
            .filter(|p| p.phase == NodePhase::WaitingGate)
        else {
            continue;
        };
        match node.kind {
            NodeKind::Gate => reviews.gates.push(PendingGate {
                node: node.id.clone(),
                prompt: node.target.clone(),
                ordinal: progress.ordinal,
            }),
            NodeKind::Verify => {
                let checkpoint = progress.verification_ref.as_deref().ok_or(Error::Stale)?;
                reviews.verification = verify::pending(
                    store,
                    verify::Check {
                        run,
                        node: &node.id,
                        ordinal: progress.ordinal,
                        checkpoint,
                        generation: p.generation,
                    },
                    &launch,
                    workflow.contract_revision.as_deref().ok_or(Error::Stale)?,
                )?;
            }
            _ => {}
        }
    }
    Ok(reviews)
}

pub struct GateDecision<'a> {
    pub node: &'a str,
    pub generation: Counter,
    pub ordinal: u8,
    pub granted: bool,
}
struct Coordinator<'a> {
    store: &'a mut Store,
    run: &'a RunId,
    revision: &'a str,
    graph: &'a Workflow,
    config: Option<&'a ConfigRevision>,
    pending_children: BTreeMap<String, Option<RunId>>,
    workspace: &'a WorkspaceId,
    engine: WorkflowExecution<'a>,
    nodes: Nodes,
    deadline: Timestamp,
    clock_anchor: (Timestamp, std::time::Instant),
}

impl Coordinator<'_> {
    fn node(
        &mut self,
        id: &str,
        phase: NodePhase,
        ordinal: u8,
        reason: &str,
        output_ref: Option<String>,
    ) -> Result<(), Error> {
        let prior = self.nodes.get(id);
        let mut data = json!({"from":prior.map(|s|s.phase),"to":phase,"ordinal":ordinal.to_string(),"reason":reason,"node_id":id,"workflow_revision":self.revision});
        if let Some(reference) = &output_ref {
            data["output_ref"] = json!(reference)
        }
        let started_at = if phase == NodePhase::Running {
            Some(Timestamp::now())
        } else {
            prior.and_then(|s| s.started_at)
        };
        append(self.store, self.run, "node.transition", data)?;
        self.nodes.insert(
            id.into(),
            Progress {
                phase,
                ordinal,
                output_ref,
                tool_seal: None,
                verification_ref: None,
                started_at,
            },
        );
        Ok(())
    }
    fn settle_gate(
        &mut self,
        id: &str,
        ordinal: u8,
        granted: bool,
        reason: &str,
    ) -> Result<(), Error> {
        let execution = ExecutionId {
            node: id.into(),
            ordinal,
        };
        self.engine.decide_gate(&execution, granted)?;
        let output = if granted {
            let value = serde_json::to_value(self.engine.frozen_inputs(id)?)?;
            let digest = put(self.store, &value)?;
            self.engine
                .complete(&execution, Completion::Success(value))?;
            Some(digest)
        } else {
            None
        };
        self.node(
            id,
            if granted {
                NodePhase::Succeeded
            } else {
                NodePhase::Failed
            },
            ordinal,
            reason,
            output,
        )
    }
    fn now(&self) -> Timestamp {
        self.clock_anchor
            .0
            .checked_add(self.clock_anchor.1.elapsed())
            .unwrap_or(Timestamp::MAX)
            .max(Timestamp::now())
    }
    fn deadline_for(&self, id: &str) -> Timestamp {
        let timeout = self
            .graph
            .nodes
            .iter()
            .find(|n| n.id == id)
            .and_then(|n| n.timeout_seconds);
        node_deadline(
            self.deadline,
            self.nodes.get(id).and_then(|n| n.started_at),
            timeout,
        )
    }
    fn remaining(&self, id: &str) -> SignedDuration {
        self.deadline_for(id).duration_since(self.now())
    }
    fn expired(&self, id: &str) -> bool {
        self.remaining(id) <= SignedDuration::ZERO
    }
    fn drive(&mut self, decision: Option<GateDecision<'_>>) -> Result<(), Error> {
        let p = self.store.run_projection(self.run)?;
        let state = p.state.ok_or(Error::Stale)?;
        if let Some(d) = &decision
            && (p.generation != d.generation
                || !matches!(state, RunState::Running | RunState::AwaitingApproval)
                || self.engine.node_phase(d.node) != Some(NodePhase::WaitingGate)
                || self.nodes[d.node].ordinal != d.ordinal
                || self.nodes[d.node].tool_seal.is_some()
                || self.nodes[d.node].verification_ref.is_some())
        {
            return Err(Error::Stale);
        }
        match state {
            RunState::Queued => {
                transition(self.store, self.run, RunState::Running, "workflow_claim")?
            }
            RunState::Interrupted => {
                transition(self.store, self.run, RunState::Queued, "workflow_resume")?;
                transition(self.store, self.run, RunState::Running, "workflow_claim")?;
            }
            RunState::Running | RunState::AwaitingApproval => {}
            RunState::BlockedUnknown => {
                self.poll_verifier(true)?;
                self.poll_tools(true)?;
                return Ok(());
            }
            RunState::Cancelling => {
                if let Some(pending) = self.store.quiesce_children(self.run)? {
                    if pending == RunState::BlockedUnknown {
                        transition(self.store, self.run, pending, "child_unknown")?;
                    }
                    return Ok(());
                }
                self.poll_verifier(true)?;
                self.poll_tools(true)?;
                if self.store.run_projection(self.run)?.state == Some(RunState::BlockedUnknown) {
                    return Ok(());
                }
                let unsettled: Vec<_> = self
                    .graph
                    .nodes
                    .iter()
                    .filter(|n| {
                        !matches!(
                            self.engine.node_phase(&n.id),
                            Some(
                                NodePhase::Succeeded
                                    | NodePhase::Failed
                                    | NodePhase::Skipped
                                    | NodePhase::Cancelled
                            )
                        )
                    })
                    .map(|n| (n.id.clone(), self.nodes.get(&n.id).map_or(0, |v| v.ordinal)))
                    .collect();
                for (id, ordinal) in unsettled {
                    self.node(&id, NodePhase::Cancelled, ordinal, "cancel_requested", None)?
                }
                return transition(
                    self.store,
                    self.run,
                    RunState::Cancelled,
                    "workflow_quiescent",
                );
            }
            _ => return Ok(()),
        }
        if let Some(d) = decision {
            if self.expired(d.node) {
                self.settle_gate(d.node, d.ordinal, false, "node_deadline")?
            } else {
                self.settle_gate(
                    d.node,
                    d.ordinal,
                    d.granted,
                    if d.granted {
                        "owner_grant"
                    } else {
                        "owner_deny"
                    },
                )?
            }
        }
        self.poll_verifier(false)?;
        self.poll_tools(false)?;
        if self.store.run_projection(self.run)?.state == Some(RunState::BlockedUnknown) {
            return Ok(());
        }
        let expired: Vec<_> = self
            .nodes
            .iter()
            .filter(|(id, p)| {
                p.phase == NodePhase::WaitingGate
                    && p.tool_seal.is_none()
                    && p.verification_ref.is_none()
                    && self.expired(id)
            })
            .map(|(id, p)| (id.clone(), p.ordinal))
            .collect();
        for (id, ordinal) in expired {
            self.settle_gate(&id, ordinal, false, "node_deadline")?
        }
        loop {
            if self.now() >= self.deadline {
                if let Some(pending) = self.store.quiesce_children(self.run)? {
                    transition(self.store, self.run, pending, "child_deadline")?;
                    return Ok(());
                }
                self.poll_verifier(true)?;
                self.poll_tools(true)?;
                if self.store.run_projection(self.run)?.state == Some(RunState::BlockedUnknown) {
                    return Ok(());
                }
                let remaining: Vec<_> = self
                    .graph
                    .nodes
                    .iter()
                    .filter(|n| {
                        !matches!(
                            self.engine.node_phase(&n.id),
                            Some(
                                NodePhase::Succeeded
                                    | NodePhase::Failed
                                    | NodePhase::Skipped
                                    | NodePhase::Cancelled
                            )
                        )
                    })
                    .map(|n| (n.id.clone(), self.nodes.get(&n.id).map_or(0, |v| v.ordinal)))
                    .collect();
                for (id, ordinal) in remaining {
                    self.node(
                        &id,
                        NodePhase::Cancelled,
                        ordinal,
                        "workflow_deadline",
                        None,
                    )?
                }
                transition(self.store, self.run, RunState::Failed, "workflow_deadline")?;
                return Ok(());
            }
            // Recover a crash between recording the dispatch and entering its gate.
            let active = self
                .nodes
                .iter()
                .find(|(id, n)| {
                    n.phase == NodePhase::Running && !self.pending_children.contains_key(*id)
                })
                .map(|(id, n)| ExecutionId {
                    node: id.clone(),
                    ordinal: n.ordinal,
                });
            if let Some(execution) = active {
                let inputs = serde_json::to_value(self.engine.frozen_inputs(&execution.node)?)?;
                if limit(&inputs).is_err() {
                    self.engine.complete(
                        &execution,
                        Completion::Failure {
                            output: None,
                            retry: tenon_kernel::workflow::RetryDisposition::Stop,
                        },
                    )?;
                    self.node(
                        &execution.node,
                        NodePhase::Failed,
                        execution.ordinal,
                        "binding_limit",
                        None,
                    )?;
                    continue;
                }
                if self
                    .graph
                    .nodes
                    .iter()
                    .any(|n| n.id == execution.node && matches!(n.kind, NodeKind::Verify))
                {
                    self.prepare_verifier(&execution, &inputs)?;
                    continue;
                }
                if self
                    .graph
                    .nodes
                    .iter()
                    .any(|n| n.id == execution.node && matches!(n.kind, NodeKind::Agent))
                {
                    transition(self.store, self.run, RunState::Running, "agent_node")?;
                    self.agent(&execution, &inputs)?;
                    if self.engine.state() == ExecutionState::BlockedUnknown {
                        break;
                    }
                    continue;
                }
                if self
                    .graph
                    .nodes
                    .iter()
                    .any(|n| n.id == execution.node && matches!(n.kind, NodeKind::Tool))
                {
                    self.prepare_tool(&execution, &inputs)?;
                    continue;
                }
                self.engine.wait_for_gate(&execution)?;
                self.node(
                    &execution.node,
                    NodePhase::WaitingGate,
                    execution.ordinal,
                    "gate_prompted",
                    None,
                )?;
                continue;
            }
            match self.engine.advance() {
                Some(Step::Ready(id)) => {
                    self.node(&id, NodePhase::Ready, 0, "dependencies_ready", None)?
                }
                Some(Step::Skipped(id)) => {
                    self.node(&id, NodePhase::Skipped, 0, "unmatched_edges", None)?
                }
                Some(Step::BindingMissing { node, .. }) => {
                    self.node(&node, NodePhase::Failed, 0, "binding_missing", None)?
                }
                Some(Step::Dispatch(d)) => self.node(
                    &d.execution.node,
                    NodePhase::Running,
                    d.execution.ordinal,
                    "node_dispatch",
                    None,
                )?,
                Some(Step::Cancelled(id)) => {
                    self.node(&id, NodePhase::Cancelled, 0, "cancel_requested", None)?
                }
                None => break,
            }
        }
        let state = match self.engine.state() {
            ExecutionState::Running if !self.pending_children.is_empty() => RunState::Running,
            ExecutionState::AwaitingApproval => RunState::AwaitingApproval,
            ExecutionState::RunnerSucceeded
                if self.graph.contract_revision.is_some()
                    && !self.graph.nodes.iter().any(|n| {
                        matches!(n.kind, NodeKind::Verify)
                            && self.engine.node_phase(&n.id) == Some(NodePhase::Succeeded)
                    }) =>
            {
                RunState::Failed
            }
            ExecutionState::RunnerSucceeded => RunState::Succeeded,
            ExecutionState::Failed => RunState::Failed,
            ExecutionState::BlockedUnknown => RunState::BlockedUnknown,
            _ => return Err(Error::Stale),
        };
        if state == RunState::Succeeded
            && self.store.run_projection(self.run)?.state == Some(RunState::AwaitingApproval)
        {
            transition(self.store, self.run, RunState::Running, "gate_settled")?
        }
        transition(self.store, self.run, state, "workflow_progress")
    }
}

pub fn advance(
    store: &mut Store,
    run: &RunId,
    decision: Option<GateDecision<'_>>,
) -> Result<Value, Error> {
    advance_with_config(store, run, decision, None)
}
pub fn advance_with_config(
    store: &mut Store,
    run: &RunId,
    decision: Option<GateDecision<'_>>,
    cfg: Option<&ConfigRevision>,
) -> Result<Value, Error> {
    let admission = store
        .events_after(run, Counter::default(), 1)?
        .into_iter()
        .next()
        .ok_or(Error::Stale)?;
    let s = scope(store, run, &admission)?;
    let def = definition(store, &s)?;
    let state = store.run_projection(run)?.state.ok_or(Error::Stale)?;
    // Cleanup cannot dispatch new work. A changed policy must still permit us
    // to stop descendants and settle or quarantine their original effects.
    if !matches!(state, RunState::Cancelling | RunState::BlockedUnknown)
        && let Err(err) = validate(&s, def.workflow(), store, cfg)
    {
        match state {
            RunState::Queued => {
                transition(store, run, RunState::Running, "workflow_claim")?;
                transition(store, run, RunState::Failed, "launch_rejected")?;
            }
            RunState::Running | RunState::AwaitingApproval | RunState::Verifying
                if matches!(err, Error::Denied) && cfg.is_some() =>
            {
                transition(
                    store,
                    run,
                    RunState::Cancelling,
                    "workflow_authority_revoked",
                )?;
            }
            _ => {}
        }
        return Err(err);
    }
    let mut engine = WorkflowExecution::new(def.workflow(), s.inputs).map_err(|_| Error::Stale)?;
    let nodes = history(store, run, &s.revision)?;
    let mut total = 0;
    for (id, n) in &nodes {
        let output = n.output_ref.as_deref().map(|v| get(store, v)).transpose()?;
        if let Some(value) = &output {
            total += wire::canonical(value)?.len();
            if total > 16 << 20 {
                return Err(Error::Limit);
            }
        }
        engine.restore_node(id, n.phase, n.ordinal, output)?;
    }
    let deadline = workflow_deadline(&admission.at)?;
    let mut runner = Coordinator {
        store,
        run,
        revision: &s.revision,
        graph: def.workflow(),
        config: cfg,
        pending_children: BTreeMap::new(),
        workspace: &s.workspace,
        engine,
        nodes,
        deadline,
        clock_anchor: (Timestamp::now(), std::time::Instant::now()),
    };
    runner.drive(decision)?;
    let p = runner.store.run_projection(run)?;
    if p.state == Some(RunState::BlockedUnknown) {
        runner.store.close_quarantined_queue(run)?;
        runner.pending_children.clear();
    }
    let children: Vec<_> = runner.pending_children.into_values().flatten().collect();
    Ok(
        json!({"run_id":run,"generation":p.generation,"state":p.state,"workflow_revision":s.revision,"nodes":runner.nodes,"pending_child":children.first(),"pending_children":children}),
    )
}

/// Read a pinned node's prompt, resolved bindings and committed result without
/// executing the graph. Pending ancestors may leave an input unresolved.
pub fn inspect(store: &Store, run: &RunId, id: &str) -> Result<Value, Error> {
    let first = store
        .events_after(run, Counter::default(), 1)?
        .into_iter()
        .next()
        .ok_or(Error::Stale)?;
    let scope = scope(store, run, &first)?;
    if scope.principal != store.owner_id()? {
        return Err(Error::Denied);
    }
    let def = definition(store, &scope)?;
    let node = def
        .workflow()
        .nodes
        .iter()
        .find(|n| n.id == id)
        .ok_or(Error::Stale)?;
    let nodes = history(store, run, &scope.revision)?;
    let mut ancestors = BTreeMap::new();
    for binding in node.inputs.values() {
        if let tenon_protocol::workflow::Binding::Output { node: source, .. } = binding
            && !ancestors.contains_key(source)
            && let Some(reference) = nodes.get(source).and_then(|p| p.output_ref.as_deref())
        {
            ancestors.insert(source.clone(), get(store, reference)?);
        }
    }
    let inputs: Result<BTreeMap<_, _>, _> = node
        .inputs
        .iter()
        .map(|(key, b)| Ok((key, b.resolve(&scope.inputs, &ancestors)?)))
        .collect::<Result<_, tenon_protocol::workflow::BindingMissing>>();
    let progress = nodes.get(id);
    let verification = progress
        .and_then(|p| p.verification_ref.as_deref())
        .map(|r| get(store, r))
        .transpose()?;
    let result = progress
        .and_then(|p| p.output_ref.as_deref())
        .map(|reference| get(store, reference))
        .transpose()?;
    Ok(
        json!({"run_id":run,"workflow_revision":scope.revision,"generation":store.run_projection(run)?.generation,
        "node":id,"kind":node.kind,"target":node.target,"progress":progress,"bindings":inputs.ok(),"verification":verification,"output":result}),
    )
}

#[cfg(test)]
mod time_tests {
    use super::{Error, SignedDuration, Timestamp, node_deadline, stored_time, workflow_deadline};

    #[test]
    fn restored_deadlines_use_saved_instants_and_preserve_the_outer_limit() {
        let start = stored_time("2025-03-30T01:59:59.125+01:00").unwrap();
        let outer = workflow_deadline("2025-03-30T00:59:59.125Z").unwrap();
        assert_eq!(format!("{outer:.3}"), "2025-03-30T01:59:59.125Z");
        let node = node_deadline(outer, Some(start), Some(2));
        assert_eq!(format!("{node:.3}"), "2025-03-30T01:00:01.125Z");
        assert_eq!(node_deadline(outer, Some(start), Some(7200)), outer);
        assert_eq!(node_deadline(outer, None, Some(2)), outer);

        let late = Timestamp::MAX
            .checked_sub(SignedDuration::from_secs(10))
            .unwrap();
        assert!(matches!(
            workflow_deadline(&format!("{late:.3}")),
            Err(Error::Limit)
        ));
        assert_eq!(
            node_deadline(Timestamp::MAX, Some(late), Some(30)),
            Timestamp::MAX
        );
    }
}
