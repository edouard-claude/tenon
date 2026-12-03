use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
    time::Duration,
};
use tenon_sdk::{StartSession, operator::Operator, request_key};
use tenon_store::Store;

const TOKEN: &str = "fixture-owner-credential-for-tui-12345";
#[test]
fn real_pty_restores_termios_on_quit_signal_and_disconnect() {
    assert!(
        Command::new("python3")
            .args([
                "-c",
                include_str!("tui_pty.py"),
                env!("CARGO_BIN_EXE_tenon")
            ])
            .env("TENON_API_TOKEN", TOKEN)
            .status()
            .unwrap()
            .success()
    );
}
struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn batch_mode_detaches_and_operator_forks_exactly_once() {
    use std::{fs, net::TcpListener, thread};
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    fs::create_dir(&project).unwrap();
    let ws = Store::open(&home)
        .unwrap()
        .register_workspace(&project, "test")
        .unwrap()
        .id;
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = provider.local_addr().unwrap();
    let (sent, arrived) = std::sync::mpsc::channel();
    let (release, ready) = std::sync::mpsc::channel();
    let model = thread::spawn(move || {
        use std::io::Read;
        let (mut conn, _) = provider.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
        let mut reader = BufReader::new(&mut conn);
        let mut len = 0;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = value.trim().parse().unwrap();
            }
        }
        reader.read_exact(&mut vec![0; len]).unwrap();
        let first = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n";
        let last = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" there\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        write!(conn,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{first}",first.len()+last.len()).unwrap();
        conn.flush().unwrap();
        sent.send(()).unwrap();
        ready.recv_timeout(Duration::from_secs(8)).unwrap();
        write!(conn, "{last}").unwrap();
    });
    let config = tmp.path().join("config.toml");
    fs::write(
        &config,
        include_str!("../../../specification/examples/tenon.toml")
            .replace("http://127.0.0.1:8080/v1", &format!("http://{addr}/v1")),
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_tenon");
    let mut server = Server(
        Command::new(bin)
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
    let mut banner = String::new();
    BufReader::new(server.0.stderr.take().unwrap())
        .read_line(&mut banner)
        .unwrap();
    let origin = banner.trim().strip_prefix("Listening on ").expect(&banner);
    let api = Operator::connect(origin, TOKEN).await.unwrap();
    let s = api
        .runs
        .create_session(
            StartSession {
                workspace_id: ws,
                title: Some("test".into()),
            },
            &request_key(),
        )
        .await
        .unwrap();
    let mut tui = Command::new(bin)
        .args([
            "tui",
            "--batch",
            "--detach",
            "--session",
            s.id.as_str(),
            "--origin",
            origin,
        ])
        .env("TENON_API_TOKEN", TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    write!(
        tui.stdin.take().unwrap(),
        "/models\n/model local\nquestion\n/quit\n"
    )
    .unwrap();
    let output = tui.wait_with_output().unwrap();
    assert!(output.status.success());
    let output = String::from_utf8(output.stdout).unwrap();
    let id = output
        .split_whitespace()
        .find(|s| s.starts_with("run_"))
        .unwrap()
        .parse()
        .unwrap();
    arrived.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut partial = None;
    for _ in 0..30 {
        partial = api.preview(&id).await.unwrap();
        if partial.as_ref().is_some_and(|v| v.text == "hello") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(partial.unwrap().text, "hello");
    release.send(()).unwrap();
    model.join().unwrap();
    let view = api
        .runs
        .run(id.clone())
        .wait(Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        api.session(&s.id).await.unwrap()["turns"][0]["assistant"],
        "hello there"
    );
    assert!(api.preview(&id).await.unwrap().is_none());
    let key = request_key();
    let fork = api.fork(&s.id, &id, view.last_seq, &key).await.unwrap();
    assert_eq!(
        api.fork(&s.id, &id, view.last_seq, &key).await.unwrap(),
        fork
    );
    let child = api
        .session(&fork["session_id"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap();
    assert_eq!(child["managed"], true);
    let attached = terminal_commands(origin, id.as_str(), "/inspect\n/history\n/fork\n/quit\n");
    assert!(
        attached.status.success(),
        "{}",
        String::from_utf8_lossy(&attached.stderr)
    );
    let output = String::from_utf8(attached.stdout).unwrap();
    assert!(
        output.contains("Pinned revisions")
            && output.contains(id.as_str())
            && output.contains("hello there")
    );
    let forked = output
        .lines()
        .find_map(|line| line.strip_prefix("Fork "))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        api.session(&forked).await.unwrap()["lineage"]["source_run"],
        id.as_str()
    );
}

fn terminal_commands(origin: &str, run: &str, input: &str) -> std::process::Output {
    let mut terminal = Command::new(env!("CARGO_BIN_EXE_tenon"))
        .args(["tui", "--batch", "--origin", origin, "--run", run])
        .env("TENON_API_TOKEN", TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    terminal
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    terminal.wait_with_output().unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn terminal_decisions_require_the_displayed_seal_and_input() {
    use tenon_runtime::workflow::SessionLaunch;
    use tenon_store::definitions::WorkflowDefinition;
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let plugin =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/echo");
    let install = Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(home.path())
        .args(["plugin", "install"])
        .arg(plugin)
        .output()
        .unwrap();
    assert!(
        install.status.success(),
        "{}",
        String::from_utf8_lossy(&install.stderr)
    );
    let mut db = Store::open(home.path()).unwrap();
    let revision = db.plugin_revision("echo", None).unwrap().revision;
    db.set_plugin_active("echo", &revision, true).unwrap();
    let ws = db.register_workspace(root.path(), "terminal").unwrap().id;
    let graph = serde_json::json!({"version":1,"id":"terminal","max_parallel":1,"edges":[],"nodes":[
        {"id":"echo","kind":"tool","target":format!("echo/echo@{revision}"),"inputs":{"message":{"literal":"operator-reviewed\u{202e}"}}}
    ]});
    let def = WorkflowDefinition::parse(&serde_json::to_vec(&graph).unwrap()).unwrap();
    db.publish_workflow(&def, None).unwrap();
    drop(db);
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_tenon"))
            .arg("--home")
            .arg(home.path())
            .args(["serve", "--bind", "127.0.0.1:0"])
            .env_remove("TENON_CONFIG")
            .env("TENON_API_TOKEN", TOKEN)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(server.0.stderr.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let origin = line.trim().strip_prefix("Listening on ").expect(&line);
    let api = Operator::connect(origin, TOKEN).await.unwrap();
    let session = api
        .runs
        .create_session(
            StartSession {
                workspace_id: ws,
                title: None,
            },
            &request_key(),
        )
        .await
        .unwrap();
    for decision in ["grant", "deny", "cancel"] {
        let handle = api
            .runs
            .start_workflow(
                "terminal",
                SessionLaunch {
                    session_id: session.id.clone(),
                    revision: def.revision().to_owned(),
                    inputs: Default::default(),
                },
                &request_key(),
            )
            .await
            .unwrap();
        let id = handle.status().await.unwrap().id;
        let run = id.as_str();
        let proposal = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let Some(pending) = api.approval(&id).await.unwrap() {
                    break pending;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        let seal = proposal["seal"].as_str().unwrap();
        if decision == "cancel" {
            use tenon_store::plugin_effects::{ApprovalChoice, ApproveRequest};
            let grant = ApproveRequest {
                expected_seq: serde_json::from_value(proposal["expected_seq"].clone()).unwrap(),
                approval_id: proposal["approval_id"].as_str().unwrap().to_owned(),
                seal: seal.to_owned(),
                decision: ApprovalChoice::Grant,
            };
            handle
                .cancel(grant.expected_seq, &request_key())
                .await
                .unwrap();
            assert!(matches!(
                api.decide(&id, &grant, &request_key()).await,
                Err(tenon_sdk::Error::Service { status: 409, .. })
            ));
            assert!(api.approval(&id).await.unwrap().is_none());
            continue;
        }
        let unseen = terminal_commands(origin, run, &format!("/{decision} {seal}\n"));
        assert_eq!(unseen.status.code(), Some(2));
        let wrong = terminal_commands(origin, run, &format!("/approval\n/{decision} wrong\n"));
        assert_eq!(wrong.status.code(), Some(2));
        assert_eq!(api.approval(&id).await.unwrap().unwrap()["seal"], seal);
        let exact = terminal_commands(
            origin,
            run,
            &format!("/approval\n/{decision} {seal}\n/quit\n"),
        );
        assert!(
            exact.status.success(),
            "{}",
            String::from_utf8_lossy(&exact.stderr)
        );
        let text = String::from_utf8(exact.stdout).unwrap();
        assert!(text.contains("operator-reviewed\\u202e") && text.contains(seal));
        assert!(api.approval(&id).await.unwrap().is_none());
    }
}
