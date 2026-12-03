use crate::config::{ConfigRevision, Provider};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    time::{Duration, Instant, SystemTime},
};
use tenon_core::{Counter, EffectId, RunId, SessionId};
use tenon_effects::{Effect, Idempotency, Operation, SealedEffect};
use tenon_inference::{Endpoint, FailureClass, InferenceClient, Limits, Message, Request};
use tenon_protocol::{Event, RunState};
use tenon_store::Store;
use thiserror::Error;
use ulid::Ulid;

const MAX_HISTORY_TURNS: usize = 256;
const MAX_CONTEXT_BYTES: usize = 4 << 20;
const JSON: &str = "application/json";
const NO_TOOLS: &[u8] = b"[]";

#[derive(Debug, Error)]
pub enum ChatError {
    #[error("{0}")]
    Input(&'static str),
    #[error("{0}")]
    Denied(&'static str),
    #[error("run {run} in session {session}: {reason}")]
    Provider {
        run: String,
        session: String,
        reason: &'static str,
        code: u8,
    },
    #[error(transparent)]
    Store(#[from] tenon_store::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Seal(#[from] tenon_effects::SealError),
    #[error("could not initialize the inference runtime")]
    Runtime,
}
impl ChatError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Input(_) => 2,
            Self::Denied(_) => 3,
            Self::Provider { code, .. } => *code,
            Self::Store(_) => 4,
            _ => 1,
        }
    }
}
type Result<T> = std::result::Result<T, ChatError>;

#[derive(Debug, Serialize, Deserialize)]
struct TurnInfo {
    version: u32,
    session: SessionId,
    ordinal: usize,
    parent: Option<RunId>,
    agent: String,
}
#[derive(Debug, Serialize)]
pub struct HistoryTurn {
    pub run: RunId,
    pub agent: String,
    pub user: String,
    pub assistant: Option<String>,
    pub state: RunState,
}
#[derive(Debug, Serialize)]
pub struct Answer {
    pub run: RunId,
    pub session: SessionId,
    pub text: String,
    pub finish: &'static str,
    pub usage: Option<Value>,
}

pub fn history(store: &Store, session: &SessionId) -> Result<Vec<HistoryTurn>> {
    let refs = store.chat_turn_refs(session, (MAX_HISTORY_TURNS + 1) as u16)?;
    if refs.is_empty() {
        return Err(ChatError::Input("unknown chat session"));
    }
    if refs.len() > MAX_HISTORY_TURNS {
        return Err(ChatError::Input("session history exceeds turn limit"));
    }
    let mut rows = Vec::with_capacity(refs.len());
    for row in refs {
        let metadata = store.read_artifact(&row.metadata)?;
        if metadata.len() > 4096 {
            return Err(tenon_store::Error::Invalid.into());
        }
        let meta: TurnInfo = serde_json::from_slice(&metadata)?;
        if meta.version != 1 || &meta.session != session {
            return Err(tenon_store::Error::Invalid.into());
        }
        rows.push((meta, row));
    }
    rows.sort_by_key(|(meta, _)| meta.ordinal);
    let mut history = Vec::with_capacity(rows.len());
    let mut parent = None;
    let mut size = 0usize;
    for (index, (meta, row)) in rows.into_iter().enumerate() {
        if meta.ordinal != index || meta.parent != parent {
            return Err(tenon_store::Error::Invalid.into());
        }
        let run: RunId = row.run.parse().map_err(|_| tenon_store::Error::Invalid)?;
        let state = store
            .run_projection(&run)?
            .state
            .ok_or(tenon_store::Error::Invalid)?;
        let mut read_text = |digest: &str| -> Result<String> {
            let bytes = store.read_artifact(digest)?;
            size += bytes.len();
            if size > MAX_CONTEXT_BYTES {
                return Err(ChatError::Input("session history exceeds byte limit"));
            }
            Ok(serde_json::from_slice(&bytes)?)
        };
        let user = read_text(&row.input)?;
        let assistant = row.output.as_deref().map(&mut read_text).transpose()?;
        parent = Some(run.clone());
        history.push(HistoryTurn {
            run,
            agent: meta.agent,
            user,
            assistant,
            state,
        });
    }
    Ok(history)
}

