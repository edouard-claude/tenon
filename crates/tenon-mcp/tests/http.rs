use axum::{
    Router,
    body::Bytes,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Map, Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tenon_core::PrincipalId;
use tenon_mcp::{
    Error, Limits, RunCommand, RunService, Server, ServiceError, Tool, VERSION,
    http::{HttpConfig, HttpConnection, HttpCredentials, HttpPeer, http_router},
};
use tokio::{
    net::TcpListener,
    sync::{Notify, oneshot},
    task::JoinHandle,
};

const TOKEN: &str = "synthetic-token-not-for-production";
const OTHER: &str = "another-synthetic-token-not-for-production";
const ID: &str = "actor_00000000000000000000000000";
const RUN: &str = "run_00000000000000000000000000";
struct Host {
    owner: PrincipalId,
    calls: Arc<AtomicUsize>,
    started: Arc<Notify>,
}
impl RunService for Host {
    async fn execute(&mut self, command: RunCommand) -> Result<Map<String, Value>, ServiceError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        match command {
            RunCommand::Status { run_id } => Ok(json!({"id":run_id,"owner":self.owner})
                .as_object()
                .unwrap()
                .clone()),
            RunCommand::Start { .. } => Err(ServiceError::Denied),
            RunCommand::Cancel { .. } => {
                self.started.notify_one();
                std::future::pending().await
            }
        }
    }
}

struct Fixture {
    url: Url,
    server: JoinHandle<()>,
    credentials: HttpCredentials,
    calls: Arc<AtomicUsize>,
    started: Arc<Notify>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}
impl Fixture {
    async fn start(ttl: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let url = Url::parse(&format!("{base}/mcp")).unwrap();
        let credentials = HttpCredentials::default();
        credentials.grant(TOKEN, ID.parse().unwrap()).unwrap();
        credentials
            .grant(OTHER, "actor_00000000000000000000000001".parse().unwrap())
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let started = Arc::new(Notify::new());
        let signal = started.clone();
        let router = http_router(
            HttpConfig {
                public_origin: base,
                session_ttl: ttl,
                max_sessions: 8,
                max_concurrent_requests: 2,
                limits: Limits::default(),
            },
            credentials.clone(),
            move |owner| {
                Server::new(
                    Host {
                        owner: owner.clone(),
                        calls: count.clone(),
                        started: signal.clone(),
                    },
                    [Tool::Cancel, Tool::Status],
                    1,
                    Limits::default(),
                )
            },
        )
        .unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            url,
            server,
            credentials,
            calls,
            started,
        }
    }
    fn post(&self, client: &Client, token: &str, msg: Value) -> RequestBuilder {
        client
            .post(self.url.clone())
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .body(msg.to_string())
    }
    async fn init(&self, client: &Client) -> String {
        let response=self.post(client,TOKEN,json!({"jsonrpc":"2.0","id":"1","method":"initialize","params":{"protocolVersion":VERSION,"clientInfo":{"name":"independent","version":"1"},"capabilities":{}}})).send().await.unwrap();
        assert_eq!(response.status(), 200);
        response.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .into()
    }
    fn peer(&self) -> HttpConnection {
        HttpConnection {
            name: "remote".into(),
            endpoint: self.url.clone(),
            bearer: TOKEN.into(),
            limits: Limits::default(),
        }
    }
}

