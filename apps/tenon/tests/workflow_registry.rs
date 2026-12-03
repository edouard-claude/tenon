use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(home)
        .arg("workflow")
        .args(args)
        .output()
        .unwrap()
}

fn ok(home: &Path, args: &[&str]) -> Value {
    let result = run(home, args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

fn rejects(home: &Path, args: &[&str], reason: &str) {
    let result = run(home, args);
    assert_eq!(result.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&result.stderr).contains(reason),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn publish_edit_layout_replace_and_export_historical_revision() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let file = dir.path().join("workflow.json");
    let source = include_str!("../../../specification/examples/workflow.json");
    fs::write(&file, source).unwrap();
    let path = file.to_str().unwrap();
    let original = ok(&home, &["import", path]);
    let revision = original["revision"].as_str().unwrap();
    assert_eq!(revision.len(), 64);
    assert_eq!(original["definition"]["nodes"][0]["join"], "all");
    assert_eq!(original["definition"]["nodes"][0]["retries"], 0);
    assert_eq!(ok(&home, &["show", "review"]), original);
    assert_eq!(ok(&home, &["list"])["items"], json!([original]));
    rejects(&home, &["import", path], "expected revision");

    let empty = ok(&home, &["layout", "show", "review"]);
    assert_eq!(
        empty["definition"],
        json!({"workflow_revision":revision,"positions":{}})
    );
    let layout_file = dir.path().join("layout.json");
    let layout_path = layout_file.to_str().unwrap();
    let positions = json!({"workflow_revision":revision,"positions":{"review":{"x":-500,"y":100000},"summary":{"x":10,"y":-10}}});
    fs::write(&layout_file, positions.to_string()).unwrap();
    let initial_layout = empty["revision"].as_str().unwrap();
    let moved = ok(
        &home,
        &[
            "layout",
            "set",
            "review",
            layout_path,
            "--if-match",
            initial_layout,
        ],
    );
    assert_eq!(moved["definition"], positions);
    assert_ne!(moved["revision"], empty["revision"]);
    assert_eq!(ok(&home, &["show", "review"]), original);
    rejects(
        &home,
        &[
            "layout",
            "set",
            "review",
            layout_path,
            "--if-match",
            initial_layout,
        ],
        "expected revision",
    );

    let mut replacement = original["definition"].clone();
    replacement["nodes"].as_array_mut().unwrap().pop();
    replacement["edges"].as_array_mut().unwrap().pop();
    fs::write(&file, replacement.to_string()).unwrap();
    let updated = ok(&home, &["import", path, "--if-match", revision]);
    let trimmed = ok(&home, &["layout", "show", "review"]);
    assert_eq!(
        trimmed["definition"]["positions"],
        json!({"review":{"x":-500,"y":100000}})
    );
    assert_eq!(
        trimmed["definition"]["workflow_revision"],
        updated["revision"]
    );
    assert_ne!(trimmed["revision"], moved["revision"]);
    rejects(
        &home,
        &["import", path, "--if-match", revision],
        "expected revision",
    );
    rejects(
        &home,
        &[
            "layout",
            "set",
            "review",
            layout_path,
            "--if-match",
            trimmed["revision"].as_str().unwrap(),
        ],
        "different workflow revision",
    );
    assert_eq!(ok(&home, &["layout", "show", "review"]), trimmed);

    let historical = ok(&home, &["export", "review", "--revision", revision]);
    fs::write(&file, historical.to_string()).unwrap();
    let clone = ok(&dir.path().join("fresh"), &["import", path]);
    assert_eq!(clone, original);
    assert_eq!(ok(&home, &["export", "review"]), updated["definition"]);
}

#[test]
fn validation_rejects_duplicate_keys_and_unsafe_numbers_deep_in_literals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.json");
    let home = dir.path().join("home");
    for (literal, message) in [
        (r#"{"nested":0,"nested":1}"#, "duplicate JSON key"),
        ("9007199254740993", "unsafe JSON integer"),
    ] {
        let source = include_str!("../../../specification/examples/workflow.json").replace(
            r#""input_pointer": "/proposal""#,
            &format!(r#""literal":{literal}"#),
        );
        fs::write(&path, source).unwrap();
        rejects(&home, &["validate", path.to_str().unwrap()], message);
    }
    assert!(!home.exists());
}

#[test]
fn keyset_pages_and_invalid_layout_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.json");
    let home = dir.path().join("home");
    let mut sample: Value = serde_json::from_str(include_str!(
        "../../../specification/examples/workflow.json"
    ))
    .unwrap();
    let mut layout_name = Value::Null;
    for id in ["gamma", "alpha", "beta"] {
        sample["id"] = json!(id);
        fs::write(&path, sample.to_string()).unwrap();
        layout_name = ok(&home, &["import", path.to_str().unwrap()]);
    }
    let page = ok(&home, &["list", "--limit", "2"]);
    assert_eq!(page["next_cursor"], "beta");
    assert_eq!(page["items"][0]["id"], "alpha");
    assert_eq!(page["items"][1]["id"], "beta");
    let last = ok(&home, &["list", "--limit", "2", "--after", "beta"]);
    assert_eq!(last["items"][0]["id"], "gamma");
    assert!(last.get("next_cursor").is_none());
    let original = ok(&home, &["layout", "show", "beta"]);
    for (name, x) in [("summary", 100001), ("missing", 0)] {
        let invalid =
            json!({"workflow_revision":layout_name["revision"],"positions":{name:{"x":x,"y":0}}});
        fs::write(&path, invalid.to_string()).unwrap();
        rejects(
            &home,
            &[
                "layout",
                "set",
                "beta",
                path.to_str().unwrap(),
                "--if-match",
                original["revision"].as_str().unwrap(),
            ],
            "invalid position",
        );
        assert_eq!(ok(&home, &["layout", "show", "beta"]), original);
    }
}
