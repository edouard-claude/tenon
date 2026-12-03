use super::*;
use serde_json::Value;
use tenon_core::{Counter, RunId};
use tenon_protocol::Event;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpSocket, TcpStream},
    time::{sleep, timeout},
};

const TOKEN: &str = "sse-fixture-bearer-credential-0123456789";
const ID: &str = "run_00000000000000000000000001";

fn append(store: &mut Store, seq: u64, kind: &str, data: Value) {
    let event: Event = serde_json::from_value(json!({
        "version":1,"run_id":ID,"seq":seq.to_string(),"generation":"0",
        "kind":kind,"at":"2026-12-03T00:00:00Z","data":data
    }))
    .unwrap();
    store.append(&event, Counter::default()).unwrap();
}

struct Fixture {
    _home: tempfile::TempDir,
    api: Api,
    addr: SocketAddr,
    stop: watch::Sender<bool>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

impl Fixture {
    async fn start(records: u64, evidence_count: usize) -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let principal = store.owner_id().unwrap();
        let proof = store
            .put_artifact("text/plain", b"fixture evidence")
            .unwrap()
            .digest;
        append(
            &mut store,
            1,
            "run.transition",
            json!({"from":null,"to":"queued","reason":"admitted","pinned_revisions":{"workflow":proof}}),
        );
        let refs = vec![proof.clone(); evidence_count];
        for seq in 2..=records {
            append(
                &mut store,
                seq,
                "verification.result",
                json!({
                    "contract_revision":proof,"verifier_revision":proof,"candidate_ref":proof,
                    "correction_ordinal":"0","criteria":[{"criterion_id":"ready","status":"pass","evidence_refs":refs}]
                }),
            );
        }
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_send_buffer_size(8192).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(16).unwrap();
        let addr = listener.local_addr().unwrap();
        let api = Api(Arc::new(ServerState {
            workspace_roots: vec![],
            live: Default::default(),
            home: home.path().into(),
            store: Arc::new(Mutex::new(store)),
            port: addr.port(),
            sessions: Default::default(),
            principal,
            token_hash: Sha256::digest(TOKEN).into(),
            authority: addr.to_string(),
            scheme: "http",
            localhost: None,
            body_limit: BODY_LIMIT,
            db_slots: Arc::new(Semaphore::new(8)),
            stream_slots: Arc::new(Semaphore::new(1)),
            config: Default::default(),
        }));
        let app = router(api.clone(), Router::new());
        let (stop, mut shutdown) = watch::channel(false);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.unwrap();
                        tokio::spawn(serve_socket(socket, app.clone(), shutdown.clone()));
                    }
                }
            }
        });
        Self {
            _home: home,
            api,
            addr,
            stop,
        }
    }

    async fn stream(&self, cursor: u64) -> (String, BufReader<TcpStream>) {
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(8192).unwrap();
        let mut socket = socket.connect(self.addr).await.unwrap();
        socket.write_all(format!(
            "GET /v1/runs/{ID}/events HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\nLast-Event-ID: {cursor}\r\nConnection: close\r\n\r\n", self.addr
        ).as_bytes()).await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        (headers, reader)
    }

    async fn handle(&self) -> tenon_sdk::RunHandle {
        tenon_sdk::Client::remote(&format!("http://{}", self.addr), TOKEN)
            .await
            .unwrap()
            .run(ID.parse().unwrap())
    }

    fn finish(&self, seq: u64) {
        let mut db = self.api.0.store.lock().unwrap();
        append(
            &mut db,
            seq,
            "run.transition",
            json!({"from":"queued","to":"cancelling","reason":"cancel_requested"}),
        );
        append(
            &mut db,
            seq + 1,
            "run.transition",
            json!({"from":"cancelling","to":"cancelled","reason":"cancelled"}),
        );
    }
}

