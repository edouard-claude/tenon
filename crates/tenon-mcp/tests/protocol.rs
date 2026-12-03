use serde_json::{Map, Value, json};
use tenon_mcp::{Error, Limits, RunCommand, RunService, Server, ServiceError, Tool, VERSION};
use tokio::io::BufReader;

#[derive(Default)]
struct Host(usize);
impl RunService for &mut Host {
    async fn execute(&mut self, _: RunCommand) -> Result<Map<String, Value>, ServiceError> {
        self.0 += 1;
        Err(ServiceError::Denied)
    }
}

fn req(id: usize, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}
fn init(id: usize, version: &str) -> Value {
    req(
        id,
        "initialize",
        json!({"protocolVersion":version,"capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}),
    )
}
fn output(bytes: &[u8]) -> Vec<Value> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn handshake_and_authority_precede_service_invocation() {
    let mut host = Host::default();
    let mut server = Server::new(&mut host, [Tool::Status], 1, Limits::default()).unwrap();
    let call =
        json!({"name":"tenon.run.status","arguments":{"run_id":"run_00000000000000000000000000"}});
    let mut input = Vec::new();
    for message in [
        req(1, "tools/call", call.clone()),
        init(2, "next-version"),
        req(3, "tools/list", json!({})),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        req(4, "tools/list", json!({})),
        req(5, "tools/list", json!({"cursor":"unknown"})),
        req(
            6,
            "tools/call",
            json!({"name":"tenon.run.start","arguments":{}}),
        ),
        req(
            7,
            "tools/call",
            json!({"name":"tenon.run.status","arguments":{"run_id":"run_00000000000000000000000000","principal":"admin"}}),
        ),
        req(8, "tools/call", call.clone()),
        req(8, "tools/call", call),
        json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"tenon.run.status","arguments":{"run_id":"run_00000000000000000000000000"}}}),
    ] {
        input.extend(serde_json::to_vec(&message).unwrap());
        input.push(b'\n');
    }
    let mut out = Vec::new();
    server
        .serve(BufReader::new(input.as_slice()), &mut out)
        .await
        .unwrap();
    let replies = output(&out);
    assert_eq!(replies.len(), 9);
    assert_eq!(replies[0]["error"]["code"], -32002);
    assert_eq!(replies[1]["result"]["protocolVersion"], VERSION);
    assert_eq!(replies[2]["error"]["code"], -32002);
    assert_eq!(replies[3]["result"]["tools"].as_array().unwrap().len(), 1);
    for reply in &replies[4..7] {
        assert_eq!(reply["error"]["code"], -32602);
    }
    assert_eq!(replies[7]["result"]["isError"], true);
    assert_eq!(replies[8]["error"]["code"], -32600);
    assert_eq!(host.0, 1);
}

#[tokio::test]
async fn rejects_duplicate_json_keys_batches_and_oversize_frames() {
    let mut host = Host::default();
    let mut server = Server::new(
        &mut host,
        [Tool::Start],
        1,
        Limits {
            frame_bytes: 512,
            ..Limits::default()
        },
    )
    .unwrap();
    let mut bytes = b"{\"id\":1,\"id\":2}\n[]\n".to_vec();
    bytes.extend_from_slice(&[b'a'; 513]);
    let mut out = Vec::new();
    assert!(matches!(
        server
            .serve(BufReader::new(bytes.as_slice()), &mut out)
            .await,
        Err(Error::Limit)
    ));
    let replies = output(&out);
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[1]["error"]["code"], -32600);
    assert_eq!(host.0, 0);
}
