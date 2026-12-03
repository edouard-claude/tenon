use serde_json::{Value, json};
use tenon_inference::{
    Endpoint, FailureClass, FinishReason, InferenceClient, Limits, Message, Request, Tool,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

fn request() -> Request {
    Request {
        messages: vec![Message::User {
            content: "review".into(),
        }],
        tools: vec![],
        max_output_tokens: 128,
    }
}

async fn fixture(status: u16, headers: &str, body: &str) -> (String, JoinHandle<(String, Value)>) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", server.local_addr().unwrap());
    let reply = format!(
        "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n\r\n{body}",
        body.len()
    );
    let handle = tokio::spawn(async move {
        let (mut conn, _) = server.accept().await.unwrap();
        let mut received = Vec::new();
        let mut buf = [0; 1024];
        let (headers, body) = loop {
            let n = conn.read(&mut buf).await.unwrap();
            assert!(n > 0 && received.len() < 32_768);
            received.extend_from_slice(&buf[..n]);
            let Some(end) = received.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let headers = std::str::from_utf8(&received[..end]).unwrap().to_owned();
            let length = headers
                .lines()
                .find_map(|l| {
                    l.to_lowercase()
                        .strip_prefix("content-length: ")
                        .and_then(|v| v.parse::<usize>().ok())
                })
                .unwrap();
            if received.len() >= end + 4 + length {
                break (
                    headers,
                    serde_json::from_slice(&received[end + 4..end + 4 + length]).unwrap(),
                );
            }
        };
        conn.write_all(reply.as_bytes()).await.unwrap();
        (headers, body)
    });
    (endpoint, handle)
}

fn mlx(base: &str, limits: Limits) -> InferenceClient {
    InferenceClient::new(Endpoint::Mlx, base, "fixture", true, limits).unwrap()
}

fn frame(delta: Value, finish: Value) -> String {
    format!(
        "data: {}\r\n\r\n",
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    )
}

const SSE: &str = "Content-Type: text/event-stream; charset=utf-8";

#[tokio::test]
async fn streams_text_and_interleaved_tool_fragments() {
    let mut req = request();
    req.tools = vec![Tool {
        name: "lookup".into(),
        description: "fixture".into(),
        parameters: json!({"type":"object","required":["x"],"properties":{"x":{"type":"integer"}},"additionalProperties":false}),
    }];
    let mut body = String::from(": heartbeat\r\n\r\n");
    body.push_str(&frame(
        json!({"role":"assistant","content":"é"}),
        Value::Null,
    ));
    body.push_str(&frame(json!({"tool_calls":[{"index":1,"id":"b","type":"function","function":{"name":"look","arguments":"{\"x\":"}},{"index":0,"id":"a","function":{"name":"lookup","arguments":"{\"x\":1"}}]}),Value::Null));
    body.push_str(&frame(json!({"tool_calls":[{"index":1,"function":{"name":"up","arguments":"2}"}},{"index":0,"function":{"arguments":"}"}}]}),json!("tool_calls")));
    body.push_str("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":3,\"total_tokens\":8}}\n\ndata: [DONE]\n\n");
    let (url, server) = fixture(200, SSE, &body).await;
    let mut visible = String::new();
    let answer = mlx(&url, Limits::default())
        .complete(&req, None, |s| visible.push_str(s))
        .await
        .unwrap();
    assert_eq!(visible, "é");
    assert_eq!(answer.text, "é");
    assert_eq!(answer.finish, FinishReason::ToolCalls);
    assert_eq!(answer.calls.len(), 2);
    assert_eq!(
        (&answer.calls[0].id, answer.calls[0].arguments.get("x")),
        (&"a".into(), Some(&json!(1)))
    );
    assert_eq!(answer.calls[1].arguments["x"], 2);
    assert_eq!(answer.usage.unwrap().total_tokens, 8);
    let (headers, sent) = server.await.unwrap();
    assert!(headers.starts_with("POST /v1/chat/completions HTTP/1.1"));
    assert!(!headers.to_lowercase().contains("authorization"));
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["stream_options"]["include_usage"], true);
    assert_eq!(sent["tools"][0]["function"]["name"], "lookup");
}

