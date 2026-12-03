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

const WRITE_CONTENT: &str = "operator-reviewed replacement";
type ReviewFixture = (
    Fixture,
    tokio::runtime::Runtime,
    Store,
    tenon_runtime::runs::RunView,
    Value,
);

fn write_proposal() -> ReviewFixture {
    use sha2::{Digest, Sha256};
    let f = Fixture::new(2, 3);
    let before = format!("{:x}", Sha256::digest(b"fixture text"));
    let args = json!({"path":"readme","content":WRITE_CONTENT,"expected_digest":before});
    let fixture = proposal(f, "workspace_write", "workspace_write", args);
    assert_eq!(fixture.4["input"]["content"], WRITE_CONTENT);
    assert_eq!(fixture.4["input"]["path"], "readme");
    fixture
}

fn proposal(f: Fixture, alias: &'static str, capability: &str, args: Value) -> ReviewFixture {
    use tenon_protocol::RunState;
    use tenon_runtime::plugin_tools;
    let config = fs::read_to_string(&f.config)
        .unwrap()
        .replace(r#"tools=["workspace_read"]"#, &format!("tools=[{alias:?}]"))
        .replace(
            r#"capabilities=["workspace_read""#,
            &format!("capabilities=[{capability:?}"),
        )
        .replace("wall_seconds=10", "wall_seconds=120")
        .replace("max_tokens=8192", "max_tokens=65536");
    fs::write(&f.config, config).unwrap();
    let listener = f.listener.try_clone().unwrap();
    let provider = std::thread::spawn(move || {
        let socket = accept(&listener);
        let req = read_request(&socket);
        assert_eq!(req["tools"].as_array().unwrap().len(), 1);
        assert_eq!(req["tools"][0]["function"]["name"], alias);
        let response = json!({"role":"assistant","tool_calls":[{"index":0,"id":"write_1","type":"function","function":{"name":alias,"arguments":args.to_string()}}]});
        respond(socket, response, "tool_calls");
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut db = Store::open(&f.home).unwrap();
    let auth = Authority::local(&db).unwrap();
    let cfg = ConfigRevision::load(&f.config).unwrap();
    let mut svc = RunService::new(&mut db, &auth, Some(&cfg));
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
                input: "update the file".into(),
                contract_revision: None,
            },
            &request_key(),
        )
        .unwrap();
    let shared = Arc::new(Mutex::new(db));
    let view = runtime
        .block_on(run_one(
            shared.clone(),
            f.config.clone(),
            Some(run.id.clone()),
        ))
        .unwrap()
        .unwrap();
    provider.join().unwrap();
    assert_eq!(view.state, RunState::AwaitingApproval);
    assert_eq!(
        fs::read_to_string(f.root.join("readme")).unwrap(),
        "fixture text"
    );
    drop(shared);
    let mut db = Store::open(&f.home).unwrap();
    db.recover_now().unwrap();
    let pending = plugin_tools::pending_approval(&mut db, &run.id)
        .unwrap()
        .unwrap();
    (f, runtime, db, run, pending)
}
#[test]
fn native_write_waits_for_exact_owner_grant_and_resumes_after_restart() {
    use sha2::{Digest, Sha256};
    use tenon_protocol::RunState;
    use tenon_runtime::plugin_tools::{self, ApproveRequest};
    let (f, runtime, mut db, run, pending) = write_proposal();
    let content = WRITE_CONTENT;
    let make = |seal: Value| {
        serde_json::from_value::<ApproveRequest>(json!({"approval_id":pending["approval_id"],"expected_seq":pending["expected_seq"],"seal":seal,"decision":"grant"})).unwrap()
    };
    assert!(
        plugin_tools::decide_run(
            &mut db,
            &run.id,
            &make(json!("0".repeat(64))),
            &request_key()
        )
        .is_err()
    );
    let grant = make(pending["seal"].clone());
    let key = request_key();
    plugin_tools::decide_run(&mut db, &run.id, &grant, &key).unwrap();
    assert_eq!(
        fs::read_to_string(f.root.join("readme")).unwrap(),
        "fixture text"
    );
    drop(db);
    let mut db = Store::open(&f.home).unwrap();
    db.recover_now().unwrap();
    let listener = f.listener.try_clone().unwrap();
    let provider = std::thread::spawn(move || {
        let socket = accept(&listener);
        let req = read_request(&socket);
        let result = req["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(result["role"], "tool");
        assert_eq!(result["tool_call_id"], "write_1");
        let data: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            data["sha256"],
            format!("{:x}", Sha256::digest(content.as_bytes()))
        );
        respond(
            socket,
            json!({"role":"assistant","content":"written"}),
            "stop",
        );
    });
    let shared = Arc::new(Mutex::new(db));
    let view = runtime
        .block_on(run_one(
            shared.clone(),
            f.config.clone(),
            Some(run.id.clone()),
        ))
        .unwrap()
        .unwrap();
    provider.join().unwrap();
    assert_eq!(view.state, RunState::Succeeded);
    assert_eq!(fs::read_to_string(f.root.join("readme")).unwrap(), content);
    fs::write(f.root.join("readme"), "subsequent operator edit").unwrap();
    drop(shared);
    let mut db = Store::open(&f.home).unwrap();
    db.recover_now().unwrap();
    plugin_tools::decide_run(&mut db, &run.id, &grant, &key).unwrap();
    let events = db.events_after(&run.id, Default::default(), 128).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.data.get("reason") == Some(&json!("native_write_dispatch")))
            .count(),
        1
    );
    let completed = events
        .iter()
        .find(|e| e.data.get("reason") == Some(&json!("native_write_result")))
        .unwrap();
    let receipt: Value = serde_json::from_slice(
        &db.read_artifact(completed.data["receipt_ref"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["seal"], grant.seal);
    assert_eq!(receipt["disposition"], "succeeded");
    assert!(
        runtime
            .block_on(run_one(
                Arc::new(Mutex::new(db)),
                f.config.clone(),
                Some(run.id)
            ))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fs::read_to_string(f.root.join("readme")).unwrap(),
        "subsequent operator edit"
    );
}

#[test]
fn denied_changed_and_ambiguous_writes_never_overwrite_files() {
    use tenon_protocol::RunState;
    use tenon_runtime::plugin_tools::{self, ApproveRequest};
    for case in ["deny", "changed", "dispatch_lost", "expired"] {
        let (f, runtime, mut db, run, pending) = write_proposal();
        let decision:ApproveRequest=serde_json::from_value(json!({"approval_id":pending["approval_id"],"expected_seq":pending["expected_seq"],"seal":pending["seal"],"decision":if case=="deny"{"deny"}else{"grant"}})).unwrap();
        if case == "expired" {
            db.recover("2099-01-01T00:00:00.000Z").unwrap();
            assert_eq!(
                db.run_projection(&run.id).unwrap().state,
                Some(RunState::Failed)
            );
            assert!(plugin_tools::decide_run(&mut db, &run.id, &decision, &request_key()).is_err());
            assert_eq!(
                fs::read_to_string(f.root.join("readme")).unwrap(),
                "fixture text"
            );
            continue;
        }
        let view = plugin_tools::decide_run(&mut db, &run.id, &decision, &request_key()).unwrap();
        match case {
            "deny" => assert_eq!(view.state, RunState::Failed),
            "changed" => fs::write(f.root.join("readme"), "operator edit").unwrap(),
            _ => {
                let mut event = db.events_after(&run.id, view.last_seq, 1).unwrap();
                assert!(event.is_empty());
                let mut last = db
                    .events_after(&run.id, Default::default(), 128)
                    .unwrap()
                    .pop()
                    .unwrap();
                for (from, to) in [
                    ("authorized", "intent_recorded"),
                    ("intent_recorded", "dispatching"),
                ] {
                    last.seq = last.seq.next().unwrap();
                    last.projection_delta_ref = None;
                    last.data.insert("from".into(), json!(from));
                    last.data.insert("to".into(), json!(to));
                    last.data
                        .insert("reason".into(), json!("native_write_dispatch"));
                    event.push(last.clone());
                }
                db.append_run_batch(&event, view.generation).unwrap();
                drop(db);
                db = Store::open(&f.home).unwrap();
                db.recover_now().unwrap();
                assert_eq!(
                    db.run_projection(&run.id).unwrap().state,
                    Some(RunState::BlockedUnknown)
                );
                let events = db.events_after(&run.id, view.last_seq, 16).unwrap();
                let lost = events
                    .iter()
                    .find(|e| e.data.get("to") == Some(&json!("unknown")))
                    .unwrap();
                let receipt: Value = serde_json::from_slice(
                    &db.read_artifact(lost.data["receipt_ref"].as_str().unwrap())
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(receipt["seal"], decision.seal);
                assert_eq!(receipt["disposition"], "unknown");
            }
        }
        let db = Arc::new(Mutex::new(db));
        let outcome = runtime
            .block_on(run_one(db.clone(), f.config.clone(), Some(run.id.clone())))
            .unwrap();
        if case == "changed" {
            assert_eq!(outcome.unwrap().state, RunState::Failed);
        } else {
            assert!(outcome.is_none());
        }
        assert_eq!(
            fs::read_to_string(f.root.join("readme")).unwrap(),
            if case == "changed" {
                "operator edit"
            } else {
                "fixture text"
            }
        );
        assert!(f.listener.accept().is_err());
    }
}

fn installed(f: &Fixture, args: &[&str]) -> Value {
    let result = cli(&f.home, &f.config, args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn installed_plugin_and_mcp_use_one_reviewed_dispatch_and_resume_from_the_receipt() {
    use tenon_protocol::RunState;
    use tenon_runtime::plugin_tools;
    for case in [
        "plugin",
        "mcp",
        "stale_grant",
        "revoked_plugin",
        "revoked_mcp",
        "denied",
    ] {
        let f = Fixture::new(2, 3);
        let mcp = case.contains("mcp");
        let (alias, cap, args, epoch) = if mcp {
            let remote = f._tmp.path().join("peer");
            let mut peer = Store::open(&remote).unwrap();
            let ws = peer.register_workspace(&f.root, "fixture").unwrap().id;
            let auth = Authority::local(&peer).unwrap();
            let cfg = ConfigRevision::load(&f.config).unwrap();
            let mut svc = RunService::new(&mut peer, &auth, Some(&cfg));
            let ses = svc
                .start_session(
                    StartSession {
                        workspace_id: ws,
                        title: None,
                    },
                    &request_key(),
                )
                .unwrap();
            let observed = svc
                .start_run(
                    StartRun {
                        session_id: ses.id,
                        agent: "reader".into(),
                        input: "observe".into(),
                        contract_revision: None,
                    },
                    &request_key(),
                )
                .unwrap();
            drop(peer);
            let definition = f._tmp.path().join("peer.json");
            fs::write(&definition,serde_json::to_vec(&json!({"transport":"stdio","command":env!("CARGO_BIN_EXE_tenon"),"args":["--home",remote,"mcp","serve","--tools","status"]})).unwrap()).unwrap();
            installed(
                &f,
                &[
                    "mcp",
                    "connections",
                    "register",
                    "peer",
                    definition.to_str().unwrap(),
                ],
            );
            let catalog = installed(&f, &["mcp", "connections", "discover", "peer"]);
            (
                "mcp_peer__tenon_run_status",
                "mcp_invoke",
                json!({"run_id":observed.id}),
                catalog["epoch"].as_str().unwrap().to_owned(),
            )
        } else {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/echo");
            let staged = installed(&f, &["plugin", "install", path.to_str().unwrap()]);
            let rev = staged["revision"].as_str().unwrap().to_owned();
            installed(&f, &["plugin", "enable", "echo", "--revision", &rev]);
            (
                "plugin_echo__echo",
                "plugin_invoke",
                json!({"message":"echo-fixture"}),
                rev,
            )
        };
        let (f, rt, mut db, run, pending) = proposal(f, alias, cap, args.clone());
        assert_eq!(pending["input"], args);
        let seal = pending["seal"].as_str().unwrap();
        let decision=serde_json::from_value(json!({"approval_id":pending["approval_id"],"expected_seq":pending["expected_seq"],"seal":seal,
            "decision":if case=="denied" {"deny"} else {"grant"}})).unwrap();
        if case == "stale_grant" {
            db.set_plugin_active("echo", &epoch, false).unwrap();
            let rejected = plugin_tools::decide_run(&mut db, &run.id, &decision, &request_key());
            assert!(matches!(
                rejected,
                Err(tenon_runtime::runs::RunError::Conflict(_))
            ));
            continue;
        }
        let granted =
            plugin_tools::decide_run(&mut db, &run.id, &decision, &request_key()).unwrap();
        if case == "denied" {
            assert_eq!(granted.state, RunState::Failed);
            continue;
        }
        if mcp {
            let private = Mutex::new(db);
            assert!(
                rt.block_on(tenon_runtime::mcp_tools::dispatch(&private, seal))
                    .is_err()
            );
            db = private.into_inner().unwrap();
        } else {
            assert!(plugin_tools::dispatch(&mut db, seal).is_err());
        }
        match case {
            "revoked_plugin" => {
                db.set_plugin_active("echo", &epoch, false).unwrap();
                db.set_plugin_active("echo", &epoch, true).unwrap();
            }
            "revoked_mcp" => {
                db.mcp_revoke("peer", &epoch).unwrap();
            }
            _ => {}
        }
        let listener = f.listener.try_clone().unwrap();
        let subsequent = (!case.starts_with("revoked")).then(|| {
            std::thread::spawn(move || {
                let socket = accept(&listener);
                let request = read_request(&socket);
                let msg = request["messages"].as_array().unwrap().last().unwrap();
                assert_eq!(msg["role"], "tool");
                assert_eq!(msg["tool_call_id"], "write_1");
                let result: Value = serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
                assert_eq!(result["provenance"], "untrusted_installed_tool");
                if mcp {
                    assert!(result["output"].to_string().contains("queued"));
                } else {
                    assert_eq!(result["output"], json!({"message":"echo-fixture"}));
                }
                respond(socket, json!({"role":"assistant","content":"done"}), "stop");
            })
        });
        let db = Arc::new(Mutex::new(db));
        let end = rt
            .block_on(run_one(db.clone(), f.config.clone(), Some(run.id.clone())))
            .unwrap()
            .unwrap();
        let events = db
            .lock()
            .unwrap()
            .events_after(&run.id, Default::default(), 128)
            .unwrap();
        let claims = events
            .iter()
            .filter(|e| e.data.get("reason") == Some(&json!("native_tool_dispatch")))
            .count();
        if let Some(h) = subsequent {
            h.join().unwrap();
            assert_eq!(end.state, RunState::Succeeded);
            assert_eq!(claims, 1);
            let terminal = events
                .iter()
                .find(|e| e.data.get("reason") == Some(&json!("native_tool_result")))
                .unwrap();
            let receipt = f.artifact(terminal.data["receipt_ref"].as_str().unwrap());
            assert_eq!(receipt["seal"], seal);
            assert_eq!(receipt["tool_call_id"], "write_1");
            assert!(events.iter().any(|e| e.data.get("reason")
                == Some(&json!("provider_tool_calls"))
                && e.data.get("receipt_ref") == Some(&receipt["provider_receipt_ref"])));
        } else {
            assert_eq!(end.state, RunState::Failed);
            assert_eq!(claims, 0);
            assert!(
                events
                    .iter()
                    .any(|e| e.data.get("to") == Some(&json!("unsent"))
                        && e.data.contains_key("receipt_ref"))
            );
            assert!(f.listener.accept().is_err());
        }
    }
}

#[test]
fn pending_write_diff_uses_the_exact_seal_and_current_workspace_preimage() {
    let (f, _runtime, db, run, proposal) = write_proposal();
    let seal = proposal["seal"].as_str().unwrap();
    let diff = tenon_runtime::checkpoints::pending_write_diff(&db, &run.id, seal).unwrap();
    assert!(diff.contains("-fixture text") && diff.contains(&format!("+{WRITE_CONTENT}")));
    assert!(tenon_runtime::checkpoints::pending_write_diff(&db, &run.id, &"0".repeat(64)).is_err());
    fs::write(f.root.join("readme"), "new confidential content").unwrap();
    assert!(matches!(
        tenon_runtime::checkpoints::pending_write_diff(&db, &run.id, seal),
        Err(tenon_runtime::checkpoints::Error::Conflict)
    ));
}
