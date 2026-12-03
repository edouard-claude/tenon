use std::collections::{BTreeMap, BTreeSet};
use tenon_protocol::workflow::{Binding, Workflow};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum InvalidWorkflow {
    #[error("invalid workflow version, identifier, revision or resource limit")]
    Definition,
    #[error("invalid or duplicate node {0}")]
    Node(String),
    #[error("unknown node or duplicate edge from {0} to {1}")]
    Edge(String, String),
    #[error("workflow contains a cycle")]
    Cycle,
    #[error(
        "input {input} of node {node} must select an ancestor output with a valid JSON Pointer"
    )]
    Binding { node: String, input: String },
}

/// Validates the static graph and returns a stable topological order.
/// Registry-dependent target and port checks belong to admission.
pub fn order(workflow: &Workflow) -> Result<Vec<&str>, InvalidWorkflow> {
    if workflow.version != 1
        || !valid_id(&workflow.id)
        || !(1..=256).contains(&workflow.nodes.len())
        || workflow.edges.len() > 4096
        || !(1..=64).contains(&workflow.max_parallel)
        || workflow.contract_revision.as_ref().is_some_and(|revision| {
            revision.len() != 64
                || !revision
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        })
    {
        return Err(InvalidWorkflow::Definition);
    }

    let mut degree = BTreeMap::new();
    for node in &workflow.nodes {
        if !valid_id(&node.id)
            || !(1..=512).contains(&node.target.chars().count())
            || node.retries > 10
            || node
                .timeout_seconds
                .is_some_and(|seconds| !(1..=86400).contains(&seconds))
            || degree.insert(node.id.as_str(), 0usize).is_some()
        {
            return Err(InvalidWorkflow::Node(node.id.clone()));
        }
    }

    let mut edges = BTreeSet::new();
    let mut successors: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for edge in &workflow.edges {
        let (from, to) = (edge.from.as_str(), edge.to.as_str());
        if !degree.contains_key(from) || !edges.insert((from, to, edge.on)) {
            return Err(InvalidWorkflow::Edge(edge.from.clone(), edge.to.clone()));
        }
        *degree
            .get_mut(to)
            .ok_or_else(|| InvalidWorkflow::Edge(edge.from.clone(), edge.to.clone()))? += 1;
        successors.entry(from).or_default().push(to);
    }

    let mut ready: BTreeSet<_> = degree
        .iter()
        .filter_map(|(&id, &count)| (count == 0).then_some(id))
        .collect();
    let mut ancestors: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut ordered = Vec::with_capacity(degree.len());
    while let Some(id) = ready.pop_first() {
        let mut parents = ancestors.get(id).cloned().unwrap_or_default();
        parents.insert(id);
        ordered.push(id);
        for &successor in successors.get(id).into_iter().flatten() {
            ancestors.entry(successor).or_default().extend(&parents);
            let count = degree
                .get_mut(successor)
                .ok_or(InvalidWorkflow::Definition)?;
            *count -= 1;
            if *count == 0 {
                ready.insert(successor);
            }
        }
    }
    if ordered.len() != workflow.nodes.len() {
        return Err(InvalidWorkflow::Cycle);
    }

    for node in &workflow.nodes {
        for (input, binding) in &node.inputs {
            let valid = match binding {
                Binding::Literal { .. } => true,
                Binding::Input { input_pointer } => valid_pointer(input_pointer),
                Binding::Output {
                    node: source,
                    pointer,
                } => {
                    valid_pointer(pointer)
                        && ancestors
                            .get(node.id.as_str())
                            .is_some_and(|parents| parents.contains(source.as_str()))
                }
            };
            if !valid {
                return Err(InvalidWorkflow::Binding {
                    node: node.id.clone(),
                    input: input.clone(),
                });
            }
        }
    }
    Ok(ordered)
}

fn valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    id.len() <= 64
        && bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

fn valid_pointer(pointer: &str) -> bool {
    if !pointer.is_empty() && !pointer.starts_with('/') {
        return false;
    }
    let mut bytes = pointer.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'~' && !matches!(bytes.next(), Some(b'0' | b'1')) {
            return false;
        }
    }
    true
}

mod engine;
pub use engine::{
    Completion, Dispatch, ExecutionId, ExecutionState, FeedbackError, NodePhase, RetryDisposition,
    Step, WorkflowExecution,
};
