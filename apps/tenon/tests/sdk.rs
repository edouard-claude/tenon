use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    time::Duration,
};
use tenon_runtime::config::ConfigRevision;
use tenon_sdk::operator::Catalog;
use tenon_sdk::{
    Client, Counter, Error, RunState, SessionView, StartRun, StartSession, WorkspaceId, request_key,
};
use tenon_store::Store;

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// An interrupted earlier turn keeps later turns in this session queued for control tests.
fn interrupted_session(
    db: &mut Store,
    cfg: &ConfigRevision,
    workspace: WorkspaceId,
) -> SessionView {
    use tenon_runtime::runs::{Authority, RunService};
    let auth = Authority::local(db).unwrap();
    let mut service = RunService::new(db, &auth, Some(cfg));
    let session = service
        .start_session(
            StartSession {
                workspace_id: workspace,
                title: None,
            },
            &request_key(),
        )
        .unwrap();
    let first = service
        .start_run(
            StartRun {
                session_id: session.id.clone(),
                agent: "reviewer".into(),
                input: "interrupted turn".into(),
                contract_revision: None,
            },
            &request_key(),
        )
        .unwrap();
    let mut event = db
        .events_after(&first.id, Counter::default(), 1)
        .unwrap()
        .pop()
        .unwrap();
    event.seq = event.seq.next().unwrap();
    event.generation = event.generation.next().unwrap();
    event.kind = "run.transition".into();
    event.projection_delta_ref = None;
    event.data = serde_json::from_value(
        serde_json::json!({"from":"queued","to":"running","reason":"worker_claim"}),
    )
    .unwrap();
    db.append(&event, first.generation).unwrap();
    db.recover_now().unwrap();
    assert_eq!(
        db.run_view(&auth, &first.id).unwrap().state,
        RunState::Interrupted
    );
    session
}

