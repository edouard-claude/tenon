use std::{fs, path::Path, process::Command};

#[test]
fn install_activate_disable_and_restore_the_component() {
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path().join("home");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/echo");
    let cli = |home: &Path, args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_tenon"))
            .arg("--home")
            .arg(home)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    let staged: serde_json::Value = serde_json::from_slice(&cli(
        &home,
        &["plugin", "install", fixture.to_str().unwrap()],
    ))
    .unwrap();
    assert_eq!(staged["active"], false);
    let digest = staged["revision"].as_str().unwrap();
    let activated: serde_json::Value = serde_json::from_slice(&cli(
        &home,
        &["plugin", "enable", "echo", "--revision", digest],
    ))
    .unwrap();
    assert_eq!(activated["active"], true);
    let backup = scratch.path().join("backup.sqlite");
    cli(&home, &["backup", backup.to_str().unwrap()]);
    let restored = scratch.path().join("restored");
    cli(&restored, &["restore", backup.to_str().unwrap()]);
    assert_eq!(
        activated,
        serde_json::from_slice::<serde_json::Value>(&cli(&restored, &["plugin", "show", "echo"]))
            .unwrap()
    );
    let disabled: serde_json::Value = serde_json::from_slice(&cli(
        &restored,
        &["plugin", "disable", "echo", "--revision", digest],
    ))
    .unwrap();
    assert_eq!(disabled["active"], false);
    let bad = scratch.path().join("tampered");
    fs::create_dir(&bad).unwrap();
    fs::copy(fixture.join("manifest.json"), bad.join("manifest.json")).unwrap();
    fs::write(bad.join("component.wasm"), b"bad").unwrap();
    let rejected = Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(restored)
        .args(["plugin", "install"])
        .arg(bad)
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(2));
}
