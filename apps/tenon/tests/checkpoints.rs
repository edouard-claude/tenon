use serde_json::Value;
use std::{
    fs,
    os::unix::fs::symlink,
    path::Path,
    process::{Command, Output},
};

fn call(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(home)
        .env_remove("TENON_CONFIG")
        .args(args)
        .output()
        .unwrap()
}
fn ok(home: &Path, args: &[&str]) -> Value {
    let out = call(home, args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}
#[test]
fn snapshot_preview_conditional_apply_and_single_use() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = tmp.path().join("work");
    fs::create_dir(&root).unwrap();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("a"), "one").unwrap();
    fs::write(root.join("sub/b"), [0, 255, 1]).unwrap();
    let ws = ok(
        &home,
        &[
            "workspace",
            "register",
            root.to_str().unwrap(),
            "--label",
            "Example",
        ],
    );
    let id = ws["id"].as_str().unwrap();
    let checkpoint = ok(&home, &["workspace", "checkpoint", id, "sub/b", "a"]);
    let run = checkpoint["run"].as_str().unwrap();
    assert_eq!(checkpoint["files"], 2);
    fs::write(root.join("a"), "two").unwrap();
    fs::remove_file(root.join("sub/b")).unwrap();
    fs::write(root.join("untracked"), "preserve me").unwrap();
    let diff = ok(&home, &["workspace", "diff", id, "--source-run", run]);
    assert_eq!(diff.as_array().unwrap().len(), 2);
    let preview = || {
        ok(
            &home,
            &["workspace", "restore", "preview", id, "--source-run", run],
        )
    };
    let apply = |view: &Value| {
        call(
            &home,
            &[
                "workspace",
                "restore",
                "apply",
                id,
                "--run",
                view["run"].as_str().unwrap(),
                "--approve-plan",
                view["plan"].as_str().unwrap(),
            ],
        )
    };
    let old = preview();
    assert_eq!(old["changes"], diff);
    fs::write(root.join("a"), "intervening edit").unwrap();
    assert_eq!(apply(&old).status.code(), Some(3));
    assert!(!root.join("sub/b").exists());
    let fresh = preview();
    let done = apply(&fresh);
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    assert_eq!(fs::read(root.join("sub/b")).unwrap(), [0, 255, 1]);
    assert_eq!(fs::read(root.join("a")).unwrap(), b"one");
    assert_eq!(fs::read(root.join("untracked")).unwrap(), b"preserve me");
    assert_eq!(apply(&fresh).status.code(), Some(3));
    assert_eq!(
        ok(&home, &["inspect", fresh["run"].as_str().unwrap()])["state"],
        "succeeded"
    );
    assert!(
        ok(&home, &["workspace", "diff", id, "--source-run", run])
            .as_array()
            .unwrap()
            .is_empty()
    );
    let elsewhere = tmp.path().join("elsewhere");
    fs::write(&elsewhere, b"other").unwrap();
    symlink(&elsewhere, root.join("link")).unwrap();
    assert!(
        !call(&home, &["workspace", "checkpoint", id, "link"])
            .status
            .success()
    );
    assert!(
        !call(&home, &["workspace", "checkpoint", id, "../elsewhere"])
            .status
            .success()
    );
}
