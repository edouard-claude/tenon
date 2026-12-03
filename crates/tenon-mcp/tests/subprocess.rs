//! The integration executable can act as an actual NDJSON child peer.
//! Normal test mode owns the child and exercises operating-system pipes.
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, ffi::OsString, path::PathBuf, time::Duration};
use tenon_mcp::{
    Connection, Error, Limits, Peer, RunCommand, RunService, Server, ServiceError, Tool,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Host;
impl RunService for Host {
    async fn execute(&mut self, cmd: RunCommand) -> Result<Map<String, Value>, ServiceError> {
        match cmd {
            RunCommand::Status { run_id } => Ok(json!({"id":run_id,"state":"queued"})
                .as_object()
                .unwrap()
                .clone()),
            RunCommand::Cancel { .. } => Err(ServiceError::Denied),
            RunCommand::Start { .. } => Err(ServiceError::Unavailable),
        }
    }
}

fn config(mode: &str) -> Connection {
    Connection {
        name: "fixture".into(),
        executable: std::env::current_exe().unwrap(),
        cwd: PathBuf::from("/"),
        args: vec![OsString::from(mode)],
        environment: BTreeMap::new(),
        limits: Limits {
            timeout: Duration::from_secs(2),
            ..Default::default()
        },
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("server") => {
            let mut server =
                Server::new(Host, [Tool::Status, Tool::Cancel], 1, Limits::default()).unwrap();
            server
                .serve(BufReader::new(tokio::io::stdin()), tokio::io::stdout())
                .await
                .unwrap();
        }
        Some(mode @ ("changed" | "hanging" | "bad-id" | "notice")) => external_peer(mode).await,
        _ => tests().await,
    }
}

async fn tests() {
    let mut peer = Peer::connect(config("server")).await.unwrap();
    let catalog = peer.discover().await.unwrap().clone();
    assert_eq!(catalog.len(), 2);
    assert!(!catalog.contains_key("fixture:tenon.run.start"));
    let tool = &catalog["fixture:tenon.run.status"];
    let args = json!({"run_id":"run_00000000000000000000000000"})
        .as_object()
        .unwrap()
        .clone();
    assert!(matches!(
        peer.call(&tool.qualified_name, &tool.revision, Map::new(), None)
            .await,
        Err(Error::Arguments)
    ));
    let (stop, signal) = tokio::sync::oneshot::channel();
    stop.send(()).unwrap();
    assert!(matches!(
        peer.call(
            &tool.qualified_name,
            &tool.revision,
            args.clone(),
            Some(signal)
        )
        .await,
        Err(Error::Cancelled)
    ));
    let answer = peer
        .call(&tool.qualified_name, &tool.revision, args, None)
        .await
        .unwrap();
    assert_eq!(answer["structuredContent"]["state"], "queued");
    let cancel = &catalog["fixture:tenon.run.cancel"];
    let params = json!({"run_id":"run_00000000000000000000000000","expected_seq":"1","idempotency_key":"a".repeat(32)});
    let result = peer
        .call(
            &cancel.qualified_name,
            &cancel.revision,
            params.as_object().unwrap().clone(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(result["isError"], true);
    assert_eq!(result["content"][0]["text"], "denied");
    assert!(!result["structuredContent"].is_object());
    peer.shutdown().await.unwrap();
    assert!(matches!(peer.discover().await, Err(Error::Closed)));

    for mode in ["changed", "notice", "hanging"] {
        let mut config = config(mode);
        if mode == "hanging" {
            config.limits.timeout = Duration::from_millis(400);
        }
        let mut peer = Peer::connect(config).await.unwrap();
        let tool = peer.discover().await.unwrap()["fixture:echo"].clone();
        let error = peer
            .call(&tool.qualified_name, &tool.revision, Map::new(), None)
            .await
            .unwrap_err();
        if mode == "hanging" {
            assert!(matches!(error, Error::OutcomeUnknown));
            assert!(matches!(peer.discover().await, Err(Error::Closed)));
        } else {
            assert!(matches!(error, Error::StaleDescriptor));
        }
        peer.shutdown().await.unwrap();
    }
    assert!(matches!(
        Peer::connect(config("bad-id")).await,
        Err(Error::Protocol)
    ));
}

// Independent handcrafted wire peer, with no Tenon parser, registry or server API.
async fn external_peer(mode: &str) {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut out = tokio::io::stdout();
    let mut lists = 0;
    while let Some(line) = lines.next_line().await.unwrap() {
        let msg: Value = serde_json::from_str(&line).unwrap();
        let method = msg["method"].as_str().unwrap();
        let result = match method {
            "initialize" => {
                json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"fixture","version":"1"}})
            }
            "notifications/initialized" | "notifications/cancelled" => continue,
            "tools/list" => {
                lists += 1;
                if mode == "notice" && lists == 2 {
                    out.write_all(
                        b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n",
                    )
                    .await
                    .unwrap();
                }
                json!({"tools":[{"name":"echo","description":if mode=="changed" && lists>1 {"replacement"}else{"original"},"inputSchema":{"type":"object"}}]})
            }
            "tools/call" if mode == "hanging" => {
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            }
            _ => panic!("unexpected method {method}"),
        };
        let id = if mode == "bad-id" {
            json!("unexpected")
        } else {
            msg["id"].clone()
        };
        let frame = json!({"jsonrpc":"2.0","id":id,"result":result}).to_string();
        out.write_all(frame.as_bytes()).await.unwrap();
        out.write_all(b"\n").await.unwrap();
        out.flush().await.unwrap();
    }
}
