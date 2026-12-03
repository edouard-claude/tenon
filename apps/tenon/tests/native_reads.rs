use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tenon_runtime::{
    config::ConfigRevision,
    runs::{Authority, RunService, StartRun, StartSession, request_key},
    worker::run_one,
};
use tenon_store::Store;

fn cli(home: &Path, config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(home)
        .arg("--config")
        .arg(config)
        .args(args)
        .output()
        .unwrap()
}
fn read_request(mut socket: &TcpStream) -> Value {
    let mut reader = BufReader::new(&mut socket);
    let mut len = None;
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
            len = Some(size.trim().parse::<usize>().unwrap());
        }
    }
    let mut bytes = vec![0; len.unwrap()];
    reader.read_exact(&mut bytes).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}
fn accept(listener: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match listener.accept() {
            Ok((socket, _)) => {
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                return socket;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => panic!("expected a provider request: {e}"),
        }
    }
}
fn respond(mut socket: TcpStream, delta: Value, reason: &str) {
    let body = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]})
    );
    write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
}
fn call(path: &str) -> Value {
    json!({"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"workspace_read","arguments":json!({"path":path,"max_bytes":64}).to_string()}}]})
}
struct Fixture {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
    root: PathBuf,
    ws: tenon_core::WorkspaceId,
    listener: TcpListener,
}
impl Fixture {
    fn new(turns: u32, effects: u32) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("state");
        let root = tmp.path().join("files");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("readme"), "fixture text").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let config = tmp.path().join("tenon.toml");
        fs::write(
            &config,
            format!(
                r#"version=1
[models.fixture]
kind="mlx"
endpoint="http://{}/v1"
model="fixture"
tools=true
[agents.reader]
model="fixture"
instructions="Use the supplied tool."
tools=["workspace_read"]
capabilities=["workspace_read","inference_request"]
[agents.reader.limits]
max_tokens=8192
max_turns={turns}
max_effects={effects}
wall_seconds=10
"#,
                listener.local_addr().unwrap()
            ),
        )
        .unwrap();
        let registration = cli(
            &home,
            &config,
            &[
                "workspace",
                "register",
                root.to_str().unwrap(),
                "--label",
                "sample",
            ],
        );
        assert!(
            registration.status.success(),
            "{}",
            String::from_utf8_lossy(&registration.stderr)
        );
        let ws = serde_json::from_slice::<Value>(&registration.stdout).unwrap()["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        Self {
            _tmp: tmp,
            home,
            config,
            root,
            ws,
            listener,
        }
    }
    fn chat(&self) -> Output {
        cli(
            &self.home,
            &self.config,
            &[
                "chat",
                "--agent",
                "reader",
                "--workspace",
                self.ws.as_str(),
                "--json",
                "read the file",
            ],
        )
    }
    fn serve(
        &self,
        path: &str,
        next: bool,
        on_request: impl FnOnce() + Send + 'static,
    ) -> std::thread::JoinHandle<Option<Value>> {
        let listener = self.listener.try_clone().unwrap();
        let path = path.to_owned();
        std::thread::spawn(move || {
            let first = accept(&listener);
            let request = read_request(&first);
            assert_eq!(request["tools"][0]["function"]["name"], "workspace_read");
            on_request();
            respond(first, call(&path), "tool_calls");
            if !next {
                return None;
            }
            let second = accept(&listener);
            let request = read_request(&second);
            respond(
                second,
                json!({"role":"assistant","content":"finished"}),
                "stop",
            );
            Some(request)
        })
    }
    fn artifact(&self, digest: &str) -> Value {
        serde_json::from_slice(&fs::read(self.home.join("artifacts").join(digest)).unwrap())
            .unwrap()
    }
}
#[test]
fn cli_reads_through_its_seal_and_binds_provider_calls_to_persistent_results() {
    let f = Fixture::new(2, 3);
    let thread = f.serve("readme", true, || {});
    let reply = f.chat();
    assert!(
        reply.status.success(),
        "{}",
        String::from_utf8_lossy(&reply.stderr)
    );
    let answer: Value = serde_json::from_slice(&reply.stdout).unwrap();
    assert_eq!(answer["text"], "finished");
    let request = thread.join().unwrap().unwrap();
    let messages = request["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    assert_eq!(last["role"], "tool");
    assert_eq!(last["tool_call_id"], "call_1");
    assert_eq!(
        messages[messages.len() - 2]["tool_calls"][0]["id"],
        last["tool_call_id"]
    );
    assert_eq!(
        serde_json::from_str::<Value>(last["content"].as_str().unwrap()).unwrap()["content"],
        "fixture text"
    );
    let run = answer["run"].as_str().unwrap().parse().unwrap();
    let db = Store::open(&f.home).unwrap();
    let events = db.events_after(&run, Default::default(), 128).unwrap();
    let terminals: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "effect.transition" && e.data["to"] == "succeeded")
        .collect();
    assert_eq!(terminals.len(), 3);
    let read = &terminals[1];
    let seal = f.artifact(read.data["seal"].as_str().unwrap());
    let receipt = f.artifact(read.data["receipt_ref"].as_str().unwrap());
    assert_eq!(seal["operation"], "workspace.read");
    assert_eq!(seal["workspace_id"], f.ws.as_str());
    assert_eq!(seal["args"]["max_bytes"], 64);
    assert_eq!(receipt["tool_call_id"], "call_1");
    assert_eq!(
        receipt["provider_receipt_ref"],
        terminals[0].data["receipt_ref"]
    );
    let provenance = events
        .iter()
        .find(|e| e.kind == "message.finalized" && e.data["role"] == "tool")
        .unwrap();
    assert_eq!(provenance.effect_id, read.effect_id);
    assert_eq!(provenance.data["content_ref"], receipt["result_ref"]);
    let follow = f.artifact(terminals[2].data["seal"].as_str().unwrap());
    assert_eq!(
        f.artifact(follow["args"]["context_ref"].as_str().unwrap()),
        request["messages"]
    );
    assert_ne!(terminals[0].effect_id, terminals[2].effect_id);
}

