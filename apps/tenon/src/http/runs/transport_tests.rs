//! Process-level race tests using the production HTTP server, worker and SSE client.
use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tenon_core::{Counter, WorkspaceId};
use tenon_protocol::{Event, RunState};
use tenon_runtime::config::ConfigRevision;
use tenon_sdk::{RunHandle, StartRun, StartSession, operator::Operator, request_key};
use tenon_store::Store;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::timeout,
};

const TOKEN: &str = "integration-runtime-race-owner-0123456789";
const TIME: Duration = Duration::from_secs(10);
static EXIT_BEFORE_FRAME: AtomicBool = AtomicBool::new(false);

pub(super) fn before_notification(event: &Event) {
    if EXIT_BEFORE_FRAME.load(Ordering::Relaxed)
        && event.kind == "message.finalized"
        && event.data["role"] == "assistant"
    {
        std::process::exit(86);
    }
}

#[test]
fn child_server() {
    let Some(root) = std::env::var_os("TENON_TEST_TRANSPORT_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    EXIT_BEFORE_FRAME.store(
        std::env::var_os("TENON_TEST_EXIT_BEFORE_FRAME").is_some(),
        Ordering::Relaxed,
    );
    let cfg = ConfigRevision::load(&root.join("config.toml")).unwrap();
    super::super::serve(
        &root.join("home"),
        Some("127.0.0.1:0".parse().unwrap()),
        Some(cfg),
        vec![],
        vec![],
    )
    .unwrap();
}

struct Server {
    child: Child,
    origin: String,
}
impl Server {
    fn start(root: &Path, crash: bool) -> Self {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "http::runs::transport_tests::child_server",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("TENON_TEST_TRANSPORT_ROOT", root)
        .env("TENON_API_TOKEN", TOKEN)
        .env_remove("TENON_TEST_EXIT_BEFORE_FRAME")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
        if crash {
            cmd.env("TENON_TEST_EXIT_BEFORE_FRAME", "1");
        }
        let mut child = cmd.spawn().unwrap();
        let mut banner = String::new();
        BufReader::new(child.stderr.take().unwrap())
            .read_line(&mut banner)
            .unwrap();
        let origin = banner
            .trim()
            .strip_prefix("Listening on ")
            .expect(&banner)
            .into();
        Self { child, origin }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Fixture {
    root: tempfile::TempDir,
    workspace: WorkspaceId,
    requests: mpsc::Receiver<TcpStream>,
    count: Arc<AtomicUsize>,
    listener: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.listener.abort();
    }
}
impl Fixture {
    async fn new() -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        let (send, requests) = mpsc::channel(8);
        let listener = tokio::spawn(async move {
            while let Ok((mut stream, _)) = socket.accept().await {
                let mut r = tokio::io::BufReader::new(&mut stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap() == 0 {
                        break;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse::<usize>().unwrap();
                    }
                }
                assert!(length > 0 && length < 1 << 20);
                r.read_exact(&mut vec![0; length]).await.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                if send.send(stream).await.is_err() {
                    break;
                }
            }
        });
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("project");
        fs::create_dir(&path).unwrap();
        let workspace = Store::open(&root.path().join("home"))
            .unwrap()
            .register_workspace(&path, "race")
            .unwrap()
            .id;
        fs::write(
            root.path().join("config.toml"),
            format!(
                r#"version=1
[limits]
max_runs=1
[models.fixture]
kind="mlx"
model="fixture"
endpoint="http://{address}/v1"
[agents.writer]
model="fixture"
instructions="Reply."
[agents.writer.limits]
wall_seconds=30
max_tokens=1024
max_turns=1
"#
            ),
        )
        .unwrap();
        Self {
            root,
            workspace,
            requests,
            count,
            listener,
        }
    }
    async fn run(&self, op: &Operator) -> RunHandle {
        let session = op
            .runs
            .create_session(
                StartSession {
                    workspace_id: self.workspace.clone(),
                    title: None,
                },
                &request_key(),
            )
            .await
            .unwrap();
        op.runs
            .start(
                StartRun {
                    session_id: session.id,
                    agent: "writer".into(),
                    input: "Reply".into(),
                    contract_revision: None,
                },
                &request_key(),
            )
            .await
            .unwrap()
    }
    async fn next(&mut self) -> TcpStream {
        timeout(TIME, self.requests.recv()).await.unwrap().unwrap()
    }
    async fn no_redispatch(&mut self) {
        assert!(
            timeout(Duration::from_millis(650), self.requests.recv())
                .await
                .is_err()
        );
        assert_eq!(self.count.load(Ordering::SeqCst), 1);
    }
}
const HEAD: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
const PART:&[u8]=b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"before\"},\"finish_reason\":null}]}\n\n";
const LAST:&[u8]=b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"after\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