#[tokio::test]
async fn negotiates_lists_pages_calls_scoped_service_and_cancels_transport() {
    let fixture = Fixture::start(Duration::from_secs(30)).await;
    let mut peer = HttpPeer::connect(fixture.peer()).await.unwrap();
    let list = peer.discover().await.unwrap().clone();
    assert_eq!(list.len(), 2);
    let status = &list["remote:tenon.run.status"];
    let arguments = json!({"run_id":RUN}).as_object().unwrap().clone();
    let answer = peer
        .call(
            &status.qualified_name,
            &status.revision,
            arguments.clone(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(answer["structuredContent"]["owner"], ID);
    assert!(matches!(
        peer.call(&status.qualified_name, "different", arguments.clone(), None)
            .await,
        Err(Error::StaleDescriptor)
    ));
    let cancel = &list["remote:tenon.run.cancel"];
    let (tx, rx) = oneshot::channel();
    let started = fixture.started.clone();
    let signal = tokio::spawn(async move {
        started.notified().await;
        tx.send(()).unwrap();
    });
    let args = json!({"run_id":RUN,"expected_seq":"1","idempotency_key":"a".repeat(24)})
        .as_object()
        .unwrap()
        .clone();
    assert!(matches!(
        peer.call(&cancel.qualified_name, &cancel.revision, args, Some(rx))
            .await,
        Err(Error::OutcomeUnknown)
    ));
    signal.await.unwrap();
    assert_eq!(fixture.calls.load(Ordering::Relaxed), 2);
    peer.shutdown().await.unwrap();
}

#[tokio::test]
async fn validates_origin_host_principal_session_version_and_revocation() {
    let fixture = Fixture::start(Duration::from_secs(30)).await;
    let client = Client::builder().no_proxy().build().unwrap();
    let msg = json!({"jsonrpc":"2.0","id":"2","method":"tools/list","params":{}});
    let session = fixture.init(&client).await;
    let request = |token: &str| {
        fixture
            .post(&client, token, msg.clone())
            .header("mcp-session-id", &session)
            .header("mcp-protocol-version", VERSION)
    };
    for (request, code) in [
        (request("wrong"), 401),
        (request(OTHER), 404),
        (request(TOKEN).header("Origin", "https://foreign.test"), 403),
        (request(TOKEN).header("Host", "foreign.test"), 403),
        (request(TOKEN).header("Cookie", "session=mixed"), 403),
        (
            fixture
                .post(&client, TOKEN, msg.clone())
                .header("mcp-session-id", &session)
                .header("mcp-protocol-version", "2024-11-05"),
            400,
        ),
        (
            fixture
                .post(&client, TOKEN, msg.clone())
                .header("mcp-session-id", &session),
            400,
        ),
        (fixture.post(&client, TOKEN, msg.clone()), 400),
        (
            client
                .get(fixture.url.clone())
                .bearer_auth(TOKEN)
                .header("mcp-session-id", &session)
                .header("mcp-protocol-version", VERSION),
            405,
        ),
    ] {
        assert_eq!(request.send().await.unwrap().status(), code);
    }
    let ready = fixture
        .post(
            &client,
            TOKEN,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .header("mcp-session-id", &session)
        .header("mcp-protocol-version", VERSION)
        .send()
        .await
        .unwrap();
    assert_eq!(ready.status(), 202);
    assert!(ready.bytes().await.unwrap().is_empty());
    assert_eq!(request(TOKEN).send().await.unwrap().status(), 200);
    fixture.credentials.revoke(TOKEN).unwrap();
    assert_eq!(request(TOKEN).send().await.unwrap().status(), 401);
    assert_eq!(fixture.calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn expired_session_is_not_reused_and_read_discovery_can_reinitialize() {
    let fixture = Fixture::start(Duration::from_millis(400)).await;
    let client = Client::builder().no_proxy().build().unwrap();
    let expired = fixture.init(&client).await;
    let mut peer = HttpPeer::connect(fixture.peer()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(425)).await;
    let status = fixture
        .post(
            &client,
            TOKEN,
            json!({"jsonrpc":"2.0","id":"2","method":"ping"}),
        )
        .header("mcp-session-id", expired)
        .header("mcp-protocol-version", VERSION)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 404);
    assert_eq!(peer.discover().await.unwrap().len(), 2);
    peer.shutdown().await.unwrap();
    assert_eq!(fixture.calls.load(Ordering::Relaxed), 0);
}

// Independent HTTP peer emitting SSE, with an interrupted stream after call dispatch.
async fn external(headers: HeaderMap, bytes: Bytes) -> Response {
    let msg: Value = serde_json::from_slice(&bytes).unwrap();
    if msg["method"] == "notifications/initialized" {
        return StatusCode::ACCEPTED.into_response();
    }
    let result = match msg["method"].as_str().unwrap() {
        "initialize" => {
            json!({"protocolVersion":VERSION,"capabilities":{"tools":{}},"serverInfo":{"name":"external","version":"1"}})
        }
        "tools/list" => {
            assert_eq!(headers["mcp-protocol-version"], VERSION);
            json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]})
        }
        "tools/call" => {
            return ([("content-type", "text/event-stream")], ": keepalive\n\n").into_response();
        }
        _ => panic!(),
    };
    assert!(
        headers["accept"]
            .to_str()
            .unwrap()
            .contains("text/event-stream")
    );
    let data = json!({"jsonrpc":"2.0","id":msg["id"],"result":result});
    (
        [("content-type", "text/event-stream")],
        format!(
            "id: prime\r\ndata:\r\n\r\n: heartbeat\r\n\r\nevent: message\r\ndata: {data}\r\n\r\n"
        ),
    )
        .into_response()
}

#[tokio::test]
async fn supports_independent_sse_peer_and_quarantines_lost_reply() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Url::parse(&format!("http://{}/mcp", listener.local_addr().unwrap())).unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/mcp", post(external)))
            .await
            .unwrap();
    });
    let mut peer = HttpPeer::connect(HttpConnection {
        name: "sse".into(),
        endpoint,
        bearer: TOKEN.into(),
        limits: Limits::default(),
    })
    .await
    .unwrap();
    let tool = peer.discover().await.unwrap()["sse:echo"].clone();
    assert!(matches!(
        peer.call(&tool.qualified_name, &tool.revision, Map::new(), None)
            .await,
        Err(Error::OutcomeUnknown)
    ));
    task.abort();
}
