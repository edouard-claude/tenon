use std::collections::{BTreeMap, BTreeSet};

use crate::{
    Completion, Failure, FinishReason, Limits, ToolCall, Usage, Validators,
    transport::status_failure,
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<Usage>,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct Choice {
    index: usize,
    delta: Delta,
    finish_reason: Option<FinishReason>,
}

#[derive(Deserialize)]
struct Delta {
    content: Option<String>,
    tool_calls: Option<Vec<Fragment>>,
    role: Option<String>,
}

#[derive(Deserialize)]
struct Fragment {
    index: usize,
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    function: Option<Function>,
}

#[derive(Deserialize)]
struct Function {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct PendingCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

pub(super) struct Decoder<F> {
    limits: Limits,
    validators: Validators,
    on_text: F,
    line: Vec<u8>,
    data: String,
    frame_bytes: usize,
    total_bytes: usize,
    after_cr: bool,
    text: String,
    calls: BTreeMap<usize, PendingCall>,
    finish_reason: Option<FinishReason>,
    usage: Option<Usage>,
}

impl<F: FnMut(&str)> Decoder<F> {
    pub fn new(limits: Limits, validators: Validators, on_text: F) -> Self {
        Self {
            limits,
            validators,
            on_text,
            line: Vec::new(),
            data: String::new(),
            frame_bytes: 0,
            total_bytes: 0,
            after_cr: false,
            text: String::new(),
            calls: BTreeMap::new(),
            finish_reason: None,
            usage: None,
        }
    }

    /// Bytes may break anywhere, including between CR/LF or inside a UTF-8 scalar.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<bool, Failure> {
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        if self.total_bytes > self.limits.response_bytes {
            return Err(Failure::protocol("response byte limit exceeded"));
        }
        for &byte in bytes {
            if self.after_cr && byte == b'\n' {
                self.after_cr = false;
                continue;
            }
            self.after_cr = byte == b'\r';
            self.frame_bytes = self.frame_bytes.saturating_add(1);
            if self.frame_bytes > self.limits.frame_bytes {
                return Err(Failure::protocol("SSE frame byte limit exceeded"));
            }
            if matches!(byte, b'\n' | b'\r') {
                if self.line.is_empty() {
                    self.frame_bytes = 0;
                    let data = std::mem::take(&mut self.data);
                    if data.trim() == "[DONE]" {
                        return Ok(true);
                    }
                    if !data.is_empty() {
                        self.chunk(&data)?;
                    }
                } else {
                    let line = std::str::from_utf8(&self.line)
                        .map_err(|_| Failure::protocol("invalid UTF-8 in SSE"))?;
                    let (field, value) = line.split_once(':').unwrap_or((line, ""));
                    if field == "data" {
                        self.data.push_str(value.strip_prefix(' ').unwrap_or(value));
                        self.data.push('\n');
                    }
                    self.line.clear();
                }
            } else {
                self.line.push(byte);
            }
        }
        Ok(false)
    }

    fn chunk(&mut self, data: &str) -> Result<(), Failure> {
        let chunk: Chunk = serde_json::from_str(data)
            .map_err(|_| Failure::protocol("invalid chat completion chunk"))?;
        if let Some(error) = chunk.error {
            let code = error
                .get("code")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok());
            return Err(code
                .map(status_failure)
                .unwrap_or_else(|| Failure::protocol("upstream stream error"))
                .submitted());
        }
        let has_usage = chunk.usage.is_some();
        if let Some(usage) = chunk.usage {
            self.usage = Some(usage);
        }
        if chunk.choices.is_empty() && has_usage {
            return Ok(());
        }
        let [choice]: [Choice; 1] = chunk
            .choices
            .try_into()
            .map_err(|_| Failure::protocol("expected exactly one choice"))?;
        if choice.index != 0
            || choice
                .delta
                .role
                .as_deref()
                .is_some_and(|role| role != "assistant")
        {
            return Err(Failure::protocol("unexpected choice or role"));
        }
        if let Some(finished) = self.finish_reason {
            // OpenRouter can repeat the terminal choice alongside the final usage.
            if has_usage
                && choice.finish_reason == Some(finished)
                && choice.delta.content.as_deref().is_none_or(str::is_empty)
                && choice.delta.tool_calls.as_ref().is_none_or(Vec::is_empty)
            {
                return Ok(());
            }
            return Err(Failure::protocol("unexpected choice after finish"));
        }
        if let Some(text) = choice.delta.content {
            (self.on_text)(&text);
            self.text.push_str(&text);
        }
        for fragment in choice.delta.tool_calls.into_iter().flatten() {
            if fragment.index >= self.limits.tool_calls
                || fragment
                    .kind
                    .as_deref()
                    .is_some_and(|value| value != "function")
            {
                return Err(Failure::protocol("invalid tool call index or type"));
            }
            let call = self.calls.entry(fragment.index).or_default();
            if let Some(id) = fragment.id {
                if id.is_empty() || call.id.as_ref().is_some_and(|previous| previous != &id) {
                    return Err(Failure::protocol("inconsistent tool call id"));
                }
                call.id = Some(id);
            }
            if let Some(function) = fragment.function {
                if let Some(name) = function.name {
                    call.name.push_str(&name);
                }
                if let Some(arguments) = function.arguments {
                    call.arguments.push_str(&arguments);
                }
            }
        }
        self.finish_reason = choice.finish_reason;
        Ok(())
    }

    pub fn finish(self) -> Result<Completion, Failure> {
        let finish = self
            .finish_reason
            .ok_or_else(|| Failure::protocol("completion marker missing finish reason"))?;
        let mut calls = Vec::new();
        if finish == FinishReason::ToolCalls {
            if self.calls.is_empty() {
                return Err(Failure::protocol("empty tool call completion"));
            }
            let mut ids = BTreeSet::new();
            for (index, call) in self.calls {
                if index != calls.len() {
                    return Err(Failure::protocol("missing tool call index"));
                }
                let id = call
                    .id
                    .ok_or_else(|| Failure::protocol("missing tool call id"))?;
                if !ids.insert(id.clone()) {
                    return Err(Failure::protocol("duplicate tool call id"));
                }
                let validator = self
                    .validators
                    .get(&call.name)
                    .ok_or_else(|| Failure::protocol("unknown tool"))?;
                let value: Value = tenon_protocol::json::parse_strict(call.arguments.as_bytes())
                    .map_err(|_| Failure::protocol("invalid tool arguments"))?;
                if !validator.is_valid(&value) {
                    return Err(Failure::protocol("tool arguments violate declared schema"));
                }
                let Value::Object(arguments) = value else {
                    return Err(Failure::protocol("tool arguments must be an object"));
                };
                calls.push(ToolCall {
                    id,
                    name: call.name,
                    arguments,
                });
            }
        } else if finish == FinishReason::Stop && !self.calls.is_empty() {
            return Err(Failure::protocol(
                "unexpected tool fragments at text completion",
            ));
        }
        Ok(Completion {
            text: self.text,
            calls,
            finish,
            usage: self.usage,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_utf8_and_crlf_split_at_every_byte() {
        let bytes=": comment\r\n\r\ndata: {\"choices\":[\r\ndata: {\"index\":0,\"delta\":{\"content\":\"😀\"},\"finish_reason\":\"stop\"}]}\r\n\r\ndata: [DONE]\r\n\r\n".as_bytes();
        let mut decoder = Decoder::new(Limits::default(), Validators::new(), |_| {});
        let mut done = false;
        for b in bytes {
            if decoder.feed(std::slice::from_ref(b)).unwrap() {
                done = true;
                break;
            }
        }
        assert!(done);
        assert_eq!(decoder.finish().unwrap().text, "😀");
    }

    #[test]
    fn malformed_or_unregistered_calls_are_never_returned() {
        for (name, args) in [
            ("unknown", "{}"),
            ("lookup", "{"),
            ("lookup", "[]"),
            ("lookup", r#"{"x":1,"x":2}"#),
            ("lookup", "{\"x\":\"invalid\"}"),
        ] {
            let mut schemas = Validators::new();
            schemas.insert(
                "lookup".into(),
                jsonschema::validator_for(
                    &json!({"type":"object","properties":{"x":{"type":"integer"}}}),
                )
                .unwrap(),
            );
            let mut decoder = Decoder::new(Limits::default(), schemas, |_| {});
            let input = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":name,"arguments":args}}]},"finish_reason":"tool_calls"}]});
            let wire = format!("data: {input}\n\ndata: [DONE]\n\n");
            assert!(decoder.feed(wire.as_bytes()).unwrap());
            assert!(decoder.finish().is_err());
        }
    }
}