#[tokio::test]
async fn reconnect_after_committed_final_message_before_sse_notification_dispatches_once() {
    let mut f = Fixture::new().await;
    let mut first = Server::start(f.root.path(), true);
    let op = Operator::connect(&first.origin, TOKEN).await.unwrap();
    let run = f.run(&op).await;
    let mut provider = f.next().await;
    let mut stream = run.stream(Counter::default());
    loop {
        let event = timeout(TIME, stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if event.kind == "effect.transition" && event.data["to"] == "dispatching" {
            break;
        }
    }
    provider.write_all(HEAD).await.unwrap();
    provider.write_all(LAST).await.unwrap();
    provider.shutdown().await.unwrap();
    while let Ok(Some(event)) = timeout(TIME, stream.next()).await.unwrap() {
        assert!(!(event.kind == "message.finalized" && event.data["role"] == "assistant"));
    }
    assert_eq!(first.child.wait().unwrap().code(), Some(86));
    let cursor = stream.cursor();
    drop(first);
    let mut original = None;
    for _ in 0..2 {
        let db = timeout(TIME, async {
            loop {
                match Store::open(&f.root.path().join("home")) {
                    Ok(db) => break db,
                    Err(tenon_store::Error::Busy) => {
                        tokio::time::sleep(Duration::from_millis(10)).await
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        })
        .await
        .unwrap();
        db.verify_projections().unwrap();
        assert_eq!(
            db.run_projection(&run.id).unwrap().state,
            Some(RunState::Succeeded)
        );
        drop(db);
        let server = Server::start(f.root.path(), false);
        let op = Operator::connect(&server.origin, TOKEN).await.unwrap();
        let run = op.runs.run(run.id.clone());
        let view = run.status().await.unwrap();
        assert_eq!(view.state, RunState::Succeeded);
        let mut stream = run.stream(cursor);
        let mut replay = vec![];
        while let Some(event) = timeout(TIME, stream.next()).await.unwrap().unwrap() {
            assert_eq!(event.seq.get(), cursor.get() + 1 + replay.len() as u64);
            replay.push(serde_json::to_value(event).unwrap());
        }
        assert_eq!(stream.cursor(), view.last_seq);
        assert_eq!(
            replay
                .iter()
                .filter(|e| e["kind"] == "message.finalized" && e["data"]["role"] == "assistant")
                .count(),
            1
        );
        if let Some(before) = &original {
            assert_eq!(before, &replay);
        } else {
            original = Some(replay);
        }
        f.no_redispatch().await;
        drop(server);
    }
}
#[tokio::test]
async fn cancel_before_worker_claim_and_after_provider_acceptance_fences_late_text_over_http() {
    let mut f = Fixture::new().await;
    let server = Server::start(f.root.path(), false);
    let op = Operator::connect(&server.origin, TOKEN).await.unwrap();
    let active = f.run(&op).await;
    let mut provider = f.next().await;
    provider.write_all(HEAD).await.unwrap();
    provider.write_all(PART).await.unwrap();
    timeout(TIME, async {
        while !op
            .preview(&active.id)
            .await
            .unwrap()
            .is_some_and(|p| p.text == "before")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let next = f.run(&op).await;
    let queued = next.status().await.unwrap();
    assert_eq!(queued.state, RunState::Queued);
    assert_eq!(
        next.cancel(queued.last_seq, &request_key())
            .await
            .unwrap()
            .state,
        RunState::Cancelled
    );
    let current = active.status().await.unwrap();
    assert_eq!(
        active
            .cancel(current.last_seq, &request_key())
            .await
            .unwrap()
            .state,
        RunState::Cancelling
    );
    let _ = provider.write_all(LAST).await;
    let _ = provider.shutdown().await;
    timeout(TIME, async {
        loop {
            assert!(op.preview(&active.id).await.unwrap().is_none());
            if matches!(
                active.status().await.unwrap().state,
                RunState::Cancelled | RunState::BlockedUnknown
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let end = active.status().await.unwrap().last_seq;
    let mut s = active.stream(Counter::default());
    while s.cursor().get() < end.get() {
        let e = timeout(TIME, s.next()).await.unwrap().unwrap().unwrap();
        assert!(!(e.kind == "message.finalized" && e.data["role"] == "assistant"));
    }
    f.no_redispatch().await;
}
