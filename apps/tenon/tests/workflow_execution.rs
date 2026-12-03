use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
fn raw(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .unwrap()
}
fn run(home: &Path, args: &[&str]) -> Value {
    let got = raw(home, args);
    assert!(
        got.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    serde_json::from_slice(&got.stdout).unwrap()
}
fn setup(tmp: &Path, def: &Value) -> (std::path::PathBuf, String, String) {
    let home = tmp.join("home");
    let root = tmp.join("root");
    fs::create_dir(&root).unwrap();
    let ws = run(
        &home,
        &[
            "workspace",
            "register",
            root.to_str().unwrap(),
            "--label",
            "workspace",
        ],
    );
    let path = tmp.join("workflow.json");
    fs::write(&path, serde_json::to_vec(def).unwrap()).unwrap();
    let wf = run(&home, &["workflow", "import", path.to_str().unwrap()]);
    (
        home,
        ws["id"].as_str().unwrap().into(),
        wf["revision"].as_str().unwrap().into(),
    )
}
fn gate(id: &str, inputs: Value) -> Value {
    json!({"id":id,"kind":"gate","target":"Review this node","inputs":inputs})
}

#[test]
fn gates_recover_bindings_and_only_matched_failure_paths_execute() {
    let tmp = tempfile::tempdir().unwrap();
    let def = json!({"version":1,"id":"review","max_parallel":2,
        "nodes":[gate("approval",json!({"value":{"input_pointer":"/value"}})),gate("if_granted",json!({"again":{"node":"approval","pointer":"/value"}})),gate("if_denied",json!({}))],
        "edges":[{"from":"approval","to":"if_granted","on":"success"},{"from":"approval","to":"if_denied","on":"failure"}]});
    let (home, ws, rev) = setup(tmp.path(), &def);
    let start = || {
        run(
            &home,
            &[
                "workflow",
                "run",
                "review",
                "--revision",
                &rev,
                "--workspace",
                &ws,
                "--inputs",
                r#"{"value":null}"#,
            ],
        )
    };
    let pending = start();
    let id = pending["run_id"].as_str().unwrap();
    assert_eq!(pending["nodes"]["approval"]["phase"], "waiting_gate");
    assert!(
        !raw(
            &home,
            &[
                "workflow",
                "gate",
                id,
                "approval",
                "grant",
                "--ordinal",
                "2",
                "--generation",
                "1"
            ]
        )
        .status
        .success()
    );
    tenon_store::Store::open(&home)
        .unwrap()
        .recover_now()
        .unwrap();
    let resumed = run(&home, &["workflow", "advance", id]);
    assert_eq!(resumed["generation"], "2");
    assert!(
        !raw(
            &home,
            &[
                "workflow",
                "gate",
                id,
                "approval",
                "grant",
                "--ordinal",
                "1",
                "--generation",
                "1"
            ]
        )
        .status
        .success()
    );
    let first = run(
        &home,
        &[
            "workflow",
            "gate",
            id,
            "approval",
            "grant",
            "--ordinal",
            "1",
            "--generation",
            "2",
        ],
    );
    assert_eq!(first["nodes"]["if_denied"]["phase"], "skipped");
    let done = run(
        &home,
        &[
            "workflow",
            "gate",
            id,
            "if_granted",
            "grant",
            "--ordinal",
            "1",
            "--generation",
            "2",
        ],
    );
    assert_eq!(done["state"], "succeeded");
    let store = tenon_store::Store::open(&home).unwrap();
    let bytes = store
        .read_artifact(done["nodes"]["if_granted"]["output_ref"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"again":null})
    );
    drop(store);
    let pending = start();
    let id = pending["run_id"].as_str().unwrap();
    let recovery = run(
        &home,
        &[
            "workflow",
            "gate",
            id,
            "approval",
            "deny",
            "--ordinal",
            "1",
            "--generation",
            "1",
        ],
    );
    assert_eq!(recovery["nodes"]["if_granted"]["phase"], "skipped");
    let done = run(
        &home,
        &[
            "workflow",
            "gate",
            id,
            "if_denied",
            "grant",
            "--ordinal",
            "1",
            "--generation",
            "1",
        ],
    );
    assert_eq!(done["state"], "succeeded");
}
#[test]
fn schedule_launch_uses_the_original_inputs_and_revision() {
    let tmp = tempfile::tempdir().unwrap();
    let def = json!({"version":1,"id":"review","max_parallel":1,"nodes":[gate("gate",json!({"input":{"input_pointer":"/key"}}))],"edges":[]});
    let (home, ws, revision) = setup(tmp.path(), &def);
    use std::time::{Duration, SystemTime};
    let now = SystemTime::now();
    let due = tenon_store::schedules::DateTime::<tenon_store::schedules::Utc>::from(
        now + Duration::from_secs(10),
    );
    let schedule = json!({"workflow_revision":revision,"workspace_id":ws,"inputs":{"key":21},"trigger":{"at":due.to_rfc3339()},"enabled":true,"misfire":"latest","lookback_seconds":120});
    let mut store = tenon_store::Store::open(&home).unwrap();
    let spec =
        tenon_store::schedules::ScheduleDefinition::parse(&serde_json::to_vec(&schedule).unwrap())
            .unwrap();
    let owner = store.owner_id().unwrap();
    let saved = store.create_schedule(&spec, &owner, now.into()).unwrap();
    let fired = store.tick_local_schedule(&saved.id, due).unwrap();
    let id = fired.fires[0].run_id.as_ref().unwrap().as_str().to_owned();
    drop(store);
    assert_eq!(
        run(&home, &["workflow", "advance", &id])["state"],
        "awaiting_approval"
    );
    assert_eq!(
        run(
            &home,
            &[
                "workflow",
                "gate",
                &id,
                "gate",
                "grant",
                "--generation",
                "1",
                "--ordinal",
                "1"
            ]
        )["state"],
        "succeeded"
    );
}

