use crate::{Error, Limits, VERSION, wire};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, future::Future};
use tenon_core::{Counter, RunId, SessionId};
use tokio::io::{AsyncBufRead, AsyncWrite};

#[derive(Clone, Copy, Debug, Ord, PartialOrd, PartialEq, Eq)]
pub enum Tool {
    Cancel,
    Start,
    Status,
}
impl Tool {
    pub fn name(self) -> &'static str {
        match self {
            Self::Cancel => "tenon.run.cancel",
            Self::Start => "tenon.run.start",
            Self::Status => "tenon.run.status",
        }
    }
    fn schema(self) -> Value {
        let run = json!({"type":"string","pattern":"^run_[0-7][0-9A-HJKMNP-TV-Z]{25}$"});
        let key = json!({"type":"string","minLength":22,"maxLength":128});
        let (properties, required) = match self {
            Self::Start => (
                json!({"session_id":{"type":"string","pattern":"^ses_[0-7][0-9A-HJKMNP-TV-Z]{25}$"},"agent":{"type":"string","pattern":"^[a-z][a-z0-9_-]{0,63}$"},"input":{"type":"string","minLength":1,"maxLength":65536},"contract_revision":{"type":"string","pattern":"^[a-f0-9]{64}$"},"idempotency_key":key}),
                json!(["session_id", "agent", "input", "idempotency_key"]),
            ),
            Self::Cancel => (
                json!({"run_id":run,"expected_seq":{"type":"string","pattern":"^(0|[1-9][0-9]{0,19})$"},"idempotency_key":key}),
                json!(["run_id", "expected_seq", "idempotency_key"]),
            ),
            Self::Status => (json!({"run_id":run}), json!(["run_id"])),
        };
        json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "name", content = "arguments", deny_unknown_fields)]