struct Journal {
    run: RunId,
    session: SessionId,
    effect: EffectId,
    seal: String,
    seq: Counter,
    generation: Counter,
}
impl Journal {
    fn event(&mut self, kind: &str, data: Value) -> Result<Event> {
        self.seq = self.seq.next().ok_or(tenon_store::Error::Invalid)?;
        Ok(Event {
            version: 1,
            run_id: self.run.clone(),
            seq: self.seq,
            generation: self.generation,
            kind: kind.into(),
            at: timestamp(SystemTime::now()),
            data: serde_json::from_value(data)?,
            caused_by: None,
            effect_id: None,
            projection_delta_ref: None,
        })
    }
    fn transition(&mut self, from: &str, to: &str, reason: &str) -> Result<Event> {
        self.event(
            "run.transition",
            json!({"from":from,"to":to,"reason":reason}),
        )
    }
    fn effect(
        &mut self,
        from: Option<&str>,
        to: &str,
        reason: &str,
        receipt: Option<&str>,
    ) -> Result<Event> {
        let mut data =
            json!({"from":from,"to":to,"reason":reason,"seal":self.seal,"effect_id":self.effect});
        if let Some(digest) = receipt {
            data["receipt_ref"] = json!(digest);
        }
        let mut event = self.event("effect.transition", data)?;
        event.effect_id = Some(self.effect.clone());
        Ok(event)
    }
    fn message(&mut self, role: &str, digest: &str) -> Result<Event> {
        let message = json!({
            "role": role, "session_id": self.session,
            "message_id": format!("msg_{}", Ulid::new()), "content_ref": digest,
        });
        self.event("message.finalized", message)
    }
    fn failure(&mut self, store: &mut Store, failed: AttemptFailure) -> Result<Answer> {
        let to = if failed.unknown {
            "unknown"
        } else if failed.from == "dispatching" {
            "failed"
        } else {
            "unsent"
        };
        let state = if failed.unknown {
            "blocked_unknown"
        } else {
            "failed"
        };
        let evidence = json!({
            "effect_id": self.effect, "generation": self.generation,
            "seal": self.seal, "disposition": to, "observed_at": timestamp(SystemTime::now()),
            "reason": failed.reason, "reserved_tokens": failed.reserved, "usage_unknown": failed.unknown,
        });
        let receipt = store.put_artifact(JSON, &serde_json::to_vec(&evidence)?)?;
        let events = [
            self.effect(
                Some(failed.from),
                to,
                "provider_failure",
                Some(&receipt.digest),
            )?,
            self.transition("running", state, "provider_failure")?,
        ];
        store.append_run_batch(&events, self.generation)?;
        Err(ChatError::Provider {
            run: self.run.as_str().into(),
            session: self.session.as_str().into(),
            reason: failed.reason,
            code: if failed.unknown { 5 } else { failed.code },
        })
    }
}
struct AttemptFailure {
    from: &'static str,
    reason: &'static str,
    unknown: bool,
    code: u8,
    reserved: u32,
}

