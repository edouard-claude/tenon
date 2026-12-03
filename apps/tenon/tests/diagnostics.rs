use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    process::Command,
    thread,
};

#[test]
fn doctor_is_offline_and_model_probe_uses_only_the_configured_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = tmp.path().join("config.toml");
    fs::write(
        &config,
        include_str!("../../../specification/examples/tenon.toml")
            .replace("127.0.0.1:8080", &server.local_addr().unwrap().to_string()),
    )
    .unwrap();
    let call = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tenon"))
            .arg("--home")
            .arg(tmp.path())
            .arg("--config")
            .arg(&config)
            .args(args)
            .env_remove("TENON_SECRET_OPENROUTER_KEY")
            .output()
            .unwrap()
    };
    let doctor = call(&["doctor"]);
    assert!(doctor.status.success());
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(report["journal"], "verified");
    assert!(
        report["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "remote" && m["status"] == "unavailable")
    );
    let worker = thread::spawn(move || {
        for id in ["configured-local-model", "different"] {
            let (mut socket, _) = server.accept().unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            assert!(first.starts_with("GET /v1/models "));
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                assert!(!line.to_ascii_lowercase().starts_with("authorization:"));
            }
            let bytes = serde_json::json!({"data":[{"id":id,"supported_parameters":["tools"]}]})
                .to_string();
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bytes}",bytes.len()).unwrap();
        }
    });
    let probe = call(&["models", "probe", "local"]);
    assert!(
        probe.status.success(),
        "{}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let result: Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(result["tools_declared_by_provider"], true);
    assert_eq!(result["tools_configured"], false);
    assert_eq!(call(&["models", "probe", "local"]).status.code(), Some(4));
    worker.join().unwrap();
    assert_eq!(call(&["models", "probe", "remote"]).status.code(), Some(3));
}

#[test]
fn ambient_openrouter_key_is_only_used_for_the_explicit_official_profile() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("models.toml");
    let template = include_str!("../../../specification/examples/tenon.toml")
        .replace("openrouter_key", "openrouter_api_key");
    for (base, expected) in [
        ("https://openrouter.ai/api/v1", "configured"),
        ("https://other.invalid/v1", "unavailable"),
    ] {
        fs::write(
            &config,
            template.replace("https://openrouter.ai/api/v1", base),
        )
        .unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_tenon"))
            .arg("--home")
            .arg(dir.path())
            .arg("--config")
            .arg(&config)
            .arg("doctor")
            .env("OPENROUTER_API_KEY", "synthetic-unit-key")
            .env_remove("TENON_SECRET_OPENROUTER_API_KEY")
            .output()
            .unwrap();
        assert!(result.status.success());
        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(
            report["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == "remote")
                .unwrap()["status"],
            expected
        );
        assert!(
            !String::from_utf8(result.stdout)
                .unwrap()
                .contains("synthetic-unit-key")
        );
    }
}
