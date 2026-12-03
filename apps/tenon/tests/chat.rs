use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::Duration,
};

fn invoke(home: &Path, config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(home)
        .arg("--config")
        .arg(config)
        .args(args)
        .output()
        .unwrap()
}
fn json_output(result: Output) -> Value {
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

fn fixture(tmp: &Path, truncated: bool, count: usize) -> (PathBuf, thread::JoinHandle<Vec<Value>>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = tmp.join("tenon.toml");
    fs::write(
        &config,
        format!(
            r#"version=1
[models.test]
kind="mlx"
model="fixture"
endpoint="http://{}/v1"
[agents.writer]
model="test"
instructions="Write."
[agents.writer.limits]
wall_seconds=10
max_tokens=4096
max_turns=1
"#,
            server.local_addr().unwrap()
        ),
    )
    .unwrap();
    let db = tmp.join("state/tenon.sqlite");
    let worker = thread::spawn(move || {
        let mut requests = Vec::new();
        for _ in 0..count {
            let (mut socket, _) = server.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut stream = BufReader::new(&mut socket);
            let mut length = None;
            loop {
                let mut line = String::new();
                assert!(stream.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(n.trim().parse::<usize>().unwrap());
                }
                assert!(!line.to_ascii_lowercase().starts_with("authorization:"));
            }
            let mut body = vec![0; length.unwrap()];
            stream.read_exact(&mut body).unwrap();
            requests.push(serde_json::from_slice(&body).unwrap());
            let snapshot =
                Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let claimed:i64=snapshot.query_row("SELECT count(*) FROM views WHERE collection='effect' AND json_extract(value,'$.to')='dispatching'",[],|r|r.get(0)).unwrap();
            assert_eq!(claimed, 1);
            let seal:String=snapshot.query_row("SELECT json_extract(value,'$.seal') FROM views WHERE collection='effect' AND json_extract(value,'$.to')='dispatching'",[],|r|r.get(0)).unwrap();
            let bytes = fs::read(db.parent().unwrap().join("artifacts").join(seal)).unwrap();
            let proposal: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(proposal["operation"], "inference.request");
            let mut response = format!(
                "data: {}\n\n",
                json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"answer"},"finish_reason":"stop"}]})
            );
            if !truncated {
                response.push_str("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":1,\"total_tokens\":8}}\n\ndata: [DONE]\n\n");
            }
            write!(socket,"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: text/event-stream\r\n\r\n{}",response.len(),response).unwrap();
        }
        requests
    });
    (config, worker)
}

#[test]
fn chat_records_one_claim_and_continues_from_durable_session_history() {
    let temp = tempfile::tempdir().unwrap();
    let (config, worker) = fixture(temp.path(), false, 2);
    let home = temp.path().join("state");
    let first = json_output(invoke(
        &home,
        &config,
        &["chat", "--agent", "writer", "--json", "first prompt"],
    ));
    assert_eq!(first["text"], "answer");
    assert_eq!(first["usage"]["total_tokens"], "8");
    let session = first["session"].as_str().unwrap();
    let second = json_output(invoke(
        &home,
        &config,
        &[
            "chat",
            "--agent",
            "writer",
            "--json",
            "--session",
            session,
            "next prompt",
        ],
    ));
    assert_ne!(first["run"], second["run"]);
    assert_eq!(second["session"], session);
    let requests = worker.join().unwrap();
    assert_eq!(requests[1]["model"], "fixture");
    assert!(requests[1].get("tools").is_none());
    assert_eq!(
        requests[1]["messages"],
        json!([{"role":"system","content":"Write."},{"role":"user","content":"first prompt"},{"role":"assistant","content":"answer"},{"role":"user","content":"next prompt"}])
    );
    let list = json_output(invoke(&home, &config, &["sessions", "list"]));
    assert_eq!(list, json!([session]));
    let turns = json_output(invoke(&home, &config, &["sessions", "show", session]));
    assert_eq!(turns[0]["state"], "succeeded");
    assert_eq!(turns[1]["assistant"], "answer");
    let run = json_output(invoke(
        &home,
        &config,
        &["inspect", second["run"].as_str().unwrap()],
    ));
    assert_eq!(run["state"], "succeeded");
}

#[test]
fn truncated_stream_quarantines_and_another_turn_cannot_retry_it() {
    let temp = tempfile::tempdir().unwrap();
    let (config, worker) = fixture(temp.path(), true, 1);
    let home = temp.path().join("state");
    let result = invoke(
        &home,
        &config,
        &["chat", "--agent", "writer", "--json", "input"],
    );
    assert_eq!(
        result.status.code(),
        Some(5),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    worker.join().unwrap();
    let list = json_output(invoke(&home, &config, &["sessions", "list"]));
    let session = list[0].as_str().unwrap();
    let turns = json_output(invoke(&home, &config, &["sessions", "show", session]));
    assert_eq!(turns[0]["state"], "blocked_unknown");
    assert!(turns[0]["assistant"].is_null());
    let retry = invoke(
        &home,
        &config,
        &["chat", "--agent", "writer", "--session", session, "retry"],
    );
    assert_eq!(retry.status.code(), Some(5));
    let turns = json_output(invoke(&home, &config, &["sessions", "show", session]));
    assert_eq!(turns.as_array().unwrap().len(), 1);
}

#[test]
fn missing_remote_credential_denies_the_turn_before_admission() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config.toml");
    let mut text = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../specification/examples/tenon.toml"
    ))
    .unwrap();
    text = text
        .replace("model = \"local\"", "model = \"remote\"")
        .replace("openrouter_key", "tenon_chat_test_missing");
    fs::write(&config, text).unwrap();
    let home = temp.path().join("home");
    let result = Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(&home)
        .arg("--config")
        .arg(&config)
        .args(["chat", "--agent", "reviewer", "test"])
        .env_remove("TENON_SECRET_TENON_CHAT_TEST_MISSING")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(3));
    assert_eq!(
        json_output(invoke(&home, &config, &["sessions", "list"])),
        json!([])
    );
}
