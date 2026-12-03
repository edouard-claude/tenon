//! Single-use Codex app-server delegation through a trusted isolation backend.
pub mod container;
mod isolation;
mod wire;

pub use isolation::{
    BINARY_SHA256, IsolationBackend, PinEvidence, SCHEMA_SHA256, VERSION, readiness,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tenon_core::{Counter, EffectId, RunId};
use tokio::sync::watch;
use wire::Wire;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("no tested Codex isolation profile configured")]
    NoIsolation,
    #[error("Codex confinement rejected: {0}")]
    Profile(&'static str),
    #[error("unsupported Codex executable or public schema")]
    UnsupportedBinary,
    #[error("invalid isolated paths")]
    Path,
    #[error("app-server protocol violation")]
    Protocol,
    #[error("app-server transport closed or malformed")]
    Transport,
    #[error("app-server budget exceeded")]
    Limit,
    #[error("app-server deadline elapsed")]
    Timeout,
    #[error("app-server rejected request")]
    Rejected,
    #[error("app-server rejected {0}")]
    RejectedAt(&'static str),
    #[error("durable host state unavailable or stale")]
    Journal,
    #[error("turn was claimed and its outcome is unknown")]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadKey {
    pub run: RunId,
    pub effect: EffectId,
    pub generation: Counter,
    pub process_instance: String,
    pub thread: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnKey {
    pub owner: ThreadKey,
    pub turn: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunnerStatus {
    Completed,
    Failed,
    Interrupted,
}
/// Durable host transactions. Every method must fence run/generation; claim
/// must also reject a second unresolved or previously dispatched operation.
/// Resume authorization must verify the old mapping and fresh upstream identity.
/// Implementations must complete promptly; use a dedicated blocking bridge if needed.
pub trait Journal {
    fn needs_account(&self) -> bool {
        false
    }
    fn authenticated(&mut self, _user_id: Option<&str>) -> Result<(), Error> {
        Ok(())
    }
    fn finish_with_transcript(
        &mut self,
        key: &TurnKey,
        status: RunnerStatus,
        _items: &Value,
    ) -> Result<(), Error> {
        self.finish(key, status)
    }
    fn authorize_resume(
        &mut self,
        run: &RunId,
        generation: Counter,
        thread: &str,
    ) -> Result<(), Error>;
    fn record_thread(&mut self, key: &ThreadKey) -> Result<(), Error>;
    fn claim(&mut self, key: &ThreadKey) -> Result<(), Error>;
    fn acknowledge(&mut self, key: &TurnKey) -> Result<(), Error>;
    fn finish(&mut self, key: &TurnKey, status: RunnerStatus) -> Result<(), Error>;
    /// A claimed dispatch is already ambiguous if this callback itself fails.
    fn unknown(&mut self, key: &ThreadKey) -> Result<(), Error>;
}
pub struct TurnRequest<'a> {
    pub run: RunId,
    pub effect: EffectId,
    pub generation: Counter,
    pub resume_thread: Option<&'a str>,
    pub prompt: &'a str,
    pub workspace: &'a Path,
    pub runtime: &'a Path,
    pub deadline: Duration,
}
fn identifier(id: &Value) -> Result<&str, Error> {
    id.as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 256
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c))
        })
        .ok_or(Error::Protocol)
}
fn rpc_id(id: &Value) -> bool {
    id.as_i64().is_some()
        || id.as_u64().is_some()
        || id
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
}
fn validate(message: &Value) -> Result<(), Error> {
    let obj = message.as_object().ok_or(Error::Protocol)?;
    let method = obj.get("method");
    if let Some(v) = obj.get("jsonrpc")
        && v != "2.0"
    {
        return Err(Error::Protocol);
    }
    if let Some(id) = obj.get("id")
        && !rpc_id(id)
    {
        return Err(Error::Protocol);
    }
    let valid = if let Some(method) = method {
        method
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.len() <= 256)
            && !obj.contains_key("result")
            && !obj.contains_key("error")
    } else {
        obj.contains_key("id") && (obj.contains_key("result") ^ obj.contains_key("error"))
    };
    if valid { Ok(()) } else { Err(Error::Protocol) }
}
fn approval_params(method: &str, params: &Value) -> bool {
    use std::sync::LazyLock;
    type Schema = LazyLock<Option<jsonschema::Validator>>;
    fn schema(input: &str) -> Option<jsonschema::Validator> {
        jsonschema::validator_for(&serde_json::from_str(input).ok()?).ok()
    }
    static COMMAND: Schema = LazyLock::new(|| {
        schema(include_str!(
            "../schema/CommandExecutionRequestApprovalParams.json"
        ))
    });
    static CHANGE: Schema = LazyLock::new(|| {
        schema(include_str!(
            "../schema/FileChangeRequestApprovalParams.json"
        ))
    });
    static PERMISSIONS: Schema = LazyLock::new(|| {
        schema(include_str!(
            "../schema/PermissionsRequestApprovalParams.json"
        ))
    });
    let selected = match method {
        "item/commandExecution/requestApproval" => &COMMAND,
        "item/fileChange/requestApproval" => &CHANGE,
        "item/permissions/requestApproval" => &PERMISSIONS,
        _ => return false,
    };
    selected
        .as_ref()
        .is_some_and(|validator| validator.is_valid(params))
}
/// All supported approvals in this read-only profile have a fixed negative
/// decision. Malformed or unsupported server requests cannot obtain authority.
fn reject(msg: &Value, owner: Option<&TurnKey>) -> Value {
    let method = msg["method"].as_str().unwrap_or("");
    let id = &msg["id"];
    let p = &msg["params"];
    let scoped = owner.is_some_and(|key| {
        p["threadId"] == key.owner.thread
            && p["turnId"] == key.turn
            && identifier(&p["itemId"]).is_ok()
            && approval_params(method, p)
    });
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" if scoped => {
            json!({"id":id,"result":{"decision":"decline"}})
        }
        "item/permissions/requestApproval" if scoped => {
            json!({"id":id,"result":{"permissions":{},"scope":"turn"}})
        }
        "execCommandApproval" | "applyPatchApproval" => {
            json!({"id":id,"result":{"decision":"abort"}})
        }
        _ => json!({"id":id,"error":{"code":-32601,"message":"request denied"}}),
    }
}
async fn reply(wire: &mut Wire, id: u64) -> Result<Value, Error> {
    loop {
        let msg = wire.events.recv().await.ok_or(Error::Transport)??;
        validate(&msg)?;
        if msg.get("method").is_some() {
            if msg.get("id").is_some() {
                wire.send(reject(&msg, None)).await?
            } else if msg["method"] == "turn/completed" {
                return Err(Error::Protocol);
            }
            continue;
        }
        if msg["id"] != id {
            return Err(Error::Protocol);
        }
        return msg.get("result").cloned().ok_or(Error::Rejected);
    }
}
async fn call(
    wire: &mut Wire,
    id: u64,
    method: &'static str,
    params: Value,
) -> Result<Value, Error> {
    wire.send(json!({"id":id,"method":method,"params":params}))
        .await?;
    reply(wire, id).await.map_err(|e| {
        if e == Error::Rejected {
            Error::RejectedAt(method)
        } else {
            e
        }
    })
}

