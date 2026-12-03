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
fn json_lines_streams_previews_then_the_committed_answer() {
    let temp = tempfile::tempdir().unwrap();
    let (config, worker) = fixture(temp.path(), false, 1);
    let home = temp.path().join("state");
    let out = invoke(
        &home,
        &config,
        &["chat", "--agent", "writer", "--jsonl", "first prompt"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines = std::str::from_utf8(&out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0], json!({"type":"text_delta","text":"answer"}));
    assert_eq!(lines[1]["type"], "final");
    let answer = &lines[1]["answer"];
    assert_eq!(answer["text"], "answer");
    let state = json_output(invoke(
        &home,
        &config,
        &["inspect", answer["run"].as_str().unwrap()],
    ));
    assert_eq!(state["state"], "succeeded");
    assert_eq!(worker.join().unwrap().len(), 1);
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

#[test]
fn forks_at_exact_cursor_without_replaying_or_following_the_source() {
    let tmp = tempfile::tempdir().unwrap();
    let (config, worker) = fixture(tmp.path(), false, 3);
    let home = tmp.path().join("state");
    let cli = |args: &[&str]| invoke(&home, &config, args);
    let first = json_output(cli(&[
        "chat",
        "--agent",
        "writer",
        "--json",
        "initial question",
    ]));
    let run = first["run"].as_str().unwrap();
    let source = first["session"].as_str().unwrap();
    let fork_at = |seq: &str| {
        json_output(cli(&[
            "fork",
            source,
            "--source-run",
            run,
            "--source-seq",
            seq,
        ]))
    };
    let empty = fork_at("0");
    let empty_id = empty["session_id"].as_str().unwrap();
    assert_eq!(json_output(cli(&["sessions", "show", empty_id])), json!([]));
    let sessions = json_output(cli(&["sessions", "list"]));
    assert!(sessions.as_array().unwrap().contains(&json!(empty_id)));
    let boundary = fork_at("2");
    let branch = boundary["session_id"].as_str().unwrap();
    assert_eq!(boundary["source_seq"], "2");
    assert!(boundary["checkpoint"].is_null());
    let before = json_output(cli(&["sessions", "export", branch]));
    assert_eq!(before["lineage"], boundary);
    assert_eq!(before["turns"][0]["user"], "initial question");
    assert!(before["turns"][0]["assistant"].is_null());
    assert_eq!(before["turns"][0]["through_seq"], "2");
    assert_eq!(before["turns"][0]["state"], "queued");
    assert_eq!(
        cli(&["fork", branch, "--source-run", run, "--source-seq", "3"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        cli(&["fork", source, "--source-run", run, "--source-seq", "999"])
            .status
            .code(),
        Some(2)
    );

    json_output(cli(&[
        "chat",
        "--agent",
        "writer",
        "--json",
        "--session",
        source,
        "source-only prompt",
    ]));
    assert_eq!(json_output(cli(&["sessions", "export", branch])), before);
    json_output(cli(&[
        "chat",
        "--agent",
        "writer",
        "--json",
        "--session",
        branch,
        "branch-only prompt",
    ]));
    let calls = worker.join().unwrap();
    assert_eq!(
        calls[2]["messages"],
        json!([
        {"role":"system","content":"Write."},{"role":"user","content":"initial question"},
        {"role":"user","content":"branch-only prompt"}])
    );
    let exported = json_output(cli(&["sessions", "export", branch]));
    assert_eq!(exported["turns"].as_array().unwrap().len(), 2);
    assert_eq!(exported["turns"][0]["source_session"], source);
    assert_eq!(exported["turns"][1]["source_session"], branch);
    assert!(!exported.to_string().contains("source-only prompt"));
    assert!(
        !json_output(cli(&["sessions", "export", source]))
            .to_string()
            .contains("branch-only prompt")
    );
    let db = Connection::open(home.join("tenon.sqlite")).unwrap();
    let claims:i64=db.query_row("SELECT count(*) FROM events WHERE json_extract(envelope,'$.kind')='effect.transition' AND json_extract(envelope,'$.data.to')='dispatching'",[],|r|r.get(0)).unwrap();
    assert_eq!(claims, 3);
}

#[test]
fn fork_captures_only_checkpoints_visible_at_the_cursor() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let mut store = tenon_store::Store::open(home).unwrap();
    let session = "ses_00000000000000000000000001";
    let run = "run_00000000000000000000000001";
    let turn = store
        .put_artifact(
            "application/json",
            &serde_json::to_vec(
                &json!({"version":1,"session":session,"agent":"writer","ordinal":0,"parent":null}),
            )
            .unwrap(),
        )
        .unwrap();
    let input = store
        .put_artifact("application/json", br#""prompt""#)
        .unwrap();
    let at = "2026-12-03T00:00:00Z";
    let records = [
        (
            "run.transition",
            json!({"from":null,"to":"queued","reason":"fixture","pinned_revisions":{"chat_turn":turn.digest}}),
        ),
        (
            "message.finalized",
            json!({"role":"user","message_id":"msg_00000000000000000000000001","session_id":session,"content_ref":input.digest}),
        ),
        (
            "workspace.checkpoint",
            json!({"workspace_id":"ws_00000000000000000000000000","revision":"0".repeat(64),"checkpoint":"1".repeat(64)}),
        ),
        (
            "workspace.checkpoint",
            json!({"workspace_id":"ws_00000000000000000000000000","revision":"0".repeat(64),"checkpoint":"2".repeat(64)}),
        ),
    ];
    for (idx, (kind, data)) in records.into_iter().enumerate() {
        let event=serde_json::from_value(json!({"at":at,"version":1,"run_id":run,"generation":"0","seq":(idx+1).to_string(),"kind":kind,"data":data})).unwrap();
        store.append(&event, Default::default()).unwrap();
    }
    drop(store);
    let fork = |seq: &str| {
        json_output(
            Command::new(env!("CARGO_BIN_EXE_tenon"))
                .arg("--home")
                .arg(home)
                .args(["fork", session, "--source-run", run, "--source-seq", seq])
                .output()
                .unwrap(),
        )
    };
    assert_eq!(fork("2")["checkpoint"], Value::Null);
    assert_eq!(fork("3")["checkpoint"], "1".repeat(64));
    assert_eq!(fork("4")["checkpoint"], "2".repeat(64));
}

#[test]
fn compaction_pins_source_refs_and_preserves_the_exported_transcript() {
    let tmp = tempfile::tempdir().unwrap();
    let (config, worker) = fixture(tmp.path(), false, 2);
    let home = tmp.path().join("state");
    let text = "été ".repeat(490);
    let first = json_output(invoke(
        &home,
        &config,
        &["chat", "--agent", "writer", "--json", &text],
    ));
    let session = first["session"].as_str().unwrap();
    let next = "next ".repeat(220);
    let second = json_output(invoke(
        &home,
        &config,
        &[
            "chat",
            "--agent",
            "writer",
            "--session",
            session,
            "--json",
            &next,
        ],
    ));
    let requests = worker.join().unwrap();
    let messages = requests[1]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["role"], "assistant");
    let summary: Value = serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(summary["covered_turns"], 1);
    assert_eq!(summary["last_assistant_excerpt"], "answer");
    assert_eq!(messages[2]["content"], next);
    let replay = invoke(
        &home,
        &config,
        &["replay", second["run"].as_str().unwrap(), "--after", "0"],
    );
    assert!(replay.status.success());
    let first_event: Value =
        serde_json::from_slice(replay.stdout.split(|b| *b == b'\n').next().unwrap()).unwrap();
    let summary_ref = first_event["data"]["pinned_revisions"]["context_summary"]
        .as_str()
        .unwrap();
    let record: Value =
        serde_json::from_slice(&fs::read(home.join("artifacts").join(summary_ref)).unwrap())
            .unwrap();
    assert_eq!(record["sources"][0]["run"], first["run"]);
    assert_eq!(record["summary"], summary);
    let export = json_output(invoke(&home, &config, &["sessions", "export", session]));
    assert_eq!(export["turns"][0]["user"], text);
    assert_eq!(export["turns"][1]["user"], next);
}

#[test]
fn worker_executes_pending_text_in_session_admission_order() {
    let temp = tempfile::tempdir().unwrap();
    let (config, provider) = fixture(temp.path(), false, 2);
    let home = temp.path().join("state");
    let project = temp.path().join("project");
    fs::create_dir(&project).unwrap();
    let ws = tenon_store::Store::open(&home)
        .unwrap()
        .register_workspace(&project, "operator")
        .unwrap()
        .id;
    let session = json_output(invoke(
        &home,
        &config,
        &["sessions", "create", "--workspace", ws.as_str()],
    ));
    let sid = session["id"].as_str().unwrap();
    let a = json_output(invoke(
        &home,
        &config,
        &[
            "run",
            "--session",
            sid,
            "--agent",
            "writer",
            "first managed prompt",
        ],
    ));
    let b = json_output(invoke(
        &home,
        &config,
        &[
            "run",
            "--session",
            sid,
            "--agent",
            "writer",
            "second managed prompt",
        ],
    ));
    assert!(
        json_output(invoke(
            &home,
            &config,
            &["work", "--run", b["id"].as_str().unwrap()]
        ))
        .is_null()
    );
    for pending in [&a, &b] {
        let outcome = json_output(invoke(&home, &config, &["work"]));
        assert_eq!(outcome["id"], pending["id"]);
        assert_eq!(outcome["state"], "succeeded");
        assert_eq!(outcome["generation"], "1");
    }
    let sent = provider.join().unwrap();
    assert_eq!(sent[1]["messages"][1]["content"], "first managed prompt");
    assert_eq!(sent[1]["messages"][2]["content"], "answer");
    let transcript = json_output(invoke(&home, &config, &["sessions", "show", sid]));
    assert_eq!(transcript.as_array().unwrap().len(), 2);
    assert_eq!(transcript[1]["run"], b["id"]);
    assert!(json_output(invoke(&home, &config, &["work"])).is_null());
}

#[test]
fn explicit_adjudication_preserves_receipt_and_never_reissues_the_effect() {
    let tmp = tempfile::tempdir().unwrap();
    let (config, server) = fixture(tmp.path(), true, 1);
    let home = tmp.path().join("state");
    assert_eq!(
        invoke(
            &home,
            &config,
            &["chat", "--agent", "writer", "--json", "call one"]
        )
        .status
        .code(),
        Some(5)
    );
    server.join().unwrap();
    let sessions = json_output(invoke(&home, &config, &["sessions", "list"]));
    let history = json_output(invoke(
        &home,
        &config,
        &["sessions", "show", sessions[0].as_str().unwrap()],
    ));
    let run = history[0]["run"].as_str().unwrap();
    let replay = || {
        let out = invoke(&home, &config, &["replay", run, "--after", "0"]);
        assert!(out.status.success());
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let events = replay();
    let unknown = events
        .iter()
        .find(|e| e["kind"] == "effect.transition" && e["data"]["to"] == "unknown")
        .unwrap();
    let seq = events.last().unwrap()["seq"].as_str().unwrap();
    let file = tmp.path().join("proof.json");
    fs::write(&file,br#"{"observation":"Fixture operator observed the failed turn","quiescence":"The fixture server exited and the connection was closed","risk_attribution":"Local operator reviewed the final status"}"#).unwrap();
    let apply = |seq: &str, key: &str| {
        invoke(
            &home,
            &config,
            &[
                "reconcile",
                run,
                "--effect",
                unknown["effect_id"].as_str().unwrap(),
                "--seal",
                unknown["data"]["seal"].as_str().unwrap(),
                "--expected-seq",
                seq,
                "--disposition",
                "failed",
                "--evidence",
                file.to_str().unwrap(),
                "--idempotency-key",
                key,
            ],
        )
    };
    let key = "9d49f537-8b22-44b1-af0c-c3dd3efaee29";
    assert!(!apply("1", key).status.success());
    let first = json_output(apply(seq, key));
    assert_eq!(first["state"], "interrupted");
    assert_eq!(json_output(apply(seq, key)), first);
    let final_events = replay();
    assert_eq!(final_events.len(), events.len() + 2);
    let receipt = final_events[events.len()]["data"]["receipt_ref"]
        .as_str()
        .unwrap();
    let record: Value =
        serde_json::from_slice(&fs::read(home.join("artifacts").join(receipt)).unwrap()).unwrap();
    assert_eq!(record["seal"], unknown["data"]["seal"]);
    assert_eq!(record["kind"], "operator_adjudication");
    assert_ne!(record["actor"], Value::Null);
    assert!(
        home.join("artifacts")
            .join(record["evidence_ref"].as_str().unwrap())
            .is_file()
    );
}
