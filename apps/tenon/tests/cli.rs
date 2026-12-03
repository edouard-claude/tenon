use std::{fs, path::Path, process::Command};

#[test]
fn initializes_a_local_home() {
    let home = tempfile::tempdir().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(home.path())
        .arg("init")
        .output()
        .unwrap();
    assert!(result.status.success(), "{:?}", result.stderr);
    assert!(home.path().join("tenon.sqlite").is_file());
}

#[test]
fn validates_the_spec_example_and_rejects_cycles() {
    let example =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specification/examples/workflow.json");
    let result = Command::new(env!("CARGO_BIN_EXE_tenon"))
        .args(["workflow", "validate"])
        .arg(example)
        .output()
        .unwrap();
    assert!(result.status.success(), "{:?}", result.stderr);

    let temporary = tempfile::tempdir().unwrap();
    let cycle = temporary.path().join("cycle.json");
    fs::write(
        &cycle,
        r#"{
            "version": 1,
            "id": "cyclic",
            "max_parallel": 1,
            "nodes": [{"id": "a", "kind": "tool", "target": "example"}],
            "edges": [{"from": "a", "to": "a", "on": "always"}]
        }"#,
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_tenon"))
        .args(["workflow", "validate"])
        .arg(cycle)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&result.stderr).trim(),
        "workflow contains a cycle"
    );
}
