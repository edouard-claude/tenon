use serde_json::{Value, json};
use tenon_effects::{Operation, SealError, SealedEffect};

const VECTOR: &[u8] = include_bytes!("../../../specification/examples/seal-input.json");
const CANONICAL: &[u8] = include_bytes!("../../../specification/examples/seal-canonical.txt");
const DIGEST: &str = include_str!("../../../specification/examples/seal-digest.txt");
const LIMIT: usize = 32_768;

fn template() -> Value {
    serde_json::from_slice(VECTOR).unwrap()
}
fn prepare(value: &Value) -> Result<SealedEffect, SealError> {
    SealedEffect::prepare_json(&serde_json::to_vec(value).unwrap(), LIMIT)
}

#[test]
fn published_vector_verifies_and_round_trips_typed_payload() {
    let effect = SealedEffect::verify_json(VECTOR, DIGEST.trim(), LIMIT).unwrap();
    assert_eq!(effect.canonical(), CANONICAL);
    assert_eq!(effect.digest(), DIGEST.trim());
    let resealed = SealedEffect::prepare(effect.effect(), LIMIT).unwrap();
    assert_eq!(resealed.digest(), effect.digest());
    assert!(matches!(
        effect.effect().operation,
        Operation::Write {
            expected_digest: None,
            ..
        }
    ));
    assert!(matches!(
        SealedEffect::prepare_json(VECTOR, VECTOR.len() - 1),
        Err(SealError::TooLarge)
    ));
}

#[test]
fn normalizes_paths_and_capabilities_but_preserves_positional_arguments() {
    let mut left = template();
    left["capabilities"] = json!(["workspace_write", "process_run"]);
    left["operation"] = json!("process.run");
    left["args"] = json!({"cwd": "dir/./sub//", "argv":["first","second"], "command_id":"list", "timeout_ms":80});
    let mut equivalent = left.clone();
    equivalent["capabilities"] = json!(["process_run", "workspace_write"]);
    equivalent["args"]["cwd"] = json!("dir/sub");
    let left = prepare(&left).unwrap();
    assert_eq!(left.digest(), prepare(&equivalent).unwrap().digest());
    equivalent["args"]["argv"] = json!(["second", "first"]);
    assert_ne!(left.digest(), prepare(&equivalent).unwrap().digest());
}

#[test]
fn rejects_invalid_inputs_and_changed_context() {
    for (pointer, value) in [
        ("/generation", json!("18446744073709551616")),
        ("/effect_id", json!("run_01ARZ3NDEKTSV4RRFFQ69G5FAV")),
        ("/principal", json!("ws_01ARZ3NDEKTSV4RRFFQ69G5FAV")),
        ("/workspace_id", json!("actor_01ARZ3NDEKTSV4RRFFQ69G5FAV")),
        ("/run_id", json!("fx_01ARZ3NDEKTSV4RRFFQ69G5FAV")),
        ("/args/path", json!("dir/../file")),
        ("/args/path", json!("/etc/passwd")),
        ("/args/path", json!(".")),
        ("/args/path", json!("file/.")),
        ("/args/path", json!("dir/\0")),
        ("/capabilities", json!(["read", "read"])),
        ("/expires_at", json!("not-a-date")),
    ] {
        let mut value_under_test = template();
        *value_under_test.pointer_mut(pointer).unwrap() = value;
        assert!(prepare(&value_under_test).is_err(), "{pointer}");
    }
    for (pointer, value) in [
        ("/principal", json!("actor_01ARZ3NDEKTSV4RRFFQ69G5FAW")),
        ("/adapter_revision", json!("1".repeat(64))),
        ("/policy_revision", json!("2".repeat(64))),
        ("/workspace_revision", json!("3".repeat(64))),
        ("/generation", json!("2")),
        ("/expires_at", json!("2026-12-05T00:00:00Z")),
        ("/args/path", json!("other.txt")),
    ] {
        let mut changed = template();
        *changed.pointer_mut(pointer).unwrap() = value;
        assert!(matches!(
            SealedEffect::verify_json(&serde_json::to_vec(&changed).unwrap(), DIGEST.trim(), LIMIT),
            Err(SealError::Mismatch)
        ));
    }
}

#[test]
fn handles_all_operation_shapes_and_rejects_crossed_arguments() {
    let hash = "0".repeat(64);
    for (name, args) in [
        ("workspace.read", json!({"path":"f","max_bytes":1})),
        (
            "inference.request",
            json!({"model_profile":"local","context_ref":hash,"toolset_revision":hash,"max_output_tokens":3}),
        ),
        (
            "process.run",
            json!({"cwd":".","argv":[],"command_id":"list","timeout_ms":1}),
        ),
        (
            "mcp.invoke",
            json!({"connection_id":"local","tool_name":"echo","descriptor_digest":hash,"input":{"unicode":"É"}}),
        ),
        (
            "delegated.turn",
            json!({"backend_profile":"local","input_ref":hash}),
        ),
        (
            "plugin.invoke",
            json!({"component_digest":hash,"operation_id":"check","input_ref":hash}),
        ),
        (
            "verifier.invoke",
            json!({"contract_revision":hash,"verifier_revision":hash,"candidate_ref":hash,"evidence_refs":[]}),
        ),
    ] {
        let mut value = template();
        value["operation"] = json!(name);
        value["args"] = args;
        let sealed = prepare(&value).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(sealed.canonical()).unwrap(),
            value
        );
        value["args"]["typo"] = json!(true);
        assert!(prepare(&value).is_err());
    }
}

#[test]
fn rejects_nested_duplicate_keys_and_unsafe_numbers_before_sealing() {
    let mut value = template();
    value["operation"] = json!("mcp.invoke");
    value["args"] = json!({"connection_id":"local","tool_name":"echo","descriptor_digest":"0".repeat(64),"input":{"nested":"REPLACE"}});
    let input = serde_json::to_string(&value).unwrap();
    for invalid in [
        r#"{"x":1,"\u0078":2}"#,
        "[9007199254740992]",
        "[-9007199254740992]",
        "[9.007199254740992e15]",
        "[1e900]",
    ] {
        assert!(
            SealedEffect::prepare_json(input.replace("\"REPLACE\"", invalid).as_bytes(), LIMIT)
                .is_err(),
            "{invalid}"
        );
    }
}
