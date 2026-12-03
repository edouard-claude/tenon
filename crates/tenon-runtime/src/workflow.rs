//! Durable execution of immutable local workflow revisions.
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::SystemTime};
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
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Kernel(#[from] tenon_kernel::workflow::FeedbackError),
}
#[derive(Serialize, Deserialize)]
struct Scope {
    principal: PrincipalId,
    workspace: WorkspaceId,
    workspace_revision: String,
    workflow: String,
    revision: String,
    inputs: Value,
}
fn timestamp() -> DateTime<Utc> {
    SystemTime::now().into()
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
fn validate(scope: &Scope, def: &Workflow, store: &Store) -> Result<(), Error> {
    if scope.principal != store.owner_id()?
        || store.open_workspace_root(&scope.workspace)?.0.revision != scope.workspace_revision
    {
        return Err(Error::Denied);
    }
    if def.contract_revision.is_some()
        || def.nodes.iter().any(|n| !matches!(n.kind, NodeKind::Gate))
    {
        return Err(Error::Unsupported);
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
        at: timestamp().to_rfc3339_opts(SecondsFormat::Millis, true),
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
    let scope = Scope {
        principal: store.owner_id()?,
        workspace: workspace.clone(),
        workspace_revision: store.open_workspace_root(workspace)?.0.revision,
        workflow: id.into(),
        revision: revision.into(),
        inputs,
    };
    let def = definition(store, &scope)?;
    validate(&scope, def.workflow(), store)?;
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
    e.caused_by = Some(workspace.as_str().into());
    store.append(&e, zero)?;
    Ok(run)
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
    started_at: Option<DateTime<Utc>>,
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
                Some(e.at.parse().map_err(|_| Error::Stale)?)
            } else {
                prev.and_then(|p| p.started_at)
            };
            result.insert(
                n.node_id,
                Progress {
                    phase,
                    ordinal,
                    output_ref: n.output_ref,
                    started_at,
                },
            );
        }
    }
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
    engine: WorkflowExecution<'a>,
    nodes: Nodes,
    deadline: DateTime<Utc>,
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
            Some(timestamp())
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
    fn expired(&self, id: &str) -> bool {
        let now = timestamp();
        now >= self.deadline
            || self
                .graph
                .nodes
                .iter()
                .find(|n| n.id == id)
                .and_then(|n| n.timeout_seconds)
                .zip(self.nodes.get(id).and_then(|p| p.started_at))
                .is_some_and(|(seconds, start)| {
                    now >= start + chrono::Duration::seconds(i64::from(seconds))
                })
    }
    fn drive(&mut self, decision: Option<GateDecision<'_>>) -> Result<(), Error> {
        let p = self.store.run_projection(self.run)?;
        let state = p.state.ok_or(Error::Stale)?;
        if let Some(d) = &decision
            && (p.generation != d.generation
                || !matches!(state, RunState::Running | RunState::AwaitingApproval)
                || self.engine.node_phase(d.node) != Some(NodePhase::WaitingGate)
                || self.nodes[d.node].ordinal != d.ordinal)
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
        let expired: Vec<_> = self
            .nodes
            .iter()
            .filter(|(id, p)| p.phase == NodePhase::WaitingGate && self.expired(id))
            .map(|(id, p)| (id.clone(), p.ordinal))
            .collect();
        for (id, ordinal) in expired {
            self.settle_gate(&id, ordinal, false, "node_deadline")?
        }
        loop {
            if timestamp() >= self.deadline {
                transition(self.store, self.run, RunState::Failed, "workflow_deadline")?;
                return Ok(());
            }
            // Recover a crash between recording the dispatch and entering its gate.
            let active = self
                .nodes
                .iter()
                .find(|(_, n)| n.phase == NodePhase::Running)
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
            ExecutionState::AwaitingApproval => RunState::AwaitingApproval,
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
    let admission = store
        .events_after(run, Counter::default(), 1)?
        .into_iter()
        .next()
        .ok_or(Error::Stale)?;
    let s = scope(store, run, &admission)?;
    let def = definition(store, &s)?;
    if let Err(err) = validate(&s, def.workflow(), store) {
        if store.run_projection(run)?.state == Some(RunState::Queued) {
            transition(store, run, RunState::Running, "workflow_claim")?;
            transition(store, run, RunState::Failed, "launch_rejected")?;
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
    let deadline = admission
        .at
        .parse::<DateTime<Utc>>()
        .map_err(|_| Error::Stale)?
        + chrono::Duration::hours(1);
    let mut runner = Coordinator {
        store,
        run,
        revision: &s.revision,
        graph: def.workflow(),
        engine,
        nodes,
        deadline,
    };
    runner.drive(decision)?;
    let p = runner.store.run_projection(run)?;
    Ok(
        json!({"run_id":run,"generation":p.generation,"state":p.state,"workflow_revision":s.revision,"nodes":runner.nodes}),
    )
}
