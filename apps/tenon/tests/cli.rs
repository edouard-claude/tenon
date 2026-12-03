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

#[test]
fn backs_up_and_restores_history_without_overwriting_an_existing_home() {
    let temporary = tempfile::tempdir().unwrap();
    let original = temporary.path().join("original");
    let restored = temporary.path().join("restored");
    let snapshot = temporary.path().join("snapshot.sqlite");
    fs::create_dir(&original).unwrap();
    fs::write(
        original.join("tenon.sqlite"),
        include_bytes!("../../../crates/tenon-store/tests/fixtures/pre-r2.sqlite"),
    )
    .unwrap();
    let cli = |home: &Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tenon"));
        cmd.arg("--home").arg(home);
        cmd
    };
    assert!(
        cli(&original)
            .arg("backup")
            .arg(&snapshot)
            .output()
            .unwrap()
            .status
            .success()
    );
    let before = fs::read(&snapshot).unwrap();
    assert!(
        !cli(&original)
            .arg("backup")
            .arg(&snapshot)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(before, fs::read(&snapshot).unwrap());
    assert!(
        cli(&restored)
            .arg("restore")
            .arg(&snapshot)
            .output()
            .unwrap()
            .status
            .success()
    );
    let replay = |home: &Path| {
        let result = cli(home)
            .args(["replay", "run_00000000000000000000000000"])
            .output()
            .unwrap();
        assert!(result.status.success());
        result.stdout
    };
    let history = replay(&original);
    assert!(!history.is_empty());
    assert_eq!(history, replay(&restored));
    assert!(
        !cli(&restored)
            .arg("restore")
            .arg(&snapshot)
            .output()
            .unwrap()
            .status
            .success()
    );

    let corrupt = temporary.path().join("corrupt.sqlite");
    fs::write(&corrupt, b"incomplete backup").unwrap();
    let failed = temporary.path().join("failed");
    assert!(
        !cli(&failed)
            .arg("restore")
            .arg(corrupt)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!failed.join("tenon.sqlite").exists());
}

#[test]
fn recover_and_inspect_a_migrated_run() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("tenon.sqlite"),
        include_bytes!("../../../crates/tenon-store/tests/fixtures/pre-r2.sqlite"),
    )
    .unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tenon"))
            .arg("--home")
            .arg(home.path())
            .args(args)
            .output()
            .unwrap()
    };
    let recovered = cli(&["recover"]);
    assert!(recovered.status.success(), "{:?}", recovered.stderr);
    let report: serde_json::Value = serde_json::from_slice(&recovered.stdout).unwrap();
    assert_eq!(report["interrupted"], 1);
    let inspected = cli(&["inspect", "run_00000000000000000000000000"]);
    assert!(inspected.status.success(), "{:?}", inspected.stderr);
    let run: serde_json::Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(run["state"], "interrupted");
    assert_eq!(run["generation"], "2");
    assert_eq!(run["attempt_active"], false);
    assert_eq!(
        cli(&["inspect", "run_00000000000000000000000001"])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn profiles_respect_config_relative_paths_and_reject_invalid_references() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("tenon.toml");
    let example = include_str!("../../../specification/examples/tenon.toml");
    fs::write(&config, example).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tenon"))
            .arg("--config")
            .arg(&config)
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&["init"]).status.success());
    assert!(dir.path().join("state/tenon.sqlite").is_file());
    let models = run(&["models", "list"]);
    assert_eq!(
        serde_json::from_slice::<Vec<String>>(&models.stdout).unwrap(),
        ["delegated", "local", "remote"]
    );
    assert!(run(&["agents", "show", "reviewer"]).status.success());
    fs::write(
        &config,
        example.replace("model = \"local\"", "model = \"missing\""),
    )
    .unwrap();
    assert_eq!(run(&["agents", "list"]).status.code(), Some(2));
}
