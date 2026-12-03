use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};
use tenon_store::Store;

#[test]
fn scope_limited_stdio_and_cli_operate_on_the_same_pending_run() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("state");
    let root = dir.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let ws = Store::open(&home)
        .unwrap()
        .register_workspace(&root, "workspace")
        .unwrap()
        .id;
    let cfg = dir.path().join("agent.toml");
    fs::write(
        &cfg,
        r#"version=1
[models.test]
kind="mlx"
model="fixture"
endpoint="http://127.0.0.1:1/v1"
[agents.writer]
model="test"
instructions="Write."
[agents.writer.limits]
wall_seconds=10
max_tokens=4096
max_turns=1
"#,
    )
    .unwrap();
    let cmd = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tenon"));
        command.arg("--home").arg(&home).arg("--config").arg(&cfg);
        command
    };
    let call = |args: &[&str]| {
        let out = cmd().args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let session = call(&["sessions", "create", "--workspace", ws.as_str()]);
    let sid = session["id"].as_str().unwrap();
    assert_eq!(call(&["sessions", "show", sid]), json!([]));
    let run = call(&["run", "--session", sid, "--agent", "writer", "take notes"]);
    let id = run["id"].as_str().unwrap();
    assert_eq!(run["state"], "queued");
    let mut child = cmd()
        .args([
            "mcp",
            "serve",
            "--tools",
            "status,cancel",
            "--workspace",
            ws.as_str(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let req = |id: u8, method: &str, params: Value| json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    for msg in [
        req(
            1,
            "initialize",
            json!({"protocolVersion":tenon_mcp::VERSION,"capabilities":{},"clientInfo":{"name":"cli-fixture","version":"1"}}),
        ),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        req(2, "tools/list", json!({})),
        req(
            3,
            "tools/call",
            json!({"name":"tenon.run.status","arguments":{"run_id":id}}),
        ),
        req(
            4,
            "tools/call",
            json!({"name":"tenon.run.cancel","arguments":{"run_id":id,"expected_seq":"1","idempotency_key":"2842316c906f3daa76cf003ae31ee68a"}}),
        ),
        req(
            5,
            "tools/call",
            json!({"name":"tenon.run.start","arguments":{}}),
        ),
    ] {
        writeln!(input, "{msg}").unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 5);
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 2);
    assert_eq!(replies[2]["result"]["structuredContent"], run);
    let cancelled = &replies[3]["result"]["structuredContent"];
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(replies[4]["error"]["code"], -32602);
    assert_eq!(call(&["cancel", id]), *cancelled);
    assert_eq!(
        cmd().args(["resume", id]).output().unwrap().status.code(),
        Some(4)
    );
}