#[tokio::test]
async fn worker_uses_confined_reader_and_keeps_untrusted_symlinks_out_of_provider_context() {
    let f = Fixture::new(2, 3);
    let outside = f._tmp.path().join("outside");
    fs::write(&outside, "OFF_LIMITS").unwrap();
    std::os::unix::fs::symlink(outside, f.root.join("link")).unwrap();
    let thread = f.serve("link", true, || {});
    let mut store = Store::open(&f.home).unwrap();
    let auth = Authority::local(&store).unwrap();
    let config = ConfigRevision::load(&f.config).unwrap();
    let mut svc = RunService::new(&mut store, &auth, Some(&config));
    let session = svc
        .start_session(
            StartSession {
                workspace_id: f.ws.clone(),
                title: None,
            },
            &request_key(),
        )
        .unwrap();
    let run = svc
        .start_run(
            StartRun {
                session_id: session.id,
                agent: "reader".into(),
                input: "read link".into(),
                contract_revision: None,
            },
            &request_key(),
        )
        .unwrap();
    let store = Arc::new(Mutex::new(store));
    let done = run_one(store.clone(), f.config.clone(), Some(run.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.state, tenon_protocol::RunState::Succeeded);
    let request = thread.join().unwrap().unwrap();
    assert!(!request.to_string().contains("OFF_LIMITS"));
    let msg = request["messages"].as_array().unwrap().last().unwrap();
    assert!(
        msg["content"]
            .as_str()
            .unwrap()
            .contains("file_unavailable_or_over_limit")
    );
    let events = store
        .lock()
        .unwrap()
        .events_after(&done.id, Default::default(), 128)
        .unwrap();
    assert!(events.iter().any(|e| e.kind == "effect.transition"
        && e.data["to"] == "failed"
        && e.data["reason"] == "workspace_read_result"));
}
#[test]
fn no_unbound_read_and_budget_or_revocation_stops_before_filesystem_claim() {
    for (turns, effects, revoke) in [(1, 3, false), (2, 2, false), (2, 3, true)] {
        let f = Fixture::new(turns, effects);
        assert!(
            !cli(
                &f.home,
                &f.config,
                &["chat", "--agent", "reader", "--json", "unbound"]
            )
            .status
            .success()
        );
        let path = f.config.clone();
        let thread = f.serve("readme", false, move || {
            if revoke {
                fs::write(
                    &path,
                    fs::read_to_string(&path).unwrap().replace(
                        "capabilities=[\"workspace_read\",\"inference_request\"]",
                        "capabilities=[]",
                    ),
                )
                .unwrap();
            }
        });
        let reply = f.chat();
        assert!(!reply.status.success());
        thread.join().unwrap();
        let db = rusqlite::Connection::open(f.home.join("tenon.sqlite")).unwrap();
        let claimed:i64=db.query_row("SELECT count(*) FROM events WHERE json_extract(envelope,'$.kind')='effect.transition' AND json_extract(envelope,'$.data.to')='dispatching'",[],|r|r.get(0)).unwrap();
        assert_eq!(claimed, 1, "{}", String::from_utf8_lossy(&reply.stderr));
        assert!(f.listener.accept().is_err());
    }
}

#[test]
fn missing_read_receipt_quarantines_the_effect_without_sending_file_content() {
    let f = Fixture::new(2, 3);
    let db = rusqlite::Connection::open(f.home.join("tenon.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER lose_read_receipt BEFORE INSERT ON events WHEN
        json_extract(NEW.envelope,'$.data.reason')='workspace_read_result' BEGIN SELECT RAISE(ABORT,'test read receipt failure'); END;").unwrap();
    let thread = f.serve("readme", false, || {});
    let reply = f.chat();
    thread.join().unwrap();
    assert_eq!(
        reply.status.code(),
        Some(5),
        "{}",
        String::from_utf8_lossy(&reply.stderr)
    );
    let state: String = db
        .query_row(
            "SELECT json_extract(value,'$.state') FROM views WHERE collection='run' AND key=run_id",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "blocked_unknown");
    let claims:i64=db.query_row("SELECT count(*) FROM events WHERE json_extract(envelope,'$.kind')='effect.transition' AND json_extract(envelope,'$.data.to')='dispatching'",[],|row|row.get(0)).unwrap();
    assert_eq!(claims, 2);
    assert!(f.listener.accept().is_err());
}

#[test]
fn bound_workspace_read_requires_both_named_capabilities_and_enabled_model() {
    for (find, replacement) in [
        ("tools=true", "tools=false"),
        (
            "capabilities=[\"workspace_read\",\"inference_request\"]",
            "capabilities=[\"inference_request\"]",
        ),
        (
            "capabilities=[\"workspace_read\",\"inference_request\"]",
            "capabilities=[\"workspace_read\"]",
        ),
    ] {
        let f = Fixture::new(2, 3);
        let profile = fs::read_to_string(&f.config).unwrap();
        fs::write(&f.config, profile.replace(find, replacement)).unwrap();
        let reply = f.chat();
        assert_eq!(
            reply.status.code(),
            Some(3),
            "{}",
            String::from_utf8_lossy(&reply.stderr)
        );
        assert!(f.listener.accept().is_err());
    }
}
