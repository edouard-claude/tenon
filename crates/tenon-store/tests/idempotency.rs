use tenon_store::{
    Store,
    definitions::{DefinitionError, WorkflowResource},
};

#[test]
fn lost_response_retries_return_committed_etags_before_comparing_the_current_head() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path()).unwrap();
    let actor = store.owner_id().unwrap();
    let first = include_bytes!("../../../specification/examples/workflow.json");
    let mut replacement: serde_json::Value = serde_json::from_slice(first).unwrap();
    replacement["max_parallel"] = serde_json::json!(2);
    let second = serde_json::to_vec(&replacement).unwrap();
    let resource = WorkflowResource::Definition;
    let created = store
        .put_workflow_resource(
            &actor,
            "review",
            resource,
            "00112233445566778899aabbccddeeff",
            None,
            first,
        )
        .unwrap();
    let previous = Some(created.etag.as_str());
    let key = "ff112233445566778899aabbccddeeff";
    let updated = store
        .put_workflow_resource(&actor, "review", resource, key, previous, &second)
        .unwrap();
    assert_ne!(created.etag, updated.etag);
    drop(store);
    let mut store = Store::open(temp.path()).unwrap();
    let repeated = store
        .put_workflow_resource(&actor, "review", resource, key, previous, &second)
        .unwrap();
    assert_eq!(repeated.etag, updated.etag);
    assert_eq!(repeated.body, updated.body);
    assert!(matches!(
        store.put_workflow_resource(&actor, "review", resource, key, None, &second),
        Err(DefinitionError::IdempotencyConflict)
    ));
    assert!(matches!(
        store.put_workflow_resource(
            &actor,
            "review",
            resource,
            "10112233445566778899aabbccddeeff",
            previous,
            &second
        ),
        Err(DefinitionError::Precondition)
    ));
}
