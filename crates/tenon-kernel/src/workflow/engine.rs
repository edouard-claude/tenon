use super::{InvalidWorkflow, order};
use serde_json::Value;
use std::collections::BTreeMap;
use tenon_protocol::workflow::{Condition, Join, Node, Workflow};
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodePhase {
    Pending,
    Ready,
    Running,
    WaitingGate,
    BlockedUnknown,
    Succeeded,
    Failed,
    Skipped,
    Cancelled,
}

impl NodePhase {
    fn settled(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Skipped | Self::Cancelled
        )
    }

    fn matches(self, condition: Condition) -> bool {
        matches!(
            (self, condition),
            (Self::Succeeded, Condition::Always | Condition::Success)
                | (Self::Failed, Condition::Always | Condition::Failure)
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExecutionState {
    Running,
    AwaitingApproval,
    BlockedUnknown,
    Cancelling,
    Cancelled,
    RunnerSucceeded,
    Failed,
}

/// Node-local identity. The coordinator additionally fences by run and generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionId {
    pub node: String,
    pub ordinal: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Dispatch {
    pub execution: ExecutionId,
    pub inputs: BTreeMap<String, Value>,
}

/// One deterministic scheduling decision. Persist the decision before starting external work.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Ready(String),
    Skipped(String),
    BindingMissing { node: String, input: String },
    Dispatch(Dispatch),
    Cancelled(String),
}

/// The supervisor supplies evidence before marking a definitive failure safe to repeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDisposition {
    Stop,
    ProvenNoChanges,
    ProvenSafeKeyedRepeat,
}

#[derive(Debug)]
pub enum Completion {
    Success(Value),
    Failure {
        output: Option<Value>,
        retry: RetryDisposition,
    },
    Unknown,
    Cancelled,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FeedbackError {
    #[error("node attempt is stale or in an incompatible state")]
    Stale,
}

struct Slot<'a> {
    definition: &'a Node,
    predecessors: Vec<(&'a str, Condition)>,
    phase: NodePhase,
    ordinal: u8,
    bindings: Option<BTreeMap<String, Value>>,
}

/// Pure scheduler for one immutable admitted graph. The coordinator owns registry, deadline,
/// effect, authority and persistence checks. This type performs no I/O or time reads.
pub struct WorkflowExecution<'a> {
    slots: BTreeMap<&'a str, Slot<'a>>,
    inputs: Value,
    outputs: BTreeMap<String, Value>,
    capacity: usize,
    cancelling: bool,
}

impl<'a> WorkflowExecution<'a> {
    pub fn new(workflow: &'a Workflow, inputs: Value) -> Result<Self, InvalidWorkflow> {
        order(workflow)?;
        let mut slots = BTreeMap::new();
        for node in &workflow.nodes {
            slots.insert(
                node.id.as_str(),
                Slot {
                    definition: node,
                    predecessors: Vec::new(),
                    phase: NodePhase::Pending,
                    ordinal: 0,
                    bindings: None,
                },
            );
        }
        for edge in &workflow.edges {
            let slot = slots
                .get_mut(edge.to.as_str())
                .ok_or(InvalidWorkflow::Definition)?;
            slot.predecessors.push((&edge.from, edge.on));
        }
        Ok(Self {
            slots,
            inputs,
            outputs: BTreeMap::new(),
            capacity: usize::from(workflow.max_parallel),
            cancelling: false,
        })
    }

    /// Restore a node from a verified, pinned journal. Frozen bindings are
    /// reproducible from the immutable inputs and settled ancestor outputs.
    pub fn restore_node(
        &mut self,
        node: &str,
        phase: NodePhase,
        ordinal: u8,
        output: Option<Value>,
    ) -> Result<(), FeedbackError> {
        let slot = self.slots.get_mut(node).ok_or(FeedbackError::Stale)?;
        if ordinal > slot.definition.retries + 1
            || (matches!(
                phase,
                NodePhase::Running
                    | NodePhase::WaitingGate
                    | NodePhase::Succeeded
                    | NodePhase::BlockedUnknown
            ) && ordinal == 0)
        {
            return Err(FeedbackError::Stale);
        }
        slot.phase = phase;
        slot.ordinal = ordinal;
        if let Some(value) = output {
            self.outputs.insert(node.to_owned(), value);
        }
        Ok(())
    }