#[test]
fn tool_nodes_bind_the_effect_to_the_parent_and_require_a_separate_grant() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/echo");
    let installed = run(&home, &["plugin", "install", example.to_str().unwrap()]);
    let plugin_rev = installed["revision"].as_str().unwrap();
    run(
        &home,
        &["plugin", "enable", "echo", "--revision", plugin_rev],
    );
    let target = format!("echo/echo@{plugin_rev}");
    let def = json!({"version":1,"id":"tools","max_parallel":1,"nodes":[
        gate("start",json!({"v":{"input_pointer":"/v"}})),
        {"id":"call","kind":"tool","target":target,"inputs":{"x":{"node":"start","pointer":"/v"}}},
        gate("end",json!({"tool_output":{"node":"call","pointer":"/x"}}))
    ],"edges":[{"from":"start","to":"call","on":"success"},{"from":"call","to":"end","on":"success"}]});
    let (home, ws, rev) = setup(tmp.path(), &def);
    let first = run(
        &home,
        &[
            "workflow",
            "run",
            "tools",
            "--revision",
            &rev,
            "--workspace",
            &ws,
            "--inputs",
            r#"{"v":"verified"}"#,
        ],
    );
    let id = first["run_id"].as_str().unwrap();
    let next = run(
        &home,
        &[
            "workflow",
            "gate",
            id,
            "start",
            "grant",
            "--ordinal",
            "1",
            "--generation",
            "1",
        ],
    );
    let seal = next["nodes"]["call"]["tool_seal"].as_str().unwrap();
    assert!(next["nodes"]["call"]["output_ref"].is_null());
    assert_eq!(
        run(&home, &["plugin", "status", seal])["effect"]["run_id"],
        id
    );
    assert!(
        !raw(
            &home,
            &[
                "workflow",
                "gate",
                id,
                "call",
                "grant",
                "--ordinal",
                "1",
                "--generation",
                "1"
            ]
        )
        .status
        .success()
    );
    assert_eq!(
        run(&home, &["workflow", "advance", id])["state"],
        "awaiting_approval"
    );
    run(&home, &["plugin", "grant", seal]);
    assert!(!raw(&home, &["plugin", "dispatch", seal]).status.success());
    let completed = run(&home, &["workflow", "advance", id]);
    assert_eq!(completed["nodes"]["call"]["phase"], "succeeded");
    assert_eq!(
        run(&home, &["plugin", "status", seal])["receipt"]["disposition"],
        "succeeded"
    );
    let terminal = run(
        &home,
        &[
            "workflow",
            "gate",
            id,
            "end",
            "grant",
            "--ordinal",
            "1",
            "--generation",
            "1",
        ],
    );
    assert_eq!(terminal["state"], "succeeded");
    let inspected = run(&home, &["workflow", "inspect", id, "end"]);
    assert_eq!(inspected["bindings"], json!({"tool_output":"verified"}));
    assert_eq!(inspected["output"], inspected["bindings"]);
    let bytes = tenon_store::Store::open(&home)
        .unwrap()
        .read_artifact(terminal["nodes"]["end"]["output_ref"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"tool_output":"verified"})
    );
}

