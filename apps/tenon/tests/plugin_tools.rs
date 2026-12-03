use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Local {
    temp: tempfile::TempDir,
    home: PathBuf,
    root: PathBuf,
    workspace: String,
    revision: String,
}
impl Local {
    fn raw(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tenon"))
            .arg("--home")
            .arg(&self.home)
            .args(args)
            .output()
            .unwrap()
    }
    fn success(&self, args: &[&str]) -> Value {
        let out = self.raw(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn denied(&self, args: &[&str]) {
        let out = self.raw(args);
        assert!(
            !out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/echo");
        let mut app = Self {
            temp,
            home,
            root,
            workspace: String::new(),
            revision: String::new(),
        };
        app.workspace = app.success(&[
            "workspace",
            "register",
            app.root.to_str().unwrap(),
            "--label",
            "test",
        ])["id"]
            .as_str()
            .unwrap()
            .into();
        app.revision = app.success(&["plugin", "install", fixture.to_str().unwrap()])["revision"]
            .as_str()
            .unwrap()
            .into();
        app.success(&["plugin", "enable", "echo", "--revision", &app.revision]);
        app
    }
    fn prepare(&self) -> String {
        self.success(&[
            "plugin",
            "prepare",
            "echo",
            "--workspace",
            &self.workspace,
            "--revision",
            &self.revision,
            "--operation",
            "echo",
            "--input-json",
            r#"{"message":"untrusted tool output"}"#,
        ])["seal"]
            .as_str()
            .unwrap()
            .into()
    }
    fn sql(&self, query: &str) {
        rusqlite::Connection::open(self.home.join("tenon.sqlite"))
            .unwrap()
            .execute_batch(query)
            .unwrap()
    }
}
#[test]
fn explicit_one_shot_decision_receipt_and_revision_fence() {
    let app = Local::new();
    let seal = app.prepare();
    app.denied(&["plugin", "dispatch", &seal]);
    let grant = app.success(&["plugin", "grant", &seal]);
    assert_eq!(grant["to"], "authorized");
    let receipt = app.success(&["plugin", "dispatch", &seal]);
    assert_eq!(
        receipt["output"],
        json!({"message":"untrusted tool output"})
    );
    assert_eq!(receipt["receipt"]["seal"], seal);
    assert_eq!(receipt["receipt"]["adapter_revision"], app.revision);
    assert_eq!(receipt["receipt"]["workspace_id"], app.workspace);
    assert_eq!(receipt["receipt"]["generation"], "1");
    app.denied(&["plugin", "dispatch", &seal]);
    let stored = app.success(&["plugin", "status", &seal]);
    assert_eq!(stored["receipt"], receipt["receipt"]);
    assert_eq!(stored["transition"]["receipt_ref"], receipt["receipt_ref"]);
    let seal = app.prepare();
    app.success(&["plugin", "deny", &seal]);
    app.denied(&["plugin", "grant", &seal]);
    app.denied(&["plugin", "dispatch", &seal]);
    let seal = app.prepare();
    app.success(&["plugin", "grant", &seal]);
    app.success(&["plugin", "disable", "echo", "--revision", &app.revision]);
    app.success(&["plugin", "enable", "echo", "--revision", &app.revision]);
    app.denied(&["plugin", "dispatch", &seal]);
    app.success(&["plugin", "revoke", &seal]);
    assert_eq!(
        app.success(&["plugin", "status", &seal])["transition"]["to"],
        "unsent"
    );
    app.denied(&["plugin", "dispatch", &seal]);
}
#[test]
fn postclaim_persistence_loss_quarantines_without_reexecution() {
    let app = Local::new();
    let seal = app.prepare();
    app.success(&["plugin", "grant", &seal]);
    app.sql("CREATE TRIGGER simulate_full BEFORE INSERT ON events WHEN json_extract(NEW.envelope,'$.kind')='effect.transition' AND json_extract(NEW.envelope,'$.data.to')='succeeded' BEGIN SELECT RAISE(ABORT,'synthetic disk full'); END;");
    app.denied(&["plugin", "dispatch", &seal]);
    app.sql("DROP TRIGGER simulate_full");
    assert_eq!(
        app.raw(&["plugin", "dispatch", &seal]).status.code(),
        Some(5)
    );
    let state = app.success(&["plugin", "status", &seal]);
    assert_eq!(state["transition"]["to"], "unknown");
    assert!(state["receipt"].is_null());
    let db = rusqlite::Connection::open(app.home.join("tenon.sqlite")).unwrap();
    let claims: u32 = db
        .query_row(
            "SELECT count(*) FROM events WHERE json_extract(envelope,'$.data.to')='dispatching'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(claims, 1);
}
#[test]
fn unregistered_operation_invalid_input_and_replaced_workspace_fail_closed() {
    let app = Local::new();
    for (op, input) in [
        ("missing", "{}"),
        ("echo", r#"{"x":1,"x":2}"#),
        ("echo", "null"),
    ] {
        app.denied(&[
            "plugin",
            "prepare",
            "echo",
            "--workspace",
            &app.workspace,
            "--revision",
            &app.revision,
            "--operation",
            op,
            "--input-json",
            input,
        ]);
    }
    let seal = app.prepare();
    app.success(&["plugin", "grant", &seal]);
    fs::rename(&app.root, app.temp.path().join("moved")).unwrap();
    fs::create_dir(&app.root).unwrap();
    app.denied(&["plugin", "dispatch", &seal]);
    assert_eq!(
        app.success(&["plugin", "status", &seal])["transition"]["to"],
        "authorized"
    );
}

#[test]
fn restoring_a_backup_preserves_history_but_closes_grants() {
    let mut app = Local::new();
    let seal = app.prepare();
    app.success(&["plugin", "grant", &seal]);
    let backup = app.temp.path().join("tenon.backup");
    assert!(
        app.raw(&["backup", backup.to_str().unwrap()])
            .status
            .success()
    );
    app.success(&["plugin", "dispatch", &seal]);
    app.home = app.temp.path().join("restored");
    assert!(
        app.raw(&["restore", backup.to_str().unwrap()])
            .status
            .success()
    );
    app.denied(&["plugin", "dispatch", &seal]);
    assert_eq!(
        app.success(&["plugin", "status", &seal])["transition"]["to"],
        "unsent"
    );
}

#[test]
fn permissioned_and_verifier_plugins_are_rejected_before_claim_and_guest_failure_has_receipt() {
    let app = Local::new();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/echo");
    let stage = app.temp.path().join("custom");
    fs::create_dir(&stage).unwrap();
    fs::copy(src.join("component.wasm"), stage.join("component.wasm")).unwrap();
    let original: Value =
        serde_json::from_slice(&fs::read(src.join("manifest.json")).unwrap()).unwrap();
    for case in ["capability", "verifier", "guest_failure"] {
        let mut manifest = original.clone();
        if case == "capability" {
            manifest["capabilities"] = json!(["workspace_read"])
        }
        if case == "verifier" {
            manifest["operations"][0]["kind"] = json!("verifier")
        }
        if case == "guest_failure" {
            manifest["operations"][0]["id"] = json!("unimplemented")
        }
        fs::write(
            stage.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let rev = app.success(&["plugin", "install", stage.to_str().unwrap()])["revision"]
            .as_str()
            .unwrap()
            .to_owned();
        app.success(&["plugin", "enable", "echo", "--revision", &rev]);
        let prepare = [
            "plugin",
            "prepare",
            "echo",
            "--workspace",
            &app.workspace,
            "--revision",
            &rev,
            "--operation",
            manifest["operations"][0]["id"].as_str().unwrap(),
            "--input-json",
            "{}",
        ];
        if case != "guest_failure" {
            app.denied(&prepare);
            continue;
        }
        let seal = app.success(&prepare)["seal"].as_str().unwrap().to_owned();
        app.success(&["plugin", "grant", &seal]);
        app.denied(&["plugin", "dispatch", &seal]);
        let state = app.success(&["plugin", "status", &seal]);
        assert_eq!(state["receipt"]["disposition"], "failed");
        assert!(state["receipt"]["output_ref"].is_null());
        app.denied(&["plugin", "dispatch", &seal]);
    }
}

#[test]
fn expired_approval_never_reaches_dispatch() {
    let app = Local::new();
    let request = app.success(&[
        "plugin",
        "prepare",
        "echo",
        "--workspace",
        &app.workspace,
        "--revision",
        &app.revision,
        "--operation",
        "echo",
        "--input-json",
        "{}",
        "--ttl-seconds",
        "1",
    ]);
    let seal = request["seal"].as_str().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(app.raw(&["plugin", "grant", seal]).status.code(), Some(3));
    app.denied(&["plugin", "dispatch", seal]);
}

#[test]
fn operator_approval_binds_effect_sequence_and_key() {
    use tenon_runtime::plugin_tools::{
        ApprovalChoice, ApproveRequest, decide_run, pending_approval,
    };
    use tenon_store::{Store, runs::RunError};
    let app = Local::new();
    let digest = app.prepare();
    let mut db = Store::open(&app.home).unwrap();
    let effect = tenon_runtime::plugin_tools::status(&mut db, &digest).unwrap();
    let id = effect["effect"]["run_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let pending = pending_approval(&mut db, &id).unwrap().unwrap();
    assert_eq!(pending["input"]["message"], "untrusted tool output");
    let key = tenon_runtime::runs::request_key();
    let mut req = ApproveRequest {
        expected_seq: pending["expected_seq"]
            .as_str()
            .unwrap()
            .to_owned()
            .try_into()
            .unwrap(),
        approval_id: "ap_00000000000000000000000000".into(),
        seal: digest,
        decision: ApprovalChoice::Grant,
    };
    assert!(matches!(
        decide_run(&mut db, &id, &req, &key),
        Err(RunError::Denied)
    ));
    req.approval_id = pending["approval_id"].as_str().unwrap().into();
    let granted = decide_run(&mut db, &id, &req, &key).unwrap();
    assert_eq!(
        decide_run(&mut db, &id, &req, &key).unwrap().last_seq,
        granted.last_seq
    );
    req.decision = ApprovalChoice::Deny;
    assert!(matches!(
        decide_run(&mut db, &id, &req, &key),
        Err(RunError::Conflict(_))
    ));
    assert!(pending_approval(&mut db, &id).unwrap().is_none());
    assert_eq!(granted.state, tenon_protocol::RunState::Running);
}

#[test]
fn racing_claim_with_revoke_or_cancel_obeys_the_first_durable_decision() {
    use std::sync::{Barrier, Mutex, mpsc};
    use tenon_runtime::{
        plugin_tools,
        runs::{Authority, RunService, request_key},
    };
    use tenon_store::{Store, plugin_effects::Step};

    for revoke in [true, false] {
        for claim_first in [true, false] {
            let app = Local::new();
            let digest = app.prepare();
            app.success(&["plugin", "grant", &digest]);
            let db = Store::open(&app.home).unwrap();
            let seal = tenon_effects::SealedEffect::verify_json(
                &db.read_artifact(&digest).unwrap(),
                &digest,
                1 << 20,
            )
            .unwrap();
            let run = seal.effect().run_id.clone();
            let expected = db.run_projection(&run).unwrap().last_seq;
            let db = Mutex::new(db);
            let ready = Barrier::new(2);
            let claim = || {
                let mut db = db.lock().unwrap();
                db.plugin_step(&seal, Step::Claim).is_ok()
            };
            let stop = || {
                let mut db = db.lock().unwrap();
                if revoke {
                    plugin_tools::decide(&mut db, &digest, plugin_tools::Decision::Revoke).is_ok()
                } else {
                    let owner = Authority::local(&db).unwrap();
                    RunService::new(&mut db, &owner, None)
                        .cancel(&run, expected, &request_key())
                        .is_ok()
                }
            };
            // Both requests have observed the same authority and sequence. Force
            // each permitted ordering at the exclusive store boundary.
            let (done, wait) = mpsc::channel();
            let (claimed, stopped) = std::thread::scope(|threads| {
                let rendezvous = &ready;
                let later_claim = &claim;
                let later_stop = &stop;
                let second = threads.spawn(move || {
                    rendezvous.wait();
                    wait.recv().unwrap();
                    if claim_first {
                        later_stop()
                    } else {
                        later_claim()
                    }
                });
                ready.wait();
                let first = if claim_first { claim() } else { stop() };
                done.send(()).unwrap();
                let second = second.join().unwrap();
                if claim_first {
                    (first, second)
                } else {
                    (second, first)
                }
            });
            assert_eq!((claimed, stopped), (claim_first, !claim_first));
            let mut db = db.into_inner().unwrap();
            db.recover_now().unwrap();
            let disposition = db.sealed_effect_state(&seal).unwrap();
            assert_eq!(
                disposition["to"],
                if claimed { "unknown" } else { "unsent" }
            );
            let events = db.events_after(&run, Default::default(), 100).unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e.kind == "effect.transition" && e.data["to"] == "dispatching")
                    .count(),
                usize::from(claimed)
            );
            assert!(db.plugin_step(&seal, Step::Claim).is_err());
        }
    }
}
