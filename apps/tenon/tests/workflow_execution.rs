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

#[test]
fn contract_verifier_binds_evidence_to_candidate_and_requires_new_grants_for_corrections() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let rules = tmp.path().join("rules.json");
    fs::write(&rules,json!({"version":1,"verifier":"json_pointer_equals","criteria":{"expected":{"pointer":"/answer","equals":true}}}).to_string()).unwrap();
    let verifier = run(
        &home,
        &["contract", "verifier-revision", rules.to_str().unwrap()],
    );
    let contract = json!({"version":1,"verifier":"json_pointer_equals","verifier_revision":verifier["verifier_revision"],
        "criteria":[{"id":"expected","mandatory":true,"description":"answer must be true","evidence_schema":"tenon.pointer-equality-evidence.v1"}],"max_corrections":1});
    let file = tmp.path().join("contract.json");
    fs::write(&file, contract.to_string()).unwrap();
    let contract = run(
        &home,
        &[
            "contract",
            "publish",
            file.to_str().unwrap(),
            "--rules",
            rules.to_str().unwrap(),
        ],
    );
    let def = json!({"version":1,"id":"verify","contract_revision":contract["contract_revision"],"max_parallel":1,
        "nodes":[{"id":"check","kind":"verify","target":"json_pointer_equals","inputs":{"candidate":{"input_pointer":""}}}],"edges":[]});
    let (home, ws, revision) = setup(tmp.path(), &def);
    let start = |input: &str| {
        run(
            &home,
            &[
                "workflow",
                "run",
                "verify",
                "--revision",
                &revision,
                "--workspace",
                &ws,
                "--inputs",
                input,
            ],
        )
    };
    let decide = |id: &str, checkpoint: &str| {
        run(
            &home,
            &[
                "workflow",
                "verify",
                id,
                "check",
                "--generation",
                "1",
                "--ordinal",
                "1",
                "--checkpoint",
                checkpoint,
            ],
        )
    };
    let correct = |id: &str, checkpoint: &str, candidate: &str| {
        run(
            &home,
            &[
                "workflow",
                "correct",
                id,
                "check",
                "--generation",
                "1",
                "--ordinal",
                "1",
                "--checkpoint",
                checkpoint,
                "--candidate-json",
                candidate,
            ],
        )
    };
    for (replacement, expected) in [
        (r#"{"answer":true}"#, "succeeded"),
        (r#"{"answer":false}"#, "failed"),
    ] {
        let initial = start("{}");
        let id = initial["run_id"].as_str().unwrap();
        let checkpoint = initial["nodes"]["check"]["verification_ref"]
            .as_str()
            .unwrap();
        assert!(
            !raw(
                &home,
                &[
                    "workflow",
                    "gate",
                    id,
                    "check",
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
        let waiting = decide(id, checkpoint);
        let proof = run(&home, &["workflow", "evidence", id]);
        assert_eq!(proof["report"]["criteria"][0]["status"], "inconclusive");
        assert_eq!(
            proof["report"]["contract_revision"],
            contract["contract_revision"]
        );
        let first_candidate = proof["report"]["candidate_ref"].clone();
        let ptr = waiting["nodes"]["check"]["verification_ref"]
            .as_str()
            .unwrap();
        let inspected = run(&home, &["workflow", "inspect", id, "check"]);
        assert_eq!(
            inspected["verification"]["outstanding"],
            json!(["expected"])
        );
        assert_eq!(
            inspected["verification"]["evidence_refs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(
            !raw(
                &home,
                &[
                    "workflow",
                    "verify",
                    id,
                    "check",
                    "--generation",
                    "1",
                    "--ordinal",
                    "1",
                    "--checkpoint",
                    checkpoint
                ]
            )
            .status
            .success()
        );
        let replacement = correct(id, ptr, replacement);
        let fresh = replacement["nodes"]["check"]["verification_ref"]
            .as_str()
            .unwrap();
        assert_ne!(fresh, checkpoint);
        let result = decide(id, fresh);
        assert_eq!(result["state"], expected);
        let proof = run(&home, &["workflow", "evidence", id]);
        assert_ne!(proof["report"]["candidate_ref"], first_candidate);
        assert_eq!(proof["report"]["correction_ordinal"], "1");
        let digest = proof["report"]["criteria"][0]["evidence_refs"][0]
            .as_str()
            .unwrap();
        assert_eq!(
            proof["evidence"][digest]["candidate_ref"],
            proof["report"]["candidate_ref"]
        );
        assert_eq!(
            proof["evidence"][digest]["verifier_revision"],
            verifier["verifier_revision"]
        );
        if expected == "succeeded" {
            assert_eq!(
                run(&home, &["workflow", "inspect", id, "check"])["output"],
                json!({"answer":true})
            );
        }
    }
    let lost = start(r#"{"answer":true}"#);
    let id = lost["run_id"].as_str().unwrap();
    let checkpoint = lost["nodes"]["check"]["verification_ref"].as_str().unwrap();
    let verify = [
        "workflow",
        "verify",
        id,
        "check",
        "--generation",
        "1",
        "--ordinal",
        "1",
        "--checkpoint",
        checkpoint,
    ];
    let db = rusqlite::Connection::open(home.join("tenon.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER lost_verifier_receipt BEFORE INSERT ON events WHEN json_extract(NEW.envelope,'$.kind')='verification.result' BEGIN SELECT RAISE(ABORT,'synthetic receipt failure'); END;").unwrap();
    assert!(!raw(&home, &verify).status.success());
    db.execute_batch("DROP TRIGGER lost_verifier_receipt")
        .unwrap();
    let after_restart = run(&home, &["workflow", "advance", id]);
    assert_eq!(after_restart["state"], "blocked_unknown");
    assert_eq!(after_restart["nodes"]["check"]["phase"], "blocked_unknown");
    assert!(!raw(&home, &verify).status.success());
    let claims: i64 = db
        .query_row(
            "SELECT count(*) FROM events WHERE run_id=?1
         AND json_extract(envelope,'$.data.reason')='deterministic_verifier'
         AND json_extract(envelope,'$.data.to')='dispatching'",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(claims, 1);
}

#[tokio::test]
async fn independent_agents_overlap_within_both_dag_and_worker_capacity() {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::time::timeout;
    for (dag_capacity, worker_capacity, queue_capacity, batches, lose_receipt) in [
        (2, 3, 3, vec![2, 1], false),
        (3, 2, 3, vec![2, 1], false),
        (3, 3, 1, vec![1, 1, 1], false),
        (3, 1, 3, vec![1], true),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let nodes: Vec<_> = ["one","two","three"].into_iter().map(|id| {
            json!({"id":id,"kind":"agent","target":"reader","inputs":{"text":{"literal":id}}})
        }).collect();
        let def = json!({"version":1,"id":"parallel","max_parallel":dag_capacity,"nodes":nodes,"edges":[]});
        let (home, ws, rev) = setup(tmp.path(), &def);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = tmp.path().join("local.toml");
        fs::write(
            &config,
            format!(
                r#"version=1
[limits]
max_runs={worker_capacity}
max_queued={queue_capacity}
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
wall_seconds=12
"#,
                listener.local_addr().unwrap()
            ),
        )
        .unwrap();
        let db_path = home.join("tenon.sqlite");
        let job = tokio::task::spawn_blocking(move || {
            run(
                &home,
                &[
                    "--config",
                    config.to_str().unwrap(),
                    "workflow",
                    "run",
                    "parallel",
                    "--revision",
                    &rev,
                    "--workspace",
                    &ws,
                ],
            )
        });
        let mut unserved = 3;
        for batch in batches {
            let mut pending = Vec::new();
            for _ in 0..batch {
                let (socket, _) = timeout(Duration::from_secs(6), listener.accept())
                    .await
                    .expect("concurrent requests were not dispatched")
                    .unwrap();
                let mut request = BufReader::new(socket);
                let mut size = None;
                loop {
                    let mut header = String::new();
                    assert!(request.read_line(&mut header).await.unwrap() > 0);
                    if header == "\r\n" {
                        break;
                    }
                    if let Some(n) = header.to_ascii_lowercase().strip_prefix("content-length: ") {
                        size = Some(n.trim().parse::<usize>().unwrap());
                    }
                }
                let mut body = vec![0; size.unwrap()];
                request.read_exact(&mut body).await.unwrap();
                pending.push(request.into_inner());
            }
            unserved -= batch;
            if unserved > 0 {
                assert!(
                    timeout(Duration::from_millis(120), listener.accept())
                        .await
                        .is_err(),
                    "third branch exceeded the tighter capacity"
                );
            }
            let body = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            if lose_receipt {
                drop(pending);
                break;
            }
            for mut socket in pending {
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        }
        let result = job.await.unwrap();
        if lose_receipt {
            assert_eq!(result["state"], "blocked_unknown");
            let db = rusqlite::Connection::open(&db_path).unwrap();
            let cancelled: i64 = db
                .query_row(
                    "SELECT count(*) FROM workflow_children c JOIN views v
                ON v.run_id=c.child AND v.key=c.child AND v.collection='run' WHERE c.parent=?1
                AND json_extract(v.value,'$.state')='cancelled'",
                    [result["run_id"].as_str().unwrap()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(cancelled, 2);
            assert!(
                timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
            continue;
        }
        assert_eq!(result["state"], "succeeded");
        assert!(
            result["nodes"]
                .as_object()
                .unwrap()
                .values()
                .all(|n| n["phase"] == "succeeded")
        );
    }
}

#[test]
fn remote_inference_child_requires_an_explicit_cloud_profile_and_grant() {
    use tenon_runtime::{config::ConfigRevision, workflow};
    let dir = tempfile::tempdir().unwrap();
    let graph = json!({"version":1,"id":"review","max_parallel":1,"nodes":[{"id":"read","kind":"agent","target":"reader","inputs":{"text":{"literal":"review"}}}],"edges":[]});
    let (home, workspace, revision) = setup(dir.path(), &graph);
    let path = dir.path().join("profiles.toml");
    let config = "version=1\n[models.cloud]\nkind='openrouter'\nmodel='fixture/test'\nendpoint='https://openrouter.ai/api/v1'\nsecret_ref='workflow_test'\n[agents.reader]\nmodel='cloud'\ninstructions='review'\n[agents.reader.limits]\nmax_tokens=512\nmax_turns=1\nwall_seconds=20\n";
    fs::write(&path, config).unwrap();
    let initial = ConfigRevision::load(&path).unwrap();
    let workspace = workspace.parse().unwrap();
    let mut db = tenon_store::Store::open(&home).unwrap();
    assert!(matches!(
        workflow::admit_with_config(
            &mut db,
            "review",
            &revision,
            &workspace,
            json!({}),
            Some(&initial)
        ),
        Err(workflow::Error::Unsupported)
    ));
    fs::write(
        &path,
        config.replace(
            "instructions='review'",
            "instructions='review'\ncapabilities=['inference_request']",
        ),
    )
    .unwrap();
    let explicit = ConfigRevision::load(&path).unwrap();
    let run = workflow::admit_with_config(
        &mut db,
        "review",
        &revision,
        &workspace,
        json!({}),
        Some(&explicit),
    )
    .unwrap();
    workflow::advance_with_config(&mut db, &run, None, Some(&explicit)).unwrap();
    let child = db.workflow_child(&run, "read", 1).unwrap().unwrap();
    assert_eq!(child.state, tenon_protocol::RunState::Queued);
}

#[test]
fn a_replaced_agent_profile_quiesces_a_waiting_workflow_without_dispatch() {
    use tenon_runtime::{config::ConfigRevision, workflow};
    let dir = tempfile::tempdir().unwrap();
    let definition = json!({"version":1,"id":"review","max_parallel":1,"nodes":[gate("approval",json!({})),
        {"id":"read","kind":"agent","target":"reader","inputs":{"text":{"literal":"hello"}}}],
        "edges":[{"from":"approval","to":"read","on":"success"}]});
    let (home, workspace, revision) = setup(dir.path(), &definition);
    let path = dir.path().join("configured.toml");
    let config = "version=1\n[models.local]\nkind='mlx'\nmodel='fixture'\nendpoint='http://127.0.0.1:9/v1'\n[agents.reader]\nmodel='local'\ninstructions='read'\n[agents.reader.limits]\nmax_tokens=512\nmax_turns=1\nwall_seconds=20\n";
    fs::write(&path, config).unwrap();
    let initial = ConfigRevision::load(&path).unwrap();
    let mut store = tenon_store::Store::open(&home).unwrap();
    let parent = workflow::admit_with_config(
        &mut store,
        "review",
        &revision,
        &workspace.parse().unwrap(),
        json!({}),
        Some(&initial),
    )
    .unwrap();
    assert_eq!(
        workflow::advance_with_config(&mut store, &parent, None, Some(&initial)).unwrap()["state"],
        "awaiting_approval"
    );
    fs::write(
        &path,
        config.replace("instructions='read'", "instructions='changed'"),
    )
    .unwrap();
    let updated = ConfigRevision::load(&path).unwrap();
    assert!(matches!(
        workflow::advance_with_config(&mut store, &parent, None, Some(&updated)),
        Err(workflow::Error::Denied)
    ));
    let result = workflow::advance_with_config(&mut store, &parent, None, Some(&updated)).unwrap();
    assert_eq!(result["state"], "cancelled");
    assert_eq!(result["pending_children"], json!([]));
    assert!(store.workflow_child(&parent, "read", 1).unwrap().is_none());
}

#[test]
fn restoring_session_workflows_ends_old_gates_and_accepts_new_admissions() {
    use tenon_protocol::RunState;
    use tenon_runtime::{
        runs::request_key,
        workflow::{self, GateDecision, SessionLaunch},
    };
    use tenon_store::{
        Store,
        runs::{Authority, StartSession},
    };
    let tmp = tempfile::tempdir().unwrap();
    let workflow = json!({"version":1,"id":"restoration","max_parallel":1,"edges":[],"nodes":[gate("review",json!({}))]});
    let (home, workspace, revision) = setup(tmp.path(), &workflow);
    let mut db = Store::open(&home).unwrap();
    let auth = Authority::local(&db).unwrap();
    let session = db
        .create_managed_session(
            &auth,
            StartSession {
                workspace_id: workspace.parse().unwrap(),
                title: None,
            },
            &request_key(),
        )
        .unwrap();
    let launch = || SessionLaunch {
        revision: revision.clone(),
        session_id: session.id.clone(),
        inputs: Default::default(),
    };
    let queued =
        workflow::admit_in_session(&mut db, "restoration", launch(), &request_key(), None).unwrap();
    let gated =
        workflow::admit_in_session(&mut db, "restoration", launch(), &request_key(), None).unwrap();
    workflow::advance(&mut db, &gated.id, None).unwrap();
    let pending = workflow::pending_gates(&db, &gated.id)
        .unwrap()
        .pop()
        .unwrap();
    let generation = db.run_projection(&gated.id).unwrap().generation;
    let snapshot = tmp.path().join("snapshot");
    db.backup(&snapshot).unwrap();
    let restored = tmp.path().join("restored");
    Store::restore(&snapshot, &restored).unwrap();
    let mut restored = Store::open(&restored).unwrap();
    for run in [&queued.id, &gated.id] {
        assert_eq!(
            restored.run_projection(run).unwrap().state,
            Some(RunState::Cancelled)
        );
        assert!(workflow::pending_gates(&restored, run).unwrap().is_empty());
    }
    let stale = GateDecision {
        node: &pending.node,
        generation,
        ordinal: pending.ordinal,
        granted: true,
    };
    assert!(workflow::advance(&mut restored, &gated.id, Some(stale)).is_err());
    assert!(restored.next_managed_workflow(None, 1).unwrap().is_none());
    let fresh =
        workflow::admit_in_session(&mut restored, "restoration", launch(), &request_key(), None)
            .unwrap();
    assert_eq!(
        restored.next_managed_workflow(None, 1).unwrap(),
        Some(fresh.id)
    );
    assert_eq!(workflow::pending_gates(&db, &gated.id).unwrap().len(), 1);
}