#[tokio::test]
async fn repeated_terminal_choice_can_report_usage_only() {
    for (text, reason, valid) in [
        ("", "stop", true),
        ("late", "stop", false),
        ("", "length", false),
    ] {
        let usage = json!({"prompt_tokens":5,"completion_tokens":3,"total_tokens":8});
        let tail = json!({"choices":[{"index":0,"delta":{"role":"assistant","content":text},"finish_reason":reason}],"usage":usage});
        let mut body = frame(json!({"content":"ok"}), json!("stop"));
        body.push_str(&format!("data: {tail}\n\ndata: [DONE]\n\n"));
        let (base, server) = fixture(200, SSE, &body).await;
        let answer = mlx(&base, Limits::default())
            .complete(&request(), None, |_| {})
            .await;
        if valid {
            let answer = answer.unwrap();
            assert_eq!(answer.text, "ok");
            assert_eq!(answer.usage.unwrap().total_tokens, 8);
        } else {
            assert_eq!(answer.unwrap_err().class, FailureClass::ProtocolError);
        }
        server.await.unwrap();
    }
}

#[tokio::test]
async fn eof_after_visible_output_preserves_interruption_and_unknown_usage() {
    let (base, server) = fixture(
        200,
        SSE,
        &frame(json!({"content":"partial"}), json!("stop")),
    )
    .await;
    let mut visible = String::new();
    let err = mlx(&base, Limits::default())
        .complete(&request(), None, |s| visible.push_str(s))
        .await
        .unwrap_err();
    assert_eq!(err.class, FailureClass::OutcomeUnknown);
    assert!(err.usage_unknown);
    assert_eq!(visible, "partial");
    server.await.unwrap();
}

#[tokio::test]
async fn rejects_redirect_http_errors_and_stream_error_frames() {
    for (status, headers, body, class) in [
        (
            307,
            "Location: http://127.0.0.1:1",
            "",
            FailureClass::ProtocolError,
        ),
        (429, SSE, "", FailureClass::Throttled),
        (403, SSE, "", FailureClass::Denied),
        (
            200,
            "Content-Type: application/json",
            "{}",
            FailureClass::ProtocolError,
        ),
        (
            200,
            SSE,
            "data: {\"error\":{\"code\":429,\"message\":\"masked\"}}\n\n",
            FailureClass::Throttled,
        ),
        (200, SSE, "data: [DONE]\n\n", FailureClass::ProtocolError),
    ] {
        let (base, server) = fixture(status, headers, body).await;
        let error = mlx(&base, Limits::default())
            .complete(&request(), None, |_| {})
            .await
            .unwrap_err();
        assert_eq!(error.class, class);
        assert!(!error.to_string().contains("masked"));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn enforces_network_profile_credentials_and_resource_limits() {
    for (kind, base) in [
        (Endpoint::Mlx, "http://192.168.1.1/v1"),
        (Endpoint::OpenRouter, "http://router.test/v1"),
        (Endpoint::OpenRouter, "https://user@router.test/v1"),
    ] {
        assert!(InferenceClient::new(kind, base, "fixture", true, Limits::default()).is_err());
    }
    for base in ["https://127.0.0.1:1", "https://[::ffff:127.0.0.1]:1"] {
        let client = InferenceClient::new(
            Endpoint::OpenRouter,
            base,
            "fixture",
            true,
            Limits::default(),
        )
        .unwrap();
        assert_eq!(
            client
                .complete(&request(), None, |_| {})
                .await
                .unwrap_err()
                .class,
            FailureClass::Denied
        );
        assert_eq!(
            client
                .complete(&request(), Some("synthetic"), |_| {})
                .await
                .unwrap_err()
                .class,
            FailureClass::Denied
        );
    }
    let body = frame(json!({"content":"xyz"}), json!("stop"));
    for limits in [
        Limits {
            frame_bytes: 5,
            ..Limits::default()
        },
        Limits {
            response_bytes: 5,
            ..Limits::default()
        },
    ] {
        let (base, server) = fixture(200, SSE, &body).await;
        assert_eq!(
            mlx(&base, limits)
                .complete(&request(), None, |_| {})
                .await
                .unwrap_err()
                .class,
            FailureClass::ProtocolError
        );
        server.await.unwrap();
    }
}