    pub fn frozen_inputs(&self, node: &str) -> Result<BTreeMap<String, Value>, FeedbackError> {
        let definition = self.slots.get(node).ok_or(FeedbackError::Stale)?.definition;
        definition
            .inputs
            .iter()
            .map(|(port, binding)| {
                let value = binding
                    .resolve(&self.inputs, &self.outputs)
                    .map_err(|_| FeedbackError::Stale)?;
                Ok((port.clone(), value.clone()))
            })
            .collect()
    }

    pub fn node_phase(&self, id: &str) -> Option<NodePhase> {
        self.slots.get(id).map(|slot| slot.phase)
    }

    pub fn output(&self, id: &str) -> Option<&Value> {
        self.outputs.get(id)
    }

    fn classify(&self, slot: &Slot<'_>) -> Option<NodePhase> {
        if slot.predecessors.is_empty() {
            return Some(NodePhase::Ready);
        }
        let mut matches = 0;
        for (id, condition) in &slot.predecessors {
            let phase = self.slots[id].phase;
            if !phase.settled() {
                return None;
            }
            matches += usize::from(phase.matches(*condition));
        }
        let selected = match slot.definition.join {
            Join::All => matches == slot.predecessors.len(),
            Join::Any => matches > 0,
        };
        Some(if selected {
            NodePhase::Ready
        } else {
            NodePhase::Skipped
        })
    }

    /// Repeatedly call until None, then await feedback or inspect state.
    pub fn advance(&mut self) -> Option<Step> {
        if self.cancelling {
            let (&id, slot) = self
                .slots
                .iter_mut()
                .find(|(_, slot)| matches!(slot.phase, NodePhase::Pending | NodePhase::Ready))?;
            slot.phase = NodePhase::Cancelled;
            return Some(Step::Cancelled(id.into()));
        }
        if self
            .slots
            .values()
            .any(|s| s.phase == NodePhase::BlockedUnknown)
        {
            return None;
        }

        // Classify all eligible pending nodes before choosing a dispatch. This keeps ordering
        // stable even when completion unlocks a smaller ID than one already waiting for a slot.
        let transition = self.slots.iter().find_map(|(&id, slot)| {
            if slot.phase != NodePhase::Pending {
                return None;
            }
            self.classify(slot).map(|phase| (id, phase))
        });
        if let Some((id, phase)) = transition {
            self.slots.get_mut(id)?.phase = phase;
            return Some(if phase == NodePhase::Ready {
                Step::Ready(id.into())
            } else {
                Step::Skipped(id.into())
            });
        }

        let occupied = self
            .slots
            .values()
            .filter(|s| matches!(s.phase, NodePhase::Running | NodePhase::WaitingGate))
            .count();
        if occupied >= self.capacity {
            return None;
        }
        let (&id, slot) = self
            .slots
            .iter_mut()
            .find(|(_, s)| s.phase == NodePhase::Ready)?;
        if slot.bindings.is_none() {
            let mut values = BTreeMap::new();
            for (input, binding) in &slot.definition.inputs {
                let Ok(value) = binding.resolve(&self.inputs, &self.outputs) else {
                    slot.phase = NodePhase::Failed;
                    return Some(Step::BindingMissing {
                        node: id.into(),
                        input: input.clone(),
                    });
                };
                values.insert(input.clone(), value.clone());
            }
            slot.bindings = Some(values);
        }
        slot.phase = NodePhase::Running;
        slot.ordinal += 1;
        Some(Step::Dispatch(Dispatch {
            execution: ExecutionId {
                node: id.into(),
                ordinal: slot.ordinal,
            },
            inputs: slot.bindings.as_ref()?.clone(),
        }))
    }

    pub fn request_cancel(&mut self) {
        if self.slots.values().any(|slot| !slot.phase.settled()) {
            self.cancelling = true;
        }
    }

    pub fn wait_for_gate(&mut self, execution: &ExecutionId) -> Result<(), FeedbackError> {
        if self.cancelling {
            return Err(FeedbackError::Stale);
        }
        self.slot_for(execution, NodePhase::Running)?.phase = NodePhase::WaitingGate;
        Ok(())
    }