pub enum RunCommand {
    #[serde(rename = "tenon.run.start")]
    Start {
        session_id: SessionId,
        agent: String,
        input: String,
        contract_revision: Option<String>,
        idempotency_key: String,
    },
    #[serde(rename = "tenon.run.status")]
    Status { run_id: RunId },
    #[serde(rename = "tenon.run.cancel")]
    Cancel {
        run_id: RunId,
        expected_seq: Counter,
        idempotency_key: String,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum ServiceError {
    Denied,
    Invalid,
    Unavailable,
    Conflict,
    OutcomeUnknown,
}
impl ServiceError {
    fn code(self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::Invalid => "invalid_request",
            Self::Unavailable => "unavailable",
            Self::Conflict => "conflict",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

/// The implementation is bound to an authenticated principal and authorized workspace
/// by its owner. It must reauthorize, deduplicate mutations and return a redacted view.
pub trait RunService {
    fn execute(
        &mut self,
        command: RunCommand,
    ) -> impl Future<Output = Result<Map<String, Value>, ServiceError>> + Send;
}

pub(crate) enum Phase {
    Initial,
    Negotiated,
    Ready,
}

pub struct Server<S> {
    service: S,
    tools: Vec<(Tool, jsonschema::Validator)>,
    page_size: usize,
    limits: Limits,
}

impl<S: RunService> Server<S> {
    pub fn new(
        service: S,
        enabled: impl IntoIterator<Item = Tool>,
        page_size: usize,
        limits: Limits,
    ) -> Result<Self, Error> {
        let limits = limits.validate()?;
        if page_size == 0 {
            return Err(Error::InvalidConfig);
        }
        let mut tools = Vec::new();
        for tool in enabled.into_iter().collect::<BTreeSet<_>>() {
            let validator =
                jsonschema::validator_for(&tool.schema()).map_err(|_| Error::InvalidConfig)?;
            tools.push((tool, validator));
        }
        if tools.len() > limits.max_tools || tools.len().div_ceil(page_size) > limits.max_pages {
            return Err(Error::InvalidConfig);
        }
        Ok(Self {
            service,
            tools,
            page_size,
            limits,
        })
    }

    /// Serves one principal on a single stdio connection, with request admission serialized.
    pub async fn serve<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        mut input: R,
        mut output: W,
    ) -> Result<(), Error> {
        let mut phase = Phase::Initial;
        let mut used_ids = BTreeSet::new();
        loop {
            let msg = match wire::read(&mut input, self.limits.frame_bytes).await {
                Ok(Some(msg)) => msg,
                Ok(None) => return Ok(()),
                Err(Error::Frame) => {
                    wire::write(
                        &mut output,
                        &wire::fault(Value::Null, -32700, "Parse error"),
                        self.limits.frame_bytes,
                    )
                    .await?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            if let Some(id) = msg.get("id").filter(|id| id.is_string() || id.is_i64()) {
                if used_ids.len() >= self.limits.max_requests {
                    return Err(Error::Limit);
                }
                let digest: [u8; 32] = Sha256::digest(id.to_string().as_bytes()).into();
                if !used_ids.insert(digest) {
                    wire::write(
                        &mut output,
                        &wire::fault(id.clone(), -32600, "Request id already used"),
                        self.limits.frame_bytes,
                    )
                    .await?;
                    continue;
                }
            }
            if let Some(reply) = self.handle(&mut phase, msg).await {
                wire::write(&mut output, &reply, self.limits.frame_bytes).await?;
            }
        }
    }

    pub(crate) async fn handle(&mut self, phase: &mut Phase, msg: Value) -> Option<Value> {
        let invalid = || wire::fault(Value::Null, -32600, "Invalid request");
        let Some(obj) = msg.as_object() else {
            return Some(invalid());
        };
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(invalid());
        };
        if obj.get("jsonrpc") != Some(&json!("2.0"))
            || obj
                .keys()
                .any(|key| !matches!(key.as_str(), "jsonrpc" | "id" | "method" | "params"))
        {
            return Some(invalid());
        }
        let Some(id) = obj.get("id").cloned() else {
            if method == "notifications/initialized"
                && matches!(phase, Phase::Negotiated)
                && obj.get("params").is_none_or(Value::is_object)
            {
                *phase = Phase::Ready;
            }
            return None;
        };
        if !id.is_string() && !id.is_i64() {
            return Some(invalid());
        }
        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
        let reply = match self.request(phase, method, params).await {
            Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            Err((code, why)) => wire::fault(id, code, why),
        };
        Some(reply)
    }

    async fn request(
        &mut self,
        phase: &mut Phase,
        method: &str,
        mut params: Value,
    ) -> Result<Value, (i64, &'static str)> {
        let invalid = (-32602, "Invalid params");
        let fields = params.as_object_mut().ok_or(invalid)?;
        if fields.remove("_meta").is_some_and(|meta| !meta.is_object()) {
            return Err(invalid);
        }
        match method {
            "initialize" if matches!(phase, Phase::Initial) => {
                let info = fields.get("clientInfo").ok_or(invalid)?;
                if fields.keys().any(|k| {
                    !matches!(
                        k.as_str(),
                        "protocolVersion" | "capabilities" | "clientInfo"
                    )
                }) || fields
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                    || !fields.get("capabilities").is_some_and(Value::is_object)
                    || !info["name"].is_string()
                    || !info["version"].is_string()
                {
                    return Err(invalid);
                }
                *phase = Phase::Negotiated;
                Ok(
                    json!({"protocolVersion":VERSION,"capabilities":{"tools":{}},"serverInfo":{"name":"tenon","version":env!("CARGO_PKG_VERSION")}}),
                )
            }
            "ping" if fields.is_empty() => Ok(json!({})),
            _ if !matches!(phase, Phase::Ready) => Err((-32002, "Not initialized")),
            "initialize" => Err((-32600, "Already initialized")),
            "tools/list" => {
                if fields.keys().any(|k| k != "cursor") {
                    return Err(invalid);
                }
                let offset = match fields.get("cursor") {
                    None => 0,
                    Some(cursor) => {
                        self.tools
                            .iter()
                            .position(|(t, _)| cursor.as_str() == Some(t.name()))
                            .ok_or(invalid)?
                            + 1
                    }
                };
                let page: Vec<_> = self
                    .tools
                    .iter()
                    .skip(offset)
                    .take(self.page_size)
                    .map(|(t, _)| json!({"name":t.name(),"inputSchema":t.schema()}))
                    .collect();
                let next = offset + page.len();
                let mut value = json!({"tools":page});
                if next < self.tools.len() {
                    value["nextCursor"] = json!(self.tools[next - 1].0.name());
                }
                Ok(value)
            }
            "tools/call" => {
                let name = fields.get("name").and_then(Value::as_str).ok_or(invalid)?;
                let (_, schema) = self
                    .tools
                    .iter()
                    .find(|(t, _)| t.name() == name)
                    .ok_or((-32602, "Unknown tool"))?;
                if !schema.is_valid(fields.get("arguments").ok_or(invalid)?) {
                    return Err(invalid);
                }
                let command = serde_json::from_value(params).map_err(|_| invalid)?;
                match tokio::time::timeout(self.limits.timeout, self.service.execute(command))
                    .await
                    .unwrap_or(Err(ServiceError::OutcomeUnknown))
                {
                    Ok(view) => {
                        let view = Value::Object(view);
                        let text = wire::encode(&view, self.limits.frame_bytes)
                            .map_err(|_| (-32603, "Service response exceeds configured limit"))?;
                        let text = String::from_utf8(text)
                            .map_err(|_| (-32603, "Invalid service response"))?;
                        Ok(
                            json!({"structuredContent":view,"content":[{"type":"text","text":text}],"isError":false}),
                        )
                    }
                    Err(error) => {
                        Ok(json!({"content":[{"type":"text","text":error.code()}],"isError":true}))
                    }
                }
            }
            _ => Err((-32601, "Method not found")),
        }
    }
}