fn timestamp(time: SystemTime) -> String {
    DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn typed_id<T: std::str::FromStr>(prefix: &str) -> Result<T> {
    format!("{prefix}_{}", Ulid::new())
        .parse()
        .map_err(|_| ChatError::Runtime)
}

/// Runs one explicit text-only turn as the exclusively locked local owner.
pub async fn chat(
    store: &mut Store,
    config_path: &Path,
    revision: &ConfigRevision,
    agent_id: &str,
    session: Option<&SessionId>,
    input: &str,
    mut on_delta: impl FnMut(&str),
) -> Result<Answer> {
    store.recover_now()?;
    let config = revision.config();
    if input.trim().is_empty()
        || input.len() > config.limits.max_input_bytes.unwrap_or(1 << 20) as usize
        || input.len() > MAX_CONTEXT_BYTES
    {
        return Err(ChatError::Input("empty input or input byte limit exceeded"));
    }
    let agent = config
        .agents
        .get(agent_id)
        .ok_or(ChatError::Input("unknown agent profile"))?;
    let model = &config.models[&agent.model];
    let kind = match model.kind {
        Provider::Mlx => Endpoint::Mlx,
        Provider::Openrouter => Endpoint::OpenRouter,
        Provider::Codex => return Err(ChatError::Input("chat requires an inference profile")),
    };
    let endpoint = model
        .endpoint
        .as_deref()
        .ok_or(ChatError::Input("missing inference endpoint"))?;
    let secret = match (&model.secret_ref, kind) {
        (Some(key), Endpoint::OpenRouter) => Some(
            std::env::var(format!("TENON_SECRET_{}", key.to_ascii_uppercase()))
                .ok()
                .filter(|value| !value.is_empty())
                .ok_or(ChatError::Denied("missing provider credential"))?,
        ),
        (None, Endpoint::Mlx) => None,
        _ => return Err(ChatError::Denied("unsupported credential configuration")),
    };
    let history = session
        .map(|s| history(store, s))
        .transpose()?
        .unwrap_or_default();
    if history.len() >= MAX_HISTORY_TURNS {
        return Err(ChatError::Input("session turn limit exceeded"));
    }
    if history.iter().any(|turn| turn.agent != agent_id) {
        return Err(ChatError::Denied(
            "session belongs to another agent profile",
        ));
    }
    if let Some(last) = history.last()
        && !matches!(
            last.state,
            RunState::Succeeded | RunState::Cancelled | RunState::Failed
        )
    {
        return Err(ChatError::Provider {
            run: last.run.as_str().into(),
            session: session.map_or("", SessionId::as_str).into(),
            reason: "previous session turn requires recovery or reconciliation",
            code: if last.state == RunState::BlockedUnknown {
                5
            } else {
                4
            },
        });
    }
    let session = match session {
        Some(s) => s.clone(),
        None => typed_id("ses")?,
    };
    let meta = TurnInfo {
        version: 1,
        session: session.clone(),
        ordinal: history.len(),
        parent: history.last().map(|turn| turn.run.clone()),
        agent: agent_id.into(),
    };
    let mut messages = vec![Message::System {
        content: agent.instructions.clone(),
    }];
    for turn in history {
        if let Some(answer) = turn.assistant {
            messages.push(Message::User { content: turn.user });
            messages.push(Message::Assistant {
                content: answer,
                tool_calls: vec![],
            });
        }
    }
    messages.push(Message::User {
        content: input.into(),
    });
    let context_bytes = serde_json::to_vec(&messages)?;
    // Conservative reservation for UTF-8 text plus per-message framing, until a pinned tokenizer is available.
    let input_bound = u32::try_from(context_bytes.len() + messages.len() * 16)
        .map_err(|_| ChatError::Input("context too large"))?;
    let output = agent
        .limits
        .max_tokens
        .checked_sub(input_bound)
        .filter(|v| *v > 0)
        .ok_or(ChatError::Input("context exceeds agent token budget"))?;
    if context_bytes.len() > MAX_CONTEXT_BYTES {
        return Err(ChatError::Input("context byte limit exceeded"));
    }
    let timeout = Duration::from_secs(agent.limits.wall_seconds.into());
    let limits = Limits {
        timeout,
        ..Limits::default()
    };
    let client = InferenceClient::new(kind, endpoint, &model.model, false, limits)
        .map_err(|e| ChatError::Input(e.reason))?;
    let deadline = Instant::now() + timeout;
    let expires = SystemTime::now() + timeout;
    let context = store.put_artifact(JSON, &context_bytes)?;
    let user = store.put_artifact(JSON, &serde_json::to_vec(input)?)?;
    let turn = store.put_artifact(JSON, &serde_json::to_vec(&meta)?)?;
    let run: RunId = typed_id("run")?;
    let effect: EffectId = typed_id("fx")?;
    let active = Counter::default().next().ok_or(ChatError::Runtime)?;
    let adapter_revision = store.put_artifact(JSON, &serde_jcs::to_vec(model)?)?.digest;
    let agent_revision = store.put_artifact(JSON, &serde_jcs::to_vec(agent)?)?.digest;
    let toolset_revision = store.put_artifact(JSON, NO_TOOLS)?.digest;
    let policy = digest(format!("tenon-local-text-v1:{}", revision.revision()).as_bytes());
    // The reserved logical workspace grants no filesystem access.
    let sealed = SealedEffect::prepare(
        &Effect {
            version: 1,
            principal: store.owner_id()?,
            // Text-only turns use a session-scoped logical workspace without filesystem grants.
            workspace_id: session
                .as_str()
                .replacen("ses_", "ws_", 1)
                .parse()
                .map_err(|_| ChatError::Runtime)?,
            workspace_revision: digest(b"tenon-local-text-workspace-v1"),
            run_id: run.clone(),
            generation: active,
            effect_id: effect.clone(),
            operation: Operation::Inference {
                model_profile: agent.model.clone(),
                context_ref: context.digest,
                toolset_revision,
                max_output_tokens: output,
            },
            adapter_id: match kind {
                Endpoint::Mlx => "mlx",
                Endpoint::OpenRouter => "openrouter",
            }
            .into(),
            adapter_revision: adapter_revision.clone(),
            policy_revision: policy,
            capabilities: vec!["inference_request".into()],
            expires_at: timestamp(expires),
            idempotency: Idempotency::Opaque,
        },
        1 << 20,
    )?;
    let seal = store.put_artifact(JSON, sealed.canonical())?;
    let mut audit = Journal {
        run,
        session: session.clone(),
        effect,
        seal: seal.digest,
        seq: Counter::default(),
        generation: Counter::default(),
    };
    let admission = json!({
        "from": null, "to": "queued", "reason": "chat_admitted",
        "pinned_revisions": {
            "config": revision.revision(), "agent": agent_revision,
            "adapter": adapter_revision, "chat_turn": turn.digest,
        }
    });
    let admit = audit.event("run.transition", admission)?;
    let user_event = audit.message("user", &user.digest)?;
    audit.generation = active;
    let claim = audit.transition("queued", "running", "chat_claim")?;
    store.append_run_batch(&[admit, user_event, claim], Counter::default())?;
    let intent = [
        audit.effect(None, "prepared", "context_sealed", None)?,
        audit.effect(
            Some("prepared"),
            "authorized",
            "local_owner_text_chat",
            None,
        )?,
        audit.effect(
            Some("authorized"),
            "intent_recorded",
            "inference_requested",
            None,
        )?,
    ];
    store.append_run_batch(&intent, active)?;
    let current = ConfigRevision::load(config_path).ok();
    if current.as_ref().map(ConfigRevision::revision) != Some(revision.revision())
        || Instant::now() >= deadline
        || SystemTime::now() >= expires
    {
        return audit.failure(
            store,
            AttemptFailure {
                from: "intent_recorded",
                reason: "configuration changed or deadline expired",
                unknown: false,
                code: 3,
                reserved: agent.limits.max_tokens,
            },
        );
    }
    SealedEffect::verify_json(&store.read_artifact(&audit.seal)?, sealed.digest(), 1 << 20)?;
    let dispatch = audit.effect(
        Some("intent_recorded"),
        "dispatching",
        "dispatch_claim",
        None,
    )?;
    store.append_runner(&dispatch, active)?;
    let request = Request {
        messages,
        tools: Vec::new(),
        max_output_tokens: output,
    };
    let completion = tokio::time::timeout(
        deadline.saturating_duration_since(Instant::now()),
        client.complete(&request, secret.as_deref(), |text| on_delta(text)),
    )
    .await;
    let completion = match completion {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => {
            return audit.failure(
                store,
                AttemptFailure {
                    from: "dispatching",
                    reason: e.reason,
                    unknown: e.usage_unknown
                        || matches!(
                            e.class,
                            FailureClass::OutcomeUnknown | FailureClass::Timeout
                        ),
                    code: match e.class {
                        FailureClass::Denied => 3,
                        FailureClass::InvalidRequest => 2,
                        _ => 4,
                    },
                    reserved: agent.limits.max_tokens,
                },
            );
        }
        Err(_) => {
            return audit.failure(
                store,
                AttemptFailure {
                    from: "dispatching",
                    reason: "deadline exceeded after dispatch",
                    unknown: true,
                    code: 5,
                    reserved: agent.limits.max_tokens,
                },
            );
        }
    };
    audit
        .finish(
            store,
            completion,
            &adapter_revision,
            agent.limits.max_tokens,
        )
        .map_err(|_| ChatError::Provider {
            run: audit.run.as_str().into(),
            session: audit.session.as_str().into(),
            reason: "provider completed but its receipt could not be committed",
            code: 5,
        })
}

impl Journal {
    fn finish(
        &mut self,
        store: &mut Store,
        completion: tenon_inference::Completion,
        adapter_revision: &str,
        reservation: u32,
    ) -> Result<Answer> {
        let answer = store.put_artifact(JSON, &serde_json::to_vec(&completion.text)?)?;
        let usage = completion.usage.map(|u| {
            json!({
                "prompt_tokens": u.prompt_tokens.to_string(),
                "completion_tokens": u.completion_tokens.to_string(),
                "total_tokens": u.total_tokens.to_string(),
            })
        });
        let finish = match completion.finish {
            tenon_inference::FinishReason::Stop => "stop",
            tenon_inference::FinishReason::Length => "length",
            tenon_inference::FinishReason::ContentFilter => "content_filter",
            tenon_inference::FinishReason::ToolCalls => "tool_calls",
        };
        let evidence = json!({
            "effect_id": self.effect, "generation": self.generation, "seal": self.seal,
            "adapter_revision": adapter_revision, "observed_at": timestamp(SystemTime::now()),
            "disposition": "succeeded", "result_ref": answer.digest, "finish": finish,
            "usage": usage, "usage_unknown": usage.is_none(), "reserved_tokens": reservation,
        });
        let receipt = store.put_artifact(JSON, &serde_json::to_vec(&evidence)?)?;
        let final_events = [
            self.effect(
                Some("dispatching"),
                "succeeded",
                "provider_completed",
                Some(&receipt.digest),
            )?,
            self.message("assistant", &answer.digest)?,
            self.transition("running", "succeeded", "chat_completed")?,
        ];
        store.append_run_batch(&final_events, self.generation)?;
        Ok(Answer {
            run: self.run.clone(),
            session: self.session.clone(),
            text: completion.text,
            finish,
            usage,
        })
    }
}