async fn exercise(client: Client, workspace: WorkspaceId, held: SessionView) {
    let session = client
        .create_session(
            StartSession {
                workspace_id: workspace,
                title: None,
            },
            &request_key(),
        )
        .await
        .unwrap();
    let workspaces = client
        .list_resources(Catalog::Workspaces, None, 1)
        .await
        .unwrap();
    assert_eq!(workspaces.items.len(), 1);
    let continuation = workspaces.next_cursor.unwrap();
    let next = client
        .list_resources(Catalog::Workspaces, Some(&continuation), 1)
        .await
        .unwrap();
    assert_eq!(next.items.len(), 1);
    assert!(next.next_cursor.is_none());
    assert!(workspaces.items[0]["id"].as_str().unwrap() < next.items[0]["id"].as_str().unwrap());
    assert!(matches!(
        client
            .list_resources(Catalog::Runs, Some(&continuation), 1)
            .await,
        Err(Error::Service { status: 400, .. })
    ));
    let key = request_key();
    let req = StartRun {
        session_id: held.id,
        agent: "reviewer".into(),
        input: "test".into(),
        contract_revision: None,
    };
    let before = client
        .list_resources(Catalog::Runs, None, 100)
        .await
        .unwrap()
        .items
        .len();
    let mut codex = req.clone();
    codex.agent = "delegation".into();
    assert!(matches!(
        client.start(codex, &key).await,
        Err(Error::Service { status: 422, .. })
    ));
    assert_eq!(
        client
            .list_resources(Catalog::Runs, None, 100)
            .await
            .unwrap()
            .items
            .len(),
        before
    );
    let handle = client.start(req.clone(), &key).await.unwrap();
    assert_eq!(client.start(req, &key).await.unwrap().id, handle.id);
    let mut stream = handle.stream(Counter::default());
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first.seq.get(), 1);
    let cursor = stream.cursor();
    drop(stream);
    assert_eq!(handle.status().await.unwrap().state, RunState::Queued);
    let waiting = handle.clone();
    let waiter = tokio::spawn(async move { waiting.wait(Duration::from_secs(8)).await });
    tokio::time::sleep(Duration::from_millis(120)).await;
    let final_view = handle.cancel(cursor, &request_key()).await.unwrap();
    assert_eq!(waiter.await.unwrap().unwrap().state, RunState::Cancelled);
    let mut tail = handle.stream(cursor);
    let mut count = 0;
    while let Some(event) = tail.next().await.unwrap() {
        count += 1;
        assert_eq!(event.seq.get(), 1 + count);
    }
    assert_eq!(tail.cursor(), final_view.last_seq);
    assert!(count > 0);
    let beyond = tail.cursor().next().unwrap();
    assert!(matches!(
        handle.stream(beyond).next().await,
        Err(Error::Service { status: 409, .. })
    ));
    let run = client
        .start(
            StartRun {
                session_id: session.id.clone(),
                agent: "reviewer".into(),
                input: "execute".into(),
                contract_revision: None,
            },
            &request_key(),
        )
        .await
        .unwrap();
    let mut stream = run.stream(Counter::default());
    let mut final_message = None;
    while let Some(event) = tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .unwrap()
        .unwrap()
    {
        if event.kind == "message.finalized" && event.data["role"] == "assistant" {
            final_message = Some(event.seq);
        }
    }
    let inspect = run.inspect().await.unwrap();
    assert_eq!(inspect.run.id, run.id);
    assert!(inspect.pinned_revisions.unwrap()["config"].is_string());
    let mut listed = Vec::new();
    let mut page_cursor = None;
    loop {
        let page = client
            .list_resources(Catalog::Runs, page_cursor.as_deref(), 1)
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        listed.push(page.items.into_iter().next().unwrap());
        page_cursor = page.next_cursor;
        if page_cursor.is_none() {
            break;
        }
    }
    assert!(
        listed
            .windows(2)
            .all(|w| w[0]["id"].as_str().unwrap() < w[1]["id"].as_str().unwrap())
    );
    for handle in [&run, &handle] {
        let expected = serde_json::to_value(handle.status().await.unwrap()).unwrap();
        assert!(listed.contains(&expected));
    }
    let seq = final_message.unwrap();
    let key = request_key();
    let fork = client
        .fork_session(&session.id, &run.id, seq, &key)
        .await
        .unwrap();
    assert_eq!(
        client
            .fork_session(&session.id, &run.id, seq, &key)
            .await
            .unwrap(),
        fork
    );
    let id = fork["session_id"].as_str().unwrap().parse().unwrap();
    let export = client.export_session(&id).await.unwrap();
    assert_eq!(export["lineage"]["source_seq"], serde_json::json!(seq));
    assert_eq!(export["turns"].as_array().unwrap().len(), 1);
    assert_eq!(
        run.wait(Duration::from_secs(2)).await.unwrap().state,
        RunState::Succeeded
    );
}

