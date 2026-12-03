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
