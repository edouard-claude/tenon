use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tenon_runtime::config::ConfigRevision;
use tenon_sdk::{
    Client, Counter, Error, RunState, StartRun, StartSession, WorkspaceId, request_key,
};
use tenon_store::Store;

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn exercise(client: Client, workspace: WorkspaceId) {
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
    let key = request_key();
    let req = StartRun {
        session_id: session.id,
        agent: "reviewer".into(),
        input: "test".into(),
        contract_revision: None,
    };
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
}

#[tokio::test(flavor = "current_thread")]
async fn embedded_and_http_admission_and_cursor_replay_match() {
    let config = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../specification/examples/tenon.toml"
    ));
    for remote in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let workspace = Store::open(&home)
            .unwrap()
            .register_workspace(&root, "Example")
            .unwrap()
            .id;
        let _server;
        let client = if remote {
            const TOKEN: &str = "test-sdk-token-value-012345678901234567";
            let mut child = Server(
                Command::new(env!("CARGO_BIN_EXE_tenon"))
                    .arg("--home")
                    .arg(&home)
                    .arg("--config")
                    .arg(config)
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
            Client::remote(
                line.trim().strip_prefix("Listening on ").expect(&line),
                TOKEN,
            )
            .await
            .unwrap()
        } else {
            _server = None;
            Client::embedded(&home, Some(ConfigRevision::load(config).unwrap())).unwrap()
        };
        exercise(client, workspace).await;
    }
}
