use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

fn cli(home: &Path, args: &[&str]) -> Value {
    let result = Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn local_owner_can_register_pause_inspect_and_preview_schedule() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let home = tmp.path().join("home");
    let workspace = cli(
        &home,
        &[
            "workspace",
            "register",
            root.to_str().unwrap(),
            "--label",
            "fixture",
        ],
    );
    let wf =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specification/examples/workflow.json");
    let workflow = cli(&home, &["workflow", "import", wf.to_str().unwrap()]);
    let definition = json!({"workflow_revision":workflow["revision"],"workspace_id":workspace["id"],"enabled":false,"inputs":{"proposal":"review"},
        "trigger":{"cron":"* * * * *","timezone":"Indian/Reunion"},"misfire":"latest","lookback_seconds":120});
    let path = tmp.path().join("schedule.json");
    fs::write(&path, definition.to_string()).unwrap();
    let schedule = cli(&home, &["schedule", "create", path.to_str().unwrap()]);
    let id = schedule["id"].as_str().unwrap();
    assert_eq!(schedule["status"], "paused");
    assert_eq!(cli(&home, &["schedule", "show", id]), schedule);
    assert_eq!(
        cli(&home, &["schedule", "list"])["items"],
        json!([schedule])
    );
    let activated = cli(
        &home,
        &[
            "schedule",
            "enable",
            id,
            "--if-match",
            schedule["revision"].as_str().unwrap(),
        ],
    );
    assert_eq!(activated["status"], "enabled");
    assert!(cli(&home, &["schedule", "preview", id])["fires"].is_array());
    let paused = cli(
        &home,
        &[
            "schedule",
            "disable",
            id,
            "--if-match",
            activated["revision"].as_str().unwrap(),
        ],
    );
    assert_eq!(paused, schedule);
    assert_eq!(cli(&home, &["schedule", "tick", id])["fires"], json!([]));
    assert_eq!(cli(&home, &["schedule", "fires", id]), json!([]));
}
