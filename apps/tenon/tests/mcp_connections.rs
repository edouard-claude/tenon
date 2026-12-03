use serde_json::{Value, json};
use std::{fs, process::Command};
#[test]
fn stdio_discovery_requires_explicit_registration_and_preserves_the_last_complete_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let remote = tmp.path().join("remote");
    let path = tmp.path().join("local.json");
    let bin = env!("CARGO_BIN_EXE_tenon");
    let raw = |args: &[&str]| {
        Command::new(bin)
            .arg("--home")
            .arg(&home)
            .args(["mcp", "connections"])
            .args(args)
            .output()
            .unwrap()
    };
    let ok = |args: &[&str]| {
        let out = raw(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    fs::write(&path,serde_json::to_vec(&json!({"transport":"stdio","command":bin,"args":["--home",remote,"mcp","serve","--tools","status"]})).unwrap()).unwrap();
    let first = ok(&["register", "peer", path.to_str().unwrap()]);
    let epoch = first["epoch"].as_str().unwrap();
    assert!(!raw(&["tools", "peer"]).status.success());
    let snapshot = ok(&["discover", "peer"]);
    let catalog = ok(&["tools", "peer"]);
    assert_eq!(
        catalog["tools"][0]["descriptor"]["name"],
        "tenon.run.status"
    );
    assert_eq!(catalog["tools"][0]["revision"].as_str().unwrap().len(), 64);
    assert_eq!(
        ok(&["discover", "peer"])["catalog_ref"],
        snapshot["catalog_ref"]
    );
    let child = tenon_store::Store::open(&remote).unwrap();
    assert!(!raw(&["discover", "peer"]).status.success());
    assert_eq!(ok(&["tools", "peer"]), catalog);
    drop(child);
    assert_eq!(
        ok(&["revoke", "peer", "--expected-epoch", epoch])["enabled"],
        false
    );
    assert!(!raw(&["discover", "peer"]).status.success());
    assert_eq!(ok(&["show", "peer"])["catalog_ref"], Value::Null);
}

#[test]
#[ignore = "requires an independent Python MCP SDK installation"]
fn independent_mcp_sdk_roundtrip() {
    let python = std::env::var_os("TENON_MCP_SDK_PYTHON").unwrap_or_else(|| "python3".into());
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/test-mcp-sdk.py");
    assert!(
        Command::new(python)
            .arg(script)
            .arg(env!("CARGO_BIN_EXE_tenon"))
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn sealing_checks_arguments_and_restoring_closes_the_exact_owner_grant() {
    use tenon_runtime::{mcp_tools, plugin_tools};
    use tenon_store::{Store, mcp::Definition};
    let tmp = tempfile::tempdir().unwrap();
    let mut db = Store::open(&tmp.path().join("home")).unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let workspace = db.register_workspace(&root, "fixture").unwrap().id;
    let peer = db
        .mcp_register(
            "peer",
            &Definition::Stdio {
                command: "/usr/bin/false".into(),
                args: vec![],
            },
            None,
        )
        .unwrap();
    let descriptor = json!({"name":"echo","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}});
    let revision = tenon_protocol::json::canonical(&descriptor).unwrap();
    use sha2::{Digest, Sha256};
    let catalog = json!([{"name":"peer:echo","revision":format!("{:x}",Sha256::digest(revision)),"descriptor":descriptor}]);
    db.mcp_publish(&peer, &catalog).unwrap();
    assert!(mcp_tools::prepare(&mut db, &workspace, "peer", "echo", br#"{"text":1}"#, 60).is_err());
    let proposal = mcp_tools::prepare(
        &mut db,
        &workspace,
        "peer",
        "echo",
        br#"{"text":"exact"}"#,
        60,
    )
    .unwrap();
    let seal = proposal["seal"].as_str().unwrap();
    let id = serde_json::from_value(proposal["effect"]["run_id"].clone()).unwrap();
    let pending = plugin_tools::pending_approval(&mut db, &id)
        .unwrap()
        .unwrap();
    assert_eq!(pending["input"], json!({"text":"exact"}));
    let grant=serde_json::from_value(json!({"expected_seq":pending["expected_seq"],"approval_id":pending["approval_id"],"seal":seal,"decision":"grant"})).unwrap();
    plugin_tools::decide_run(&mut db, &id, &grant, &tenon_runtime::runs::request_key()).unwrap();
    let snapshot = tmp.path().join("backup");
    db.backup(&snapshot).unwrap();
    let fresh = tmp.path().join("restored");
    Store::restore(&snapshot, &fresh).unwrap();
    let copy = Store::open(&fresh).unwrap();
    let history = mcp_tools::status(&copy, seal).unwrap();
    assert_eq!(history["transition"]["to"], "unsent");
    assert_eq!(history["receipt"]["seal"], seal);
    assert_eq!(history["receipt"]["disposition"], "unsent");
    assert_eq!(
        mcp_tools::status(&db, seal).unwrap()["transition"]["to"],
        "authorized"
    );
}