#[test]
fn tool_retry_requires_a_new_seal_and_a_lost_receipt_blocks_the_dag() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/echo");
    let variant = tmp.path().join("fixture");
    fs::create_dir(&variant).unwrap();
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(fixture.join("manifest.json")).unwrap()).unwrap();
    let mut failure = manifest["operations"][0].clone();
    failure["id"] = json!("failure");
    manifest["operations"].as_array_mut().unwrap().push(failure);
    fs::write(variant.join("manifest.json"), manifest.to_string()).unwrap();
    fs::copy(
        fixture.join("component.wasm"),
        variant.join("component.wasm"),
    )
    .unwrap();
    let installed = run(&home, &["plugin", "install", variant.to_str().unwrap()]);
    let revision = installed["revision"].as_str().unwrap();
    run(&home, &["plugin", "enable", "echo", "--revision", revision]);
    let def = json!({"version":1,"id":"retry","max_parallel":1,"nodes":[{"id":"tool","kind":"tool","target":format!("echo/failure@{revision}"),"retries":1}],"edges":[]});
    let (home, ws, rev) = setup(tmp.path(), &def);
    let proposal = run(
        &home,
        &[
            "workflow",
            "run",
            "retry",
            "--revision",
            &rev,
            "--workspace",
            &ws,
        ],
    );
    let cancelled = run(
        &home,
        &[
            "workflow",
            "run",
            "retry",
            "--revision",
            &rev,
            "--workspace",
            &ws,
        ],
    );
    let cancel_id = cancelled["run_id"].as_str().unwrap();
    let cancel_seal = cancelled["nodes"]["tool"]["tool_seal"].as_str().unwrap();
    run(&home, &["plugin", "grant", cancel_seal]);
    run(&home, &["cancel", cancel_id]);
    assert_eq!(
        run(&home, &["workflow", "advance", cancel_id])["state"],
        "cancelled"
    );
    assert_eq!(
        run(&home, &["plugin", "status", cancel_seal])["transition"]["to"],
        "unsent"
    );
    let id = proposal["run_id"].as_str().unwrap();
    let seal = proposal["nodes"]["tool"]["tool_seal"].as_str().unwrap();
    run(&home, &["plugin", "grant", seal]);
    let next = run(&home, &["workflow", "advance", id]);
    assert_eq!(next["nodes"]["tool"]["ordinal"], 2);
    let retry = next["nodes"]["tool"]["tool_seal"].as_str().unwrap();
    assert_ne!(seal, retry);
    assert_eq!(
        run(&home, &["plugin", "status", retry])["transition"]["to"],
        "awaiting_approval"
    );
    run(&home, &["plugin", "grant", retry]);
    let db = rusqlite::Connection::open(home.join("tenon.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER synthetic_full BEFORE INSERT ON events WHEN json_extract(NEW.envelope,'$.data.reason')='local_tool_receipt' BEGIN SELECT RAISE(ABORT,'synthetic full'); END;").unwrap();
    let stopped = run(&home, &["workflow", "advance", id]);
    assert_eq!(stopped["state"], "blocked_unknown");
    assert_eq!(stopped["nodes"]["tool"]["phase"], "blocked_unknown");
    db.execute_batch("DROP TRIGGER synthetic_full").unwrap();
    assert_eq!(
        run(&home, &["workflow", "advance", id])["state"],
        "blocked_unknown"
    );
    assert!(!raw(&home, &["plugin", "dispatch", retry]).status.success());
}

