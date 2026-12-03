use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
fn raw(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .unwrap()
}
fn run(home: &Path, args: &[&str]) -> Value {
    let got = raw(home, args);
    assert!(
        got.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    serde_json::from_slice(&got.stdout).unwrap()
}
fn setup(tmp: &Path, def: &Value) -> (std::path::PathBuf, String, String) {
    let home = tmp.join("home");
    let root = tmp.join("root");
    fs::create_dir(&root).unwrap();
    let ws = run(
        &home,
        &[
            "workspace",
            "register",
            root.to_str().unwrap(),
            "--label",
            "workspace",
        ],
    );
    let path = tmp.join("workflow.json");
    fs::write(&path, serde_json::to_vec(def).unwrap()).unwrap();
    let wf = run(&home, &["workflow", "import", path.to_str().unwrap()]);
    (
        home,
        ws["id"].as_str().unwrap().into(),
        wf["revision"].as_str().unwrap().into(),
    )
}
fn gate(id: &str, inputs: Value) -> Value {
    json!({"id":id,"kind":"gate","target":"Review this node","inputs":inputs})
}

#[test]
fn gates_recover_bindings_and_only_matched_failure_paths_execute() {
    let tmp = tempfile::tempdir().unwrap();
    let def = json!({"version":1,"id":"review","max_parallel":2,
        "nodes":[gate("approval",json!({"value":{"input_pointer":"/value"}})),gate("if_granted",json!({"again":{"node":"approval","pointer":"/value"}})),gate("if_denied",json!({}))],
        "edges":[{"from":"approval","to":"if_granted","on":"success"},{"from":"approval","to":"if_denied","on":"failure"}]});
    let (home, ws, rev) = setup(tmp.path(), &def);
    let start = || {
        run(
            &home,
            &[
                "workflow",
                "run",
                "review",
                "--revision",
                &rev,
                "--workspace",
                &ws,
                "--inputs",
                r#"{"value":null}"#,
            ],
        )
    };
    let pending = start();
    let id = pending["run_id"].as_str().unwrap();
    assert_eq!(pending["nodes"]["approval"]["phase"], "waiting_gate");
    assert!(
        !raw(
            &home,
            &[
                "workflow",
                "gate",
                id,
                "approval",
                "grant",
                "--ordinal",
                "2",
                "--generation",
                "1"
            ]
        )
        .status
        .success()
    );
    tenon_store::Store::open(&home)
        .unwrap()
        .recover_now()
        .unwrap();
    let resumed = run(&home, &["workflow", "advance", id]);
    assert_eq!(resumed["generation"], "2");
    assert!(
        !raw(
            &home,
            &[
                "workflow",
                "gate",
                id,
                "approval",
                "grant",
                "--ordinal",
                "1",
                "--generation",
                "1"
            ]
        )
        .status
        .success()
    );
    let first = run(
        &home,
        &[
            "workflow",
            "gate",
            id,
            "approval",
            "grant",
            "--ordinal",
            "1",
            "--generation",
            "2",
        ],
    );
    assert_eq!(first["nodes"]["if_denied"]["phase"], "skipped");
    let done = run(
        &home,
        &[
            "workflow",
            "gate",
            id,
            "if_granted",
            "grant",
            "--ordinal",
            "1",
            "--generation",
            "2",
        ],
    );
    assert_eq!(done["state"], "succeeded");
    let store = tenon_store::Store::open(&home).unwrap();
    let bytes = store
        .read_artifact(done["nodes"]["if_granted"]["output_ref"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"again":null})
    );
    drop(store);
    let pending = start();
    let id = pending["run_id"].as_str().unwrap();
    let recovery = run(
        &home,
        &[
            "workflow",
            "gate",
            id,
            "approval",
            "deny",
            "--ordinal",
            "1",
            "--generation",
            "1",
        ],
    );
    assert_eq!(recovery["nodes"]["if_granted"]["phase"], "skipped");
    let done = run(
        &home,
        &[
            "workflow",
            "gate",
            id,
            "if_denied",
            "grant",
            "--ordinal",
            "1",
            "--generation",
            "1",
        ],
    );
    assert_eq!(done["state"], "succeeded");
}
#[test]
fn schedule_launch_uses_the_original_inputs_and_revision() {
    let tmp = tempfile::tempdir().unwrap();
    let def = json!({"version":1,"id":"review","max_parallel":1,"nodes":[gate("gate",json!({"input":{"input_pointer":"/key"}}))],"edges":[]});
    let (home, ws, revision) = setup(tmp.path(), &def);
    use std::time::{Duration, SystemTime};
    let now = SystemTime::now();
    let due = tenon_store::schedules::DateTime::<tenon_store::schedules::Utc>::from(
        now + Duration::from_secs(10),
    );
    let schedule = json!({"workflow_revision":revision,"workspace_id":ws,"inputs":{"key":21},"trigger":{"at":due.to_rfc3339()},"enabled":true,"misfire":"latest","lookback_seconds":120});
    let mut store = tenon_store::Store::open(&home).unwrap();
    let spec =
        tenon_store::schedules::ScheduleDefinition::parse(&serde_json::to_vec(&schedule).unwrap())
            .unwrap();
    let owner = store.owner_id().unwrap();
    let saved = store.create_schedule(&spec, &owner, now.into()).unwrap();
    let fired = store.tick_local_schedule(&saved.id, due).unwrap();
    let id = fired.fires[0].run_id.as_ref().unwrap().as_str().to_owned();
    drop(store);
    assert_eq!(
        run(&home, &["workflow", "advance", &id])["state"],
        "awaiting_approval"
    );
    assert_eq!(
        run(
            &home,
            &[
                "workflow",
                "gate",
                &id,
                "gate",
                "grant",
                "--generation",
                "1",
                "--ordinal",
                "1"
            ]
        )["state"],
        "succeeded"
    );
}