#[tokio::test]
async fn expired_sse_cursor_links_a_snapshot_and_keeps_authoritative_history() {
    let high = runs::REPLAY_WINDOW + 2;
    let fixture = Fixture::start(high, 1).await;
    let (headers, mut body) = fixture.stream(1).await;
    let snapshot = format!("/v1/runs/{ID}");
    assert!(headers.starts_with("HTTP/1.1 410"));
    assert!(headers.contains(&format!("link: <{snapshot}>; rel=\"snapshot\"")));
    assert!(headers.contains("content-type: application/json"));
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await.unwrap();
    let problem: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(problem["code"], "cursor_expired");
    assert_eq!(problem["details"]["snapshot"], snapshot);
    let handle = fixture.handle().await;
    let view = handle.status().await.unwrap();
    assert_eq!(view.last_seq.get(), high);
    // The exact lower bound remains eligible, while complete history remains available locally.
    let mut retained = handle.stream("2".to_owned().try_into().unwrap());
    assert_eq!(retained.next().await.unwrap().unwrap().seq.get(), 3);
    drop(retained);
    {
        let db = fixture.api.0.store.lock().unwrap();
        let history = db
            .events_after(&ID.parse::<RunId>().unwrap(), Counter::default(), 1000)
            .unwrap();
        assert_eq!(history.len() as u64, high);
        assert_eq!(history.first().unwrap().seq.get(), 1);
    }
    fixture.finish(high + 1);
    timeout(Duration::from_secs(12), async {
        // Disconnect propagation can be asynchronous at the TCP boundary.
        while fixture.api.0.stream_slots.available_permits() == 0 {
            sleep(Duration::from_millis(10)).await;
        }
        let mut tail = handle.stream(view.last_seq);
        for expected in [high + 1, high + 2] {
            assert_eq!(tail.next().await.unwrap().unwrap().seq.get(), expected);
        }
        assert!(tail.next().await.unwrap().is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stalled_tcp_subscriber_is_evicted_and_resumes_after_its_last_delivered_frame() {
    // Over 2 MiB of durable frames against small kernel buffers on both ends.
    let records = 72;
    let fixture = Fixture::start(records, 512).await;
    fixture.finish(records + 1);
    let (headers, mut stalled) = fixture.stream(0).await;
    assert!(headers.starts_with("HTTP/1.1 200"));
    // Read the first complete durable frame; then leave the socket open without draining.
    let mut frame = String::new();
    while !frame.ends_with("\n\n") {
        assert!(stalled.read_line(&mut frame).await.unwrap() > 0);
    }
    let cursor = frame
        .lines()
        .find_map(|line| line.strip_prefix("id: "))
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert_eq!(cursor, 1);
    let high = records + 2;
    assert!(fixture.stream(high).await.0.starts_with("HTTP/1.1 429"));
    timeout(socket::WRITE_TIMEOUT + Duration::from_secs(6), async {
        loop {
            let (head, _) = fixture.stream(high).await;
            if head.starts_with("HTTP/1.1 200") {
                break;
            }
            assert!(head.starts_with("HTTP/1.1 429"));
            sleep(Duration::from_millis(80)).await;
        }
    })
    .await
    .expect("the stalled transport retained its only stream permit");
    // Once the server has evicted the connection, drained bytes cannot contain the terminal frame.
    let mut remainder = Vec::new();
    let drain = timeout(Duration::from_secs(5), stalled.read_to_end(&mut remainder))
        .await
        .unwrap();
    if let Err(err) = drain {
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionReset);
    }
    let terminal_id = format!("id: {high}\n");
    assert!(
        !remainder
            .windows(terminal_id.len())
            .any(|s| s == terminal_id.as_bytes())
    );
    let handle = fixture.handle().await;
    let mut resumed = handle.stream(cursor.to_string().try_into().unwrap());
    timeout(Duration::from_secs(15), async {
        for seq in cursor + 1..=high {
            let delivered = resumed.next().await.unwrap().unwrap();
            assert_eq!(delivered.seq.get(), seq);
        }
        assert!(resumed.next().await.unwrap().is_none());
    })
    .await
    .expect("a draining subscriber should read the contiguous terminal suffix");
}