#[test]
fn spec_review_workflow_runs_two_fenced_agent_children_on_loopback() {
    use std::io::{BufRead, BufReader, Read, Write};
    let tmp = tempfile::tempdir().unwrap();
    let wf: Value = serde_json::from_slice(include_bytes!(
        "../../../specification/examples/workflow.json"
    ))
    .unwrap();
    let (home, ws, revision) = setup(tmp.path(), &wf);
    let config = tmp.path().join("local.toml");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    fs::write(
        &config,
        format!(
            r#"version=1
[limits]
max_runs=1
[models.test]
kind="mlx"
model="text"
endpoint="http://{}/v1"
[agents.reviewer]
model="test"
instructions="Review the text."
[agents.reviewer.limits]
max_turns=1
max_tokens=512
wall_seconds=10
"#,
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let server = std::thread::spawn(move || {
        for (expected, answer) in [("example", "reviewed"), ("reviewed", "final summary")] {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&socket);
            let mut size = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length: ") {
                    size = n.trim().parse().unwrap()
                }
            }
            let mut bytes = vec![0; size];
            reader.read_exact(&mut bytes).unwrap();
            assert!(String::from_utf8(bytes).unwrap().contains(expected));
            let body = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[{"index":0,"delta":{"role":"assistant","content":answer},"finish_reason":"stop"}]})
            );
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        }
    });
    let cfg = config.to_str().unwrap();
    let first = run(
        &home,
        &[
            "--config",
            cfg,
            "workflow",
            "run",
            "review",
            "--revision",
            &revision,
            "--workspace",
            &ws,
            "--inputs",
            r#"{"proposal":"example"}"#,
        ],
    );
    assert_eq!(first["state"], "awaiting_approval");
    let id = first["run_id"].as_str().unwrap();
    let done = run(
        &home,
        &[
            "--config",
            cfg,
            "workflow",
            "gate",
            id,
            "approval",
            "grant",
            "--ordinal",
            "1",
            "--generation",
            "1",
        ],
    );
    assert_eq!(done["state"], "succeeded");
    assert_eq!(
        run(&home, &["workflow", "inspect", id, "summary"])["output"],
        "final summary"
    );
    server.join().unwrap();
    let db = rusqlite::Connection::open(home.join("tenon.sqlite")).unwrap();
    let (count, tokens): (u32, u32) = db
        .query_row(
            "SELECT count(*),sum(tokens) FROM workflow_children WHERE parent=?1 AND generation='1'",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((count, tokens), (2, 1024));
}

#[tokio::test]
async fn cancelling_a_workflow_interrupts_its_inflight_child_and_quarantines_both() {
    use std::sync::{Arc, Mutex};
    use tenon_runtime::{
        config::ConfigRevision,
        runs::{Authority, RunService, request_key},
        worker::run_one,
        workflow,
    };
    use tokio::io::AsyncReadExt;
    let tmp = tempfile::tempdir().unwrap();
    let def = json!({"version":1,"id":"single","max_parallel":1,"nodes":[{"id":"chat","kind":"agent","target":"reader","inputs":{"text":{"literal":"hello"}}}],"edges":[]});
    let (home, ws, rev) = setup(tmp.path(), &def);
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let path = tmp.path().join("local.toml");
    fs::write(
        &path,
        format!(
            r#"version=1
[limits]
max_runs=1
[models.local]
kind="mlx"
model="test"
endpoint="http://{}/v1"
[agents.reader]
model="local"
instructions="read"
[agents.reader.limits]
max_tokens=512
max_turns=1
wall_seconds=20
"#,
            socket.local_addr().unwrap()
        ),
    )
    .unwrap();
    let cfg = ConfigRevision::load(&path).unwrap();
    let mut db = tenon_store::Store::open(&home).unwrap();
    let parent = workflow::admit_with_config(
        &mut db,
        "single",
        &rev,
        &ws.parse().unwrap(),
        json!({}),
        Some(&cfg),
    )
    .unwrap();
    let work = workflow::advance_with_config(&mut db, &parent, None, Some(&cfg)).unwrap();
    let child = work["pending_child"].as_str().unwrap().parse().unwrap();
    let db = Arc::new(Mutex::new(db));
    let task = tokio::spawn(run_one(db.clone(), path, Some(child)));
    let (mut response, _) =
        tokio::time::timeout(std::time::Duration::from_secs(5), socket.accept())
            .await
            .unwrap()
            .unwrap();
    let mut b = [0; 1];
    response.read_exact(&mut b).await.unwrap();
    {
        let mut db = db.lock().unwrap();
        let auth = Authority::local(&db).unwrap();
        let mut svc = RunService::new(&mut db, &auth, None);
        let p = svc.status(&parent).unwrap();
        svc.cancel(&parent, p.last_seq, &request_key()).unwrap();
    }
    let child = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(child.state, tenon_protocol::RunState::BlockedUnknown);
    let view =
        workflow::advance_with_config(&mut db.lock().unwrap(), &parent, None, Some(&cfg)).unwrap();
    assert_eq!(view["state"], "blocked_unknown");
}
