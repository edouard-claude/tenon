//! Explicit OpenAI-compatible inference profiles. Completed tool calls are data for Gate.
#![forbid(unsafe_code)]

mod request;
mod stream;
mod transport;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, time::Duration};
use thiserror::Error;

pub use transport::{Endpoint, InferenceClient};

#[derive(Debug, Serialize)]
pub struct ModelProbe {
    pub model: String,
    pub catalog_tools: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureClass {
    InvalidRequest,
    Unavailable,
    Throttled,
    Timeout,
    Denied,
    ProtocolError,
    OutcomeUnknown,
}

#[derive(Debug, Error)]
#[error("{class:?}: {reason}")]
pub struct Failure {
    pub class: FailureClass,
    pub reason: &'static str,
    /// A submitted request can incur usage even if the stream fails.
    pub usage_unknown: bool,
}

impl Failure {
    fn new(class: FailureClass, reason: &'static str) -> Self {
        Self {
            class,
            reason,
            usage_unknown: false,
        }
    }
    fn submitted(mut self) -> Self {
        self.usage_unknown = true;
        self
    }
    fn protocol(reason: &'static str) -> Self {
        Self::new(FailureClass::ProtocolError, reason).submitted()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub request_bytes: usize,
    pub response_bytes: usize,
    pub frame_bytes: usize,
    pub tool_calls: usize,
    pub timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            request_bytes: 4 << 20,
            response_bytes: 8 << 20,
            frame_bytes: 512 << 10,
            tool_calls: 64,
            timeout: Duration::from_secs(120),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<HistoryCall>,
    },
    Tool {
        tool_call_id: String,
        content: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// Locally supplied JSON Schema for the tool arguments.
    pub parameters: Value,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub max_output_tokens: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryCall {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    function: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FunctionCall {
    name: String,
    arguments: String,
}

impl From<&ToolCall> for HistoryCall {
    fn from(call: &ToolCall) -> Self {
        Self {
            id: call.id.clone(),
            kind: "function".into(),
            function: FunctionCall {
                name: call.name.clone(),
                arguments: Value::Object(call.arguments.clone()).to_string(),
            },
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug)]
pub struct Completion {
    pub text: String,
    pub calls: Vec<ToolCall>,
    pub finish: FinishReason,
    pub usage: Option<Usage>,
}

type Validators = BTreeMap<String, jsonschema::Validator>;

fn validate_tools(tools: &[Tool]) -> Result<Validators, Failure> {
    let mut known = Validators::new();
    for tool in tools {
        if tool.name.is_empty()
            || tool.name.len() > 64
            || !tool
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(Failure::new(
                FailureClass::InvalidRequest,
                "invalid tool name",
            ));
        }
        let validator = jsonschema::options()
            .should_validate_formats(true)
            .build(&tool.parameters)
            .map_err(|_| Failure::new(FailureClass::InvalidRequest, "invalid local tool schema"))?;
        if known.insert(tool.name.clone(), validator).is_some() {
            return Err(Failure::new(
                FailureClass::InvalidRequest,
                "duplicate tool name",
            ));
        }
    }
    Ok(known)
}