    pub fn decide_gate(
        &mut self,
        execution: &ExecutionId,
        granted: bool,
    ) -> Result<(), FeedbackError> {
        if granted && self.cancelling {
            return Err(FeedbackError::Stale);
        }
        let slot = self.slot_for(execution, NodePhase::WaitingGate)?;
        slot.phase = if granted {
            NodePhase::Running
        } else {
            NodePhase::Failed
        };
        Ok(())
    }

    pub fn complete(
        &mut self,
        execution: &ExecutionId,
        result: Completion,
    ) -> Result<(), FeedbackError> {
        let waiting = self.node_phase(&execution.node) == Some(NodePhase::WaitingGate);
        let expected = if waiting && matches!(result, Completion::Unknown | Completion::Cancelled) {
            NodePhase::WaitingGate
        } else {
            NodePhase::Running
        };
        self.apply_completion(execution, expected, result)
    }

    /// Use only after authorized reconciliation establishes the definitive disposition.
    pub fn reconcile(
        &mut self,
        execution: &ExecutionId,
        result: Completion,
    ) -> Result<(), FeedbackError> {
        if matches!(result, Completion::Unknown) {
            return Err(FeedbackError::Stale);
        }
        self.apply_completion(execution, NodePhase::BlockedUnknown, result)
    }

    fn slot_for(
        &mut self,
        execution: &ExecutionId,
        expected: NodePhase,
    ) -> Result<&mut Slot<'a>, FeedbackError> {
        self.slots
            .get_mut(execution.node.as_str())
            .filter(|slot| slot.ordinal == execution.ordinal && slot.phase == expected)
            .ok_or(FeedbackError::Stale)
    }

    fn apply_completion(
        &mut self,
        execution: &ExecutionId,
        expected: NodePhase,
        result: Completion,
    ) -> Result<(), FeedbackError> {
        let cancelling = self.cancelling;
        let slot = self.slot_for(execution, expected)?;
        let (phase, output) = match result {
            Completion::Success(value) => (NodePhase::Succeeded, Some(value)),
            Completion::Failure { retry, .. }
                if !cancelling
                    && retry != RetryDisposition::Stop
                    && slot.ordinal <= slot.definition.retries =>
            {
                (NodePhase::Ready, None)
            }
            Completion::Failure { output, .. } => (NodePhase::Failed, output),
            Completion::Unknown => (NodePhase::BlockedUnknown, None),
            Completion::Cancelled if cancelling => (NodePhase::Cancelled, None),
            Completion::Cancelled => return Err(FeedbackError::Stale),
        };
        slot.phase = phase;
        if phase.settled() {
            slot.bindings = None;
        }
        if let Some(value) = output {
            self.outputs.insert(execution.node.clone(), value);
        }
        Ok(())
    }

    pub fn state(&self) -> ExecutionState {
        if self
            .slots
            .values()
            .any(|s| s.phase == NodePhase::BlockedUnknown)
        {
            return ExecutionState::BlockedUnknown;
        }
        let settled = self.slots.values().all(|s| s.phase.settled());
        if self.cancelling {
            return if settled {
                ExecutionState::Cancelled
            } else {
                ExecutionState::Cancelling
            };
        }
        if !settled {
            let waiting = self
                .slots
                .values()
                .filter(|s| s.phase == NodePhase::WaitingGate)
                .count();
            let other_runnable = self.slots.values().any(|s| {
                s.phase == NodePhase::Running
                    || (waiting < self.capacity
                        && (s.phase == NodePhase::Ready
                            || (s.phase == NodePhase::Pending && self.classify(s).is_some())))
            });
            return if waiting > 0 && !other_runnable {
                ExecutionState::AwaitingApproval
            } else {
                ExecutionState::Running
            };
        }
        // In a finite DAG, requiring every failure to have an actually executed recovery
        // successor also checks every selected recovery chain through to a successful leaf.
        for (&id, slot) in &self.slots {
            if slot.phase != NodePhase::Failed {
                continue;
            }
            let handled = self.slots.values().any(|successor| {
                successor.ordinal > 0
                    && successor
                        .predecessors
                        .iter()
                        .any(|(from, on)| *from == id && slot.phase.matches(*on))
            });
            if !handled {
                return ExecutionState::Failed;
            }
        }
        ExecutionState::RunnerSucceeded
    }
}

#[cfg(test)]
mod tests;
