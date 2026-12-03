//! Opt-in release probe. Never forwards session history and never executes a tool.
//! Select a concrete model profile and a private test configuration explicitly.
use serde_json::json;
use std::{path::Path, time::Duration};
use tenon_inference::{Endpoint, FinishReason, InferenceClient, Limits, Message, Request, Tool};
use tenon_runtime::config::{ConfigRevision, Provider};

#[test]
#[ignore = "requires an explicitly selected live inference profile"]
fn configured_provider_streams_text_and_one_complete_tool_call() {
    let path = std::env::var("TENON_CONFIG").expect("select a test config");
    let id = std::env::var("TENON_LIVE_MODEL").expect("select an explicit model profile");
    let config = ConfigRevision::load(Path::new(&path)).unwrap();
    let model = config
        .config()
        .models
        .get(&id)
        .expect("unknown model profile");
    let kind = match model.kind {
        Provider::Mlx => Endpoint::Mlx,
        Provider::Openrouter => Endpoint::OpenRouter,
        Provider::Codex => panic!("select an inference profile"),
    };
    let token = model.inference_credential();
    let limits = Limits {
        timeout: Duration::from_secs(45),
        ..Default::default()
    };
    let client = InferenceClient::new(
        kind,
        model.endpoint.as_deref().unwrap(),
        &model.model,
        true,
        limits,
    )
    .unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut streamed = String::new();
        let request = Request {
            messages: vec![Message::User {
                content: "Reply with exactly OK. /no_think".into(),
            }],
            tools: vec![],
            max_output_tokens: 256,
        };
        let completed = client
            .complete(&request, token.as_deref(), |text| streamed.push_str(text))
            .await
            .unwrap();
        assert!(!streamed.trim().is_empty());
        assert_eq!(streamed, completed.text);
        assert!(completed.calls.is_empty());
        println!("text profile={id} model={} usage_present={}", model.model, completed.usage.is_some());

        let tool = Tool {
            name: "echo".into(),
            description: "Return the supplied text.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"text": {"type": "string", "enum": ["tenon"]}},
                "required": ["text"],
                "additionalProperties": false
            }),
        };
        let request = Request {
            messages: vec![
                Message::System {
                    content: "You are a helpful assistant. Use the provided functions to answer requests.".into(),
                },
                Message::User {
                    content: "Please use the echo function to send the text tenon.".into(),
                },
            ],
            tools: vec![tool],
            max_output_tokens: 512,
        };
        let completed = client.complete(&request, token.as_deref(), |_| {}).await.unwrap();
        assert_eq!(completed.finish, FinishReason::ToolCalls);
        assert_eq!(completed.calls.len(), 1);
        let call = &completed.calls[0];
        assert_eq!(call.name, "echo");
        assert_eq!(call.arguments.get("text"), Some(&json!("tenon")));
        println!("tool profile={id} model={} usage_present={} calls=1", model.model, completed.usage.is_some());
    });
}
