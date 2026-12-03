use super::*;
use serde_json::json;

fn node(id: &str) -> Value {
    json!({"id":id, "kind":"agent", "target":"reviewer"})
}

fn edge(from: &str, to: &str, on: &str) -> Value {
    json!({"from":from,"to":to,"on":on})
}

fn workflow(cap: u8, nodes: Vec<Value>, edges: Vec<Value>) -> Workflow {
    serde_json::from_value(
        json!({"version":1,"id":"review","max_parallel":cap,"nodes":nodes,"edges":edges}),
    )
    .unwrap()
}

fn drain(engine: &mut WorkflowExecution<'_>) -> Vec<Dispatch> {
    let mut batch = Vec::new();
    while let Some(step) = engine.advance() {
        if let Step::Dispatch(dispatch) = step {
            batch.push(dispatch);
        }
    }
    batch
}

fn next(engine: &mut WorkflowExecution<'_>) -> Dispatch {
    let mut batch = drain(engine);
    assert_eq!(batch.len(), 1);
    batch.pop().unwrap()
}

fn fail() -> Completion {
    Completion::Failure {
        output: Some(json!({"why":"offline"})),
        retry: RetryDisposition::Stop,
    }
}

#[test]
fn roots_respect_capacity_and_newly_ready_nodes_compete_by_id() {
    let graph = workflow(
        2,
        ["z", "b", "a", "c"].map(node).to_vec(),
        vec![edge("a", "c", "success")],
    );
    let mut engine = WorkflowExecution::new(&graph, Value::Null).unwrap();
    let batch = drain(&mut engine);
    assert_eq!(
        batch
            .iter()
            .map(|d| d.execution.node.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    engine
        .complete(&batch[0].execution, Completion::Success(Value::Null))
        .unwrap();
    assert_eq!(next(&mut engine).execution.node, "c");
    assert_eq!(engine.state(), ExecutionState::Running);
}

#[test]
fn all_requires_every_edge_and_skips_never_activate_always() {
    let graph = workflow(
        2,
        ["a", "b", "c", "d"].map(node).to_vec(),
        vec![
            edge("a", "c", "failure"),
            edge("b", "c", "failure"),
            edge("c", "d", "always"),
        ],
    );
    let mut engine = WorkflowExecution::new(&graph, Value::Null).unwrap();
    let batch = drain(&mut engine);
    engine.complete(&batch[0].execution, fail()).unwrap();
    assert!(drain(&mut engine).is_empty());
    assert_eq!(engine.node_phase("c"), Some(NodePhase::Pending));
    engine
        .complete(&batch[1].execution, Completion::Success(Value::Null))
        .unwrap();
    assert!(drain(&mut engine).is_empty());
    assert_eq!(engine.node_phase("c"), Some(NodePhase::Skipped));
    assert_eq!(engine.node_phase("d"), Some(NodePhase::Skipped));
    assert_eq!(engine.state(), ExecutionState::Failed);
}

#[test]
fn any_waits_for_all_predecessors_and_recovers_an_actual_failure() {
    let mut recovery = node("recover");
    recovery["join"] = json!("any");
    recovery["inputs"] = json!({"why":{"node":"a","pointer":"/why"}});
    let graph = workflow(
        2,
        vec![node("a"), node("b"), recovery],
        vec![
            edge("a", "recover", "failure"),
            edge("b", "recover", "failure"),
        ],
    );
    let mut engine = WorkflowExecution::new(&graph, Value::Null).unwrap();
    let batch = drain(&mut engine);
    engine.complete(&batch[0].execution, fail()).unwrap();
    assert!(drain(&mut engine).is_empty());
    engine
        .complete(&batch[1].execution, Completion::Success(Value::Null))
        .unwrap();
    let attempt = next(&mut engine);
    assert_eq!(attempt.inputs["why"], json!("offline"));
    engine
        .complete(&attempt.execution, Completion::Success(json!("recovered")))
        .unwrap();
    assert_eq!(engine.state(), ExecutionState::RunnerSucceeded);
}

#[test]
fn failed_selected_recovery_branch_fails_workflow() {
    let graph = workflow(
        2,
        ["a", "b", "c"].map(node).to_vec(),
        vec![edge("a", "b", "failure"), edge("a", "c", "always")],
    );
    let mut engine = WorkflowExecution::new(&graph, Value::Null).unwrap();
    let root = next(&mut engine);
    engine.complete(&root.execution, fail()).unwrap();
    let fixes = drain(&mut engine);
    engine
        .complete(&fixes[0].execution, Completion::Success(Value::Null))
        .unwrap();
    engine.complete(&fixes[1].execution, fail()).unwrap();
    assert_eq!(engine.state(), ExecutionState::Failed);
}

#[test]
fn retries_reuse_frozen_null_inputs_increment_ordinal_and_reject_late_callbacks() {
    let mut a = node("a");
    a["inputs"] = json!({"text":{"input_pointer":"/proposal"}});
    a["retries"] = json!(1);
    let graph = workflow(1, vec![a], vec![]);
    let mut engine = WorkflowExecution::new(&graph, json!({"proposal":null})).unwrap();
    let mut first = next(&mut engine);
    first
        .inputs
        .insert("text".into(), json!("external mutation"));
    let retry = || Completion::Failure {
        output: None,
        retry: RetryDisposition::ProvenNoChanges,
    };
    engine.complete(&first.execution, retry()).unwrap();
    let second = next(&mut engine);
    assert_eq!(second.execution.ordinal, 2);
    assert_eq!(second.inputs["text"], Value::Null);
    assert_eq!(
        engine.complete(&first.execution, Completion::Success(Value::Null)),
        Err(FeedbackError::Stale)
    );
    engine.complete(&second.execution, retry()).unwrap();
    assert!(drain(&mut engine).is_empty());
    assert_eq!(engine.state(), ExecutionState::Failed);
}

#[test]
fn missing_binding_is_definitive_before_dispatch() {
    let mut a = node("a");
    a["inputs"] = json!({"text":{"input_pointer":"/proposal"}});
    let graph = workflow(1, vec![a], vec![]);
    let mut engine = WorkflowExecution::new(&graph, json!({})).unwrap();
    assert_eq!(engine.advance(), Some(Step::Ready("a".into())));
    assert_eq!(
        engine.advance(),
        Some(Step::BindingMissing {
            node: "a".into(),
            input: "text".into()
        })
    );
    assert_eq!(engine.state(), ExecutionState::Failed);
}

#[test]
fn quarantine_blocks_dispatch_until_reconciliation_and_stop_forbids_retry() {
    let mut a = node("a");
    a["retries"] = json!(2);
    let graph = workflow(1, vec![a, node("b")], vec![]);
    let mut engine = WorkflowExecution::new(&graph, Value::Null).unwrap();
    let first = next(&mut engine);
    engine
        .complete(&first.execution, Completion::Unknown)
        .unwrap();
    assert_eq!(engine.state(), ExecutionState::BlockedUnknown);
    assert!(drain(&mut engine).is_empty());
    assert_eq!(
        engine.complete(&first.execution, fail()),
        Err(FeedbackError::Stale)
    );
    engine.reconcile(&first.execution, fail()).unwrap();
    assert_eq!(engine.node_phase("a"), Some(NodePhase::Failed));
    assert_eq!(next(&mut engine).execution.node, "b");
}

#[test]
fn cancel_requires_quiescence_even_when_waiting_on_gate_or_unknown() {
    let graph = workflow(2, ["a", "b", "c"].map(node).to_vec(), vec![]);
    let mut engine = WorkflowExecution::new(&graph, Value::Null).unwrap();
    let batch = drain(&mut engine);
    engine.wait_for_gate(&batch[0].execution).unwrap();
    assert_eq!(engine.state(), ExecutionState::Running);
    engine.wait_for_gate(&batch[1].execution).unwrap();
    assert_eq!(engine.state(), ExecutionState::AwaitingApproval);
    engine
        .complete(&batch[1].execution, Completion::Unknown)
        .unwrap();
    engine.request_cancel();
    assert!(drain(&mut engine).is_empty());
    assert_eq!(engine.node_phase("c"), Some(NodePhase::Cancelled));
    assert_eq!(engine.state(), ExecutionState::BlockedUnknown);
    engine
        .complete(&batch[0].execution, Completion::Cancelled)
        .unwrap();
    engine
        .reconcile(&batch[1].execution, Completion::Cancelled)
        .unwrap();
    assert_eq!(engine.state(), ExecutionState::Cancelled);
}