#[tokio::test(flavor = "current_thread")]
async fn embedded_and_http_admission_and_cursor_replay_match() {
    for remote in [false, true] {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let provider = tokio::spawn(async move {
            let (mut socket, _) = server.accept().await.unwrap();
            let mut reader = tokio::io::BufReader::new(&mut socket);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(raw) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = raw.trim().parse::<usize>().unwrap();
                }
            }
            let mut input = vec![0; length];
            reader.read_exact(&mut input).await.unwrap();
            let req: serde_json::Value = serde_json::from_slice(&input).unwrap();
            assert_eq!(
                req["messages"].as_array().unwrap().last().unwrap()["content"],
                "execute"
            );
            let events = concat!(
                r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","content":"done"},"finish_reason":"stop"}]}"#,
                "\n\ndata: [DONE]\n\n"
            );
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",events.len()).as_bytes()).await.unwrap();
        });
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config.toml");
        let toml = include_str!("../../../specification/examples/tenon.toml")
            .replace("127.0.0.1:8080", &addr.to_string());
        let deferred = toml
            .split_once("[agents.reviewer]")
            .unwrap()
            .1
            .replace("model = \"local\"", "model = \"delegated\"")
            .replace("agents.reviewer", "agents.delegation");
        std::fs::write(&config, format!("{toml}\n[agents.delegation]{deferred}")).unwrap();
        let home = temp.path().join("home");
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let workspace = Store::open(&home)
            .unwrap()
            .register_workspace(&root, "Example")
            .unwrap()
            .id;
        let second = temp.path().join("second");
        std::fs::create_dir(&second).unwrap();
        let other = Store::open(&home)
            .unwrap()
            .register_workspace(&second, "Other")
            .unwrap()
            .id;
        let mut db = Store::open(&home).unwrap();
        let cfg = ConfigRevision::load(&config).unwrap();
        let held = interrupted_session(&mut db, &cfg, workspace.clone());
        let neighbor_held = interrupted_session(&mut db, &cfg, other.clone());
        drop(db);
        let _server;
        let mut remote_origin = None;
        let client = if remote {
            const TOKEN: &str = "test-sdk-token-value-012345678901234567";
            let mut child = Server(
                Command::new(env!("CARGO_BIN_EXE_tenon"))
                    .arg("--home")
                    .arg(&home)
                    .arg("--config")
                    .arg(&config)
                    .args(["serve", "--bind", "127.0.0.1:0"])
                    .env("TENON_API_TOKEN", TOKEN)
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let mut line = String::new();
            BufReader::new(child.0.stderr.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            _server = Some(child);
            let origin = line
                .trim()
                .strip_prefix("Listening on ")
                .expect(&line)
                .to_owned();
            let client = Client::remote(&origin, TOKEN).await.unwrap();
            remote_origin = Some(origin);
            client
        } else {
            _server = None;
            Client::embedded(&home, Some(ConfigRevision::load(&config).unwrap())).unwrap()
        };
        if let Some(origin) = remote_origin {
            scoped_access(&client, &home, &origin, &held, &neighbor_held).await;
        }
        exercise(client, workspace, held).await;
        provider.await.unwrap();
    }
}

