use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    process::{Child, Command, Stdio},
    time::Duration,
};

const CREDENTIAL: &str = "Bearer test-owner-token-01234567890123456789";
const KEY_A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const KEY_B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
const KEY_C: &str = "cccccccc-0000-4000-8000-000000000003";
const KEY_D: &str = "dddddddd-0000-4000-8000-000000000004";
const WF: &str = "/v1/workflows/review";
const LAYOUT: &str = "/v1/workflows/review/layout";
struct Server {
    _dir: tempfile::TempDir,
    child: Child,
    addr: SocketAddr,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
struct Reply {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Value,
}
impl Server {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("server.toml");
        std::fs::write(
            &config,
            format!(
                "{}\n[limits]\nmax_input_bytes = 2048\n",
                include_str!("../../../specification/examples/tenon.toml")
            ),
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_tenon"))
            .arg("--home")
            .arg(dir.path())
            .args(["serve", "--bind", "127.0.0.1:0"])
            .env("TENON_CONFIG", &config)
            .env(
                "TENON_API_TOKEN",
                CREDENTIAL.strip_prefix("Bearer ").unwrap(),
            )
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stderr.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let addr = line
            .trim()
            .strip_prefix("Listening on http://")
            .unwrap_or_else(|| panic!("startup failed: {line}"))
            .parse()
            .unwrap();
        Self {
            _dir: dir,
            child,
            addr,
        }
    }
    fn raw(
        &self,
        method: &str,
        path: &str,
        host: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Reply {
        let mut socket = TcpStream::connect_timeout(&self.addr, Duration::from_secs(4)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let chunked = headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"));
        let mut message =
            format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        if !chunked {
            message.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        for (k, v) in headers {
            message.push_str(&format!("{k}: {v}\r\n"));
        }
        message.push_str("\r\n");
        let mut wire = message.into_bytes();
        if chunked {
            wire.extend_from_slice(format!("{:X}\r\n", body.len()).as_bytes());
            wire.extend_from_slice(body);
            wire.extend_from_slice(b"\r\n0\r\n\r\n");
        } else {
            wire.extend_from_slice(body);
        }
        socket.write_all(&wire).unwrap();
        let mut reader = BufReader::new(socket);
        let mut head = String::new();
        loop {
            let mut line = String::new();
            assert!(
                reader.read_line(&mut line).unwrap() > 0,
                "missing HTTP header: {head:?}"
            );
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let mut lines = head.lines();
        let status = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let headers: BTreeMap<String, String> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
            .collect();
        let size = headers["content-length"].parse::<usize>().unwrap();
        let mut body = vec![0; size];
        reader.read_exact(&mut body).unwrap();
        Reply {
            status,
            headers,
            body: serde_json::from_slice(&body).unwrap(),
        }
    }
    fn get(&self, path: &str) -> Reply {
        self.raw(
            "GET",
            path,
            &self.addr.to_string(),
            &[("Authorization", CREDENTIAL)],
            &[],
        )
    }
    fn put(&self, path: &str, pre: (&str, &str), key: &str, body: &Value) -> Reply {
        self.raw(
            "PUT",
            path,
            &self.addr.to_string(),
            &[
                ("Authorization", CREDENTIAL),
                ("Content-Type", "application/json"),
                pre,
                ("Idempotency-Key", key),
            ],
            &serde_json::to_vec(body).unwrap(),
        )
    }
}
fn definition(name: &str) -> Value {
    let mut data: Value = serde_json::from_str(include_str!(
        "../../../specification/examples/workflow.json"
    ))
    .unwrap();
    data["id"] = json!(name);
    data
}

#[test]
fn loopback_authentication_and_origin_checks_precede_storage() {
    let server = Server::start();
    let host = server.addr.to_string();
    for (host, headers, code) in [
        (host.as_str(), vec![], 401),
        (
            host.as_str(),
            vec![("Authorization", "Bearer incorrect")],
            401,
        ),
        (host.as_str(), vec![("Cookie", "session=123")], 401),
        (
            host.as_str(),
            vec![("Cookie", "session=123"), ("Authorization", CREDENTIAL)],
            400,
        ),
        (
            host.as_str(),
            vec![
                ("Authorization", CREDENTIAL),
                ("Origin", "https://external.invalid"),
            ],
            403,
        ),
        ("external.invalid", vec![("Authorization", CREDENTIAL)], 403),
        (
            host.as_str(),
            vec![("Authorization", CREDENTIAL), ("Authorization", CREDENTIAL)],
            400,
        ),
    ] {
        let reply = server.raw("GET", "/v1/workflows", host, &headers, &[]);
        assert_eq!(reply.status, code);
        assert_eq!(reply.headers["cache-control"], "no-store");
        assert!(
            reply.body["request_id"]
                .as_str()
                .unwrap()
                .starts_with("req_")
        );
    }
    let origin = format!("http://{host}");
    assert_eq!(
        server
            .raw(
                "GET",
                "/v1/workflows",
                &host,
                &[("Authorization", CREDENTIAL), ("Origin", &origin)],
                &[]
            )
            .status,
        200
    );
    assert_eq!(server.get(WF).status, 404);
    let unsupported = server.raw("POST", WF, &host, &[("Authorization", CREDENTIAL)], &[]);
    assert_eq!(unsupported.status, 405);
    assert!(unsupported.body["code"].is_string());
}

#[test]
fn conditional_mutations_replay_original_success_and_keep_layout_independent() {
    let server = Server::start();
    let source = definition("review");
    let create = server.put(WF, ("If-None-Match", "*"), KEY_A, &source);
    assert_eq!(create.status, 201, "{:?}", create.body);
    let first = &create.headers["etag"];
    assert_eq!(
        first,
        &format!("\"{}\"", create.body["revision"].as_str().unwrap())
    );
    assert_eq!(server.get(WF).body, create.body);
    let empty = server.get(LAYOUT);
    assert_eq!(empty.status, 200);
    assert_eq!(empty.body["positions"], json!({}));
    let mut layout = empty.body.clone();
    layout["positions"] = json!({"review":{"x":1,"y":2}});
    let moved = server.put(LAYOUT, ("If-Match", &empty.headers["etag"]), KEY_B, &layout);
    assert_eq!(moved.status, 200);
    assert_eq!(moved.body, layout);
    assert_ne!(moved.headers["etag"], empty.headers["etag"]);
    assert_eq!(server.get(WF).headers["etag"], *first);
    let mut change = source.clone();
    change["nodes"][0]["target"] = json!("second");
    let updated = server.put(WF, ("If-Match", first), KEY_C, &change);
    assert_eq!(updated.status, 200);
    let retry = server.put(WF, ("If-Match", first), KEY_C, &change);
    assert_eq!(retry.status, 200);
    assert_eq!(updated.body, retry.body);
    assert_eq!(updated.headers["etag"], retry.headers["etag"]);
    assert_eq!(
        server.put(WF, ("If-Match", first), KEY_C, &source).status,
        409
    );
    assert_eq!(
        server.put(WF, ("If-Match", first), KEY_D, &change).status,
        412
    );
    assert_eq!(
        server
            .put(
                LAYOUT,
                ("If-Match", &server.get(LAYOUT).headers["etag"]),
                KEY_D,
                &layout
            )
            .status,
        409
    );
    assert_eq!(
        server.put(WF, ("If-None-Match", "*"), KEY_A, &source).body,
        create.body
    );
}

#[test]
fn preconditions_bounds_and_opaque_keyset_pagination() {
    let server = Server::start();
    let host = server.addr.to_string();
    let source = definition("review");
    let json = serde_json::to_vec(&source).unwrap();
    let mut headers = vec![
        ("Authorization", CREDENTIAL),
        ("Content-Type", "application/json"),
        ("Idempotency-Key", KEY_A),
    ];
    assert_eq!(server.raw("PUT", WF, &host, &headers, &json).status, 428);
    let mut oversized_headers = headers.clone();
    oversized_headers.push(("If-None-Match", "*"));
    assert_eq!(
        server
            .raw("PUT", WF, &host, &oversized_headers, &vec![b'x'; 2100])
            .status,
        413
    );
    oversized_headers.push(("Transfer-Encoding", "chunked"));
    assert_eq!(
        server
            .raw("PUT", WF, &host, &oversized_headers, &vec![b'x'; 2100])
            .status,
        413
    );
    headers.push(("If-Match", "*"));
    headers.push(("If-None-Match", "*"));
    assert_eq!(server.raw("PUT", WF, &host, &headers, &json).status, 400);
    assert_eq!(
        server
            .put(WF, ("If-Match", "unquoted"), KEY_A, &source)
            .status,
        400
    );
    assert_eq!(
        server
            .put(WF, ("If-None-Match", "*"), "short", &source)
            .status,
        400
    );
    assert_eq!(
        server
            .put(WF, ("If-None-Match", "*"), KEY_A, &definition("wrong"))
            .status,
        422
    );
    for name in ["alpha", "beta", "gamma"] {
        assert_eq!(
            server
                .put(
                    &format!("/v1/workflows/{name}"),
                    ("If-None-Match", "*"),
                    KEY_A,
                    &definition(name)
                )
                .status,
            201
        );
    }
    assert_eq!(server.get("/v1/workflows?limit=101").status, 400);
    let page = server.get("/v1/workflows?limit=2");
    assert_eq!(page.body["items"][0]["id"], "alpha");
    assert_eq!(page.body["items"][1]["id"], "beta");
    let cursor = page.body["next_cursor"].as_str().unwrap();
    assert_ne!(cursor, "beta");
    let last = server.get(&format!("/v1/workflows?limit=2&cursor={cursor}"));
    assert_eq!(last.body["items"][0]["id"], "gamma");
    assert!(last.body.get("next_cursor").is_none());
    assert_eq!(
        server
            .get(&format!("/v1/workflows?cursor=X{cursor}"))
            .status,
        400
    );
}

#[test]
fn fails_startup_for_external_bind_or_missing_credential() {
    let dir = tempfile::tempdir().unwrap();
    for bind in ["0.0.0.0:0", "127.0.0.1:0"] {
        let result = Command::new(env!("CARGO_BIN_EXE_tenon"))
            .args([
                "--home",
                dir.path().to_str().unwrap(),
                "serve",
                "--bind",
                bind,
            ])
            .env_remove("TENON_API_TOKEN")
            .env_remove("TENON_CONFIG")
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2));
    }
}