#[derive(Default)]
struct Transcript {
    entries: Vec<Value>,
    seen: std::collections::BTreeMap<String, usize>,
    bytes: usize,
}
impl Transcript {
    fn record(&mut self, item: &Value) -> Result<(), Error> {
        if item["type"] != "agentMessage" {
            return Ok(());
        }
        let id = identifier(&item["id"])?;
        let text = item["text"].as_str().ok_or(Error::Protocol)?;
        if let Some(pos) = self.seen.get(id) {
            return if self.entries[*pos]["text"] == text {
                Ok(())
            } else {
                Err(Error::Protocol)
            };
        }
        self.bytes = self.bytes.checked_add(text.len()).ok_or(Error::Limit)?;
        if self.bytes > 128 * 1024 || self.entries.len() >= 256 {
            return Err(Error::Limit);
        }
        self.seen.insert(id.into(), self.entries.len());
        self.entries.push(json!({"id":id,"text":text}));
        Ok(())
    }
}
async fn run_session(
    wire: &mut Wire,
    req: &TurnRequest<'_>,
    launch: &isolation::Launch,
    journal: &mut dyn Journal,
    claimed: &mut Option<ThreadKey>,
    mut interrupt: watch::Receiver<Option<TurnKey>>,
) -> Result<RunnerStatus, Error> {
    let client = json!({
        "clientInfo": {"name": "tenon", "version": env!("CARGO_PKG_VERSION")},
        "capabilities": {"experimentalApi": false}
    });
    let init = call(wire, 1, "initialize", client).await?;
    if init["codexHome"] != launch.runtime.to_str().ok_or(Error::Path)?
        || ["userAgent", "platformOs", "platformFamily"]
            .iter()
            .any(|field| !init[field].is_string())
    {
        return Err(Error::Protocol);
    }
    wire.send(json!({"method":"initialized"})).await?;
    if journal.needs_account() {
        let account = call(wire, 5, "account/read", json!({"refreshToken":false})).await?;
        let id = if account["account"]["type"] == "chatgpt" {
            account["userId"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
        } else {
            None
        };
        journal.authenticated(id)?;
    }
    let mut params = json!({"cwd":launch.workspace,"sandbox":"read-only","approvalPolicy":"never","approvalsReviewer":"user"});
    if let Some((model, port)) = &launch.model {
        params["model"] = json!(model);
        params["modelProvider"] = json!("tenon_local");
        params["config"] = json!({"model_providers.tenon_local":{"name":"Tenon isolated companion","base_url":format!("http://127.0.0.1:{port}/v1"),"wire_api":"responses","requires_openai_auth":false,"request_max_retries":0,"stream_max_retries":0}});
    }
    let method = if let Some(thread) = req.resume_thread {
        identifier(&Value::from(thread))?;
        journal.authorize_resume(&req.run, req.generation, thread)?;
        params["threadId"] = json!(thread);
        "thread/resume"
    } else {
        "thread/start"
    };
    let thread = call(wire, 2, method, params).await?;
    if let Some((model, _)) = &launch.model
        && (thread["model"] != *model || thread["modelProvider"] != "tenon_local")
    {
        return Err(Error::Protocol);
    }
    let sandbox = &thread["sandbox"];
    if thread["cwd"] != launch.workspace.to_str().ok_or(Error::Path)?
        || thread["approvalPolicy"] != "never"
        || thread["approvalsReviewer"] != "user"
        || sandbox["type"] != "readOnly"
        || sandbox.get("networkAccess").is_some_and(|v| v != false)
        || sandbox.as_object().is_none_or(|obj| {
            obj.keys()
                .any(|key| key != "type" && key != "networkAccess")
        })
    {
        return Err(Error::Protocol);
    }
    let thread_id = identifier(&thread["thread"]["id"])?;
    if req.resume_thread.is_some_and(|id| id != thread_id) {
        return Err(Error::Protocol);
    }
    let mut nonce_bytes = [0u8; 16];
    getrandom::fill(&mut nonce_bytes).map_err(|_| Error::Transport)?;
    let nonce = u128::from_be_bytes(nonce_bytes);
    let owner = ThreadKey {
        run: req.run.clone(),
        effect: req.effect.clone(),
        generation: req.generation,
        process_instance: launch
            .process_instance
            .clone()
            .unwrap_or_else(|| format!("{nonce:032x}")),
        thread: thread_id.to_owned(),
    };
    journal.record_thread(&owner)?;
    journal.claim(&owner)?;
    *claimed = Some(owner.clone());
    let parameters = json!({
        "threadId": owner.thread,
        "input": [{"type": "text", "text": req.prompt}],
        "approvalPolicy": "never",
        "sandboxPolicy": {"type": "readOnly", "networkAccess": false}
    });
    let ack = call(wire, 3, "turn/start", parameters).await?;
    if ack["turn"]["status"] != "inProgress" || !ack["turn"]["items"].is_array() {
        return Err(Error::Protocol);
    }
    let key = TurnKey {
        owner,
        turn: identifier(&ack["turn"]["id"])?.to_owned(),
    };
    journal.acknowledge(&key)?;
    let mut transcript = Transcript::default();
    let mut listen = true;
    let mut interrupted = false;
    loop {
        let requested = interrupt.borrow_and_update().as_ref() == Some(&key);
        if requested && !interrupted {
            wire.send(json!({"id":4,"method":"turn/interrupt","params":{"threadId":key.owner.thread,"turnId":key.turn}})).await?;
            interrupted = true;
        }
        let msg = tokio::select! {
            changed=interrupt.changed(), if listen && !interrupted => {listen=changed.is_ok();continue}
            msg=wire.events.recv()=>msg.ok_or(Error::Transport)??,
        };
        validate(&msg)?;
        if msg.get("method").is_none() {
            if interrupted && msg["id"] == 4 && msg.get("result").is_some() {
                continue;
            }
            return Err(Error::Protocol);
        }
        if msg.get("id").is_some() {
            wire.send(reject(&msg, Some(&key))).await?;
            continue;
        }
        let p = &msg["params"];
        if msg["method"] == "item/completed"
            && p["threadId"] == key.owner.thread
            && p["turnId"] == key.turn
            && p["item"]["type"] == "agentMessage"
        {
            transcript.record(&p["item"])?;
        }
        if msg["method"] != "turn/completed"
            || p["threadId"] != key.owner.thread
            || p["turn"]["id"] != key.turn
        {
            continue;
        }
        if !p["turn"]["items"].is_array() {
            return Err(Error::Protocol);
        }
        let status = match p["turn"]["status"].as_str() {
            Some("completed") => RunnerStatus::Completed,
            Some("failed") => RunnerStatus::Failed,
            Some("interrupted") => RunnerStatus::Interrupted,
            _ => return Err(Error::Protocol),
        };
        for item in p["turn"]["items"].as_array().ok_or(Error::Protocol)? {
            transcript.record(item)?;
        }
        journal.finish_with_transcript(&key, status, &Value::Array(transcript.entries))?;
        return Ok(status);
    }
}

/// Run one turn. Caller cancellation leaves any committed claim fenced in the
/// journal. The host must reconcile it as unknown. This adapter never retries.
pub async fn delegate(
    backend: Option<&dyn IsolationBackend>,
    req: TurnRequest<'_>,
    journal: &mut dyn Journal,
    interrupt: watch::Receiver<Option<TurnKey>>,
) -> Result<RunnerStatus, Error> {
    if req.prompt.is_empty()
        || req.prompt.len() > 32 * 1024
        || req.deadline.is_zero()
        || req.deadline > Duration::from_secs(3600)
    {
        return Err(Error::Limit);
    }
    let mut launch = isolation::Launch::new(backend, req.workspace, req.runtime)?;
    let mut wire = Wire::new(launch.command.spawn().map_err(|_| Error::Transport)?)?;
    let mut claimed = None;
    let result = tokio::time::timeout(
        req.deadline,
        run_session(&mut wire, &req, &launch, journal, &mut claimed, interrupt),
    )
    .await
    .unwrap_or(Err(Error::Timeout));
    wire.stop().await;
    if result.is_err()
        && let Some(key) = claimed
    {
        let _ = journal.unknown(&key);
        return Err(Error::Unknown);
    }
    result
}