async fn scoped_access(
    owner: &Client,
    home: &std::path::Path,
    origin: &str,
    session: &SessionView,
    other_session: &SessionView,
) {
    let call = |args: &[&str]| {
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
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let issue = |workspace: &str, role: &str| {
        call(&[
            "token",
            "issue",
            "--workspace",
            workspace,
            "--role",
            role,
            "--origin",
            origin,
        ])
    };
    let cred = issue(session.workspace_id.as_str(), "viewer");
    let viewer = Client::remote(origin, cred["token"].as_str().unwrap())
        .await
        .unwrap();
    let run = owner
        .start(
            StartRun {
                session_id: session.id.clone(),
                agent: "reviewer".into(),
                input: "scope check".into(),
                contract_revision: None,
            },
            &request_key(),
        )
        .await
        .unwrap();
    let handle = viewer.run(run.id.clone());
    let view = handle.status().await.unwrap();
    let inspected = handle.inspect().await.unwrap();
    assert_eq!(inspected.run.id, run.id);
    let pins = inspected.pinned_revisions.unwrap();
    assert!(pins["config"].is_string());
    assert!(pins.get("chat_turn").is_none());
    assert!(matches!(
        handle.cancel(view.last_seq, &request_key()).await,
        Err(Error::Service { status: 403, .. })
    ));
    let other = issue(other_session.workspace_id.as_str(), "operator");
    let neighbor = Client::remote(origin, other["token"].as_str().unwrap())
        .await
        .unwrap();
    let other_run = neighbor
        .start(
            StartRun {
                session_id: other_session.id.clone(),
                agent: "reviewer".into(),
                input: "neighbor".into(),
                contract_revision: None,
            },
            &request_key(),
        )
        .await
        .unwrap();
    let sibling = owner
        .start(
            StartRun {
                session_id: session.id.clone(),
                agent: "reviewer".into(),
                input: "second visible".into(),
                contract_revision: None,
            },
            &request_key(),
        )
        .await
        .unwrap();
    let page = viewer.list_resources(Catalog::Runs, None, 1).await.unwrap();
    let continuation = page.next_cursor.unwrap();
    let next = viewer
        .list_resources(Catalog::Runs, Some(&continuation), 100)
        .await
        .unwrap();
    assert!(next.next_cursor.is_none());
    let visible: Vec<_> = page
        .items
        .iter()
        .chain(&next.items)
        .map(|r| {
            assert_eq!(r["session_id"], session.id.as_str());
            r["id"].as_str().unwrap()
        })
        .collect();
    assert_eq!(visible.len(), 3);
    assert!(visible.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(visible.contains(&run.id.as_str()) && visible.contains(&sibling.id.as_str()));
    let neighbors = neighbor
        .list_resources(Catalog::Runs, None, 100)
        .await
        .unwrap();
    assert_eq!(neighbors.items.len(), 2);
    assert!(
        neighbors
            .items
            .iter()
            .all(|r| r["session_id"] == other_session.id.as_str())
    );
    assert!(
        neighbors
            .items
            .iter()
            .any(|r| r["id"] == other_run.id.as_str())
    );
    for other_scope in [&neighbor, owner] {
        assert!(matches!(
            other_scope
                .list_resources(Catalog::Runs, Some(&continuation), 1)
                .await,
            Err(Error::Service { status: 400, .. })
        ));
    }
    assert!(matches!(
        viewer.list_resources(Catalog::Workspaces, None, 50).await,
        Err(Error::Service { status: 403, .. })
    ));
    let foreign = neighbor.run(run.id.clone());
    assert!(matches!(
        foreign.status().await,
        Err(Error::Service { status: 404, .. })
    ));
    assert!(matches!(
        foreign.inspect().await,
        Err(Error::Service { status: 404, .. })
    ));
    let mut stream = handle.stream(Counter::default());
    assert!(stream.next().await.unwrap().is_some());
    call(&["token", "revoke", cred["id"].as_str().unwrap()]);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .unwrap(),
        Err(Error::Service { status: 401, .. })
    ));
    let operator = issue(session.workspace_id.as_str(), "operator");
    let client = Client::remote(origin, operator["token"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        client
            .run(run.id.clone())
            .cancel(view.last_seq, &request_key())
            .await
            .unwrap()
            .state,
        RunState::Cancelled
    );
}

#[tokio::test]
async fn unclaimed_legacy_codex_session_fails_after_restart_without_dispatch() {
    use tenon_runtime::runs::Authority;
    use tenon_store::runs::Admission;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.toml");
    std::fs::write(
        &path,
        include_str!("../../../specification/examples/tenon.toml")
            .replace("model = \"local\"", "model = \"delegated\""),
    )
    .unwrap();
    let cfg = ConfigRevision::load(&path).unwrap();
    let root = temp.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let home = temp.path().join("home");
    let mut db = Store::open(&home).unwrap();
    let workspace = db.register_workspace(&root, "test").unwrap();
    let owner = Authority::local(&db).unwrap();
    let session = db
        .create_managed_session(
            &owner,
            StartSession {
                workspace_id: workspace.id,
                title: None,
            },
            &request_key(),
        )
        .unwrap();
    let legacy = db
        .admit_run(
            &owner,
            StartRun {
                session_id: session.id,
                agent: "reviewer".into(),
                input: "legacy".into(),
                contract_revision: None,
            },
            &request_key(),
            Admission {
                config_revision: cfg.revision(),
                agent_profile: br#"{"model":"delegated"}"#,
                model_profile: br#"{"kind":"codex"}"#,
                max_queued: 1,
                max_input_bytes: 128,
            },
        )
        .unwrap();
    drop(db);
    let db = std::sync::Arc::new(std::sync::Mutex::new(Store::open(&home).unwrap()));
    let view = tenon_runtime::worker::run_one(db.clone(), path, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.id, legacy.id);
    assert_eq!(view.state, RunState::Failed);
    let db = db.lock().unwrap();
    let events = db
        .events_after(&legacy.id, Counter::default(), 100)
        .unwrap();
    assert_eq!(
        events.last().unwrap().data["reason"],
        "session_provider_unsupported"
    );
    assert!(
        events
            .iter()
            .all(|e| e.effect_id.is_none() && e.kind != "effect.transition")
    );
}
