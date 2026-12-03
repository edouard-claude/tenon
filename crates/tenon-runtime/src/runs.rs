use crate::config::{Agent, ConfigRevision, Model, Provider};
use serde_json::{Map, Value};
use tenon_core::{Counter, RunId};
use tenon_mcp::{RunCommand, ServiceError};
use tenon_protocol::Event;
pub use tenon_store::runs::{
    Authority, Role, RunError, RunView, SessionView, StartRun, StartSession,
};
use tenon_store::{
    Store,
    runs::{Admission, Control, ControlRequest},
};

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Inspection {
    pub run: RunView,
    pub pinned_revisions: Option<serde_json::Value>,
    pub admitted_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_definition: Option<Value>,
}

pub(crate) fn session_profiles<'a>(
    revision: &'a ConfigRevision,
    name: &str,
) -> Result<(&'a Agent, &'a Model), RunError> {
    let config = revision.config();
    let agent = config
        .agents
        .get(name)
        .ok_or(RunError::Invalid("unknown agent profile"))?;
    let model = config
        .models
        .get(&agent.model)
        .ok_or(RunError::Invalid("unknown model profile"))?;
    if matches!(model.kind, Provider::Codex) {
        return Err(RunError::Invalid(
            "Codex requires an explicit companion and file scope; use tenon delegate prepare",
        ));
    }
    Ok((agent, model))
}

/// A transport authenticates its principal before binding this service. Every operation rechecks its scope.
pub struct RunService<'a> {
    store: &'a mut Store,
    authority: &'a Authority,
    config: Option<&'a ConfigRevision>,
}

impl<'a> RunService<'a> {
    pub fn new(
        store: &'a mut Store,
        authority: &'a Authority,
        config: Option<&'a ConfigRevision>,
    ) -> Self {
        Self {
            store,
            authority,
            config,
        }
    }
    pub fn start_session(
        &mut self,
        request: StartSession,
        key: &str,
    ) -> Result<SessionView, RunError> {
        self.store
            .create_managed_session(self.authority, request, key)
    }
    pub fn start_profiled_session(
        &mut self,
        request: StartSession,
        key: &str,
        agent: &str,
        model: &str,
    ) -> Result<SessionView, RunError> {
        self.authority.authorize_write(self.store)?;
        let revision = self.config.ok_or(RunError::Unavailable)?;
        let (profile, adapter) = session_profiles(revision, agent)?;
        if profile.model != model || !crate::chat::supports_session_tools(profile, adapter) {
            return Err(RunError::Invalid(
                "Choisissez le modèle configuré pour ce profil d’agent.",
            ));
        }
        self.store
            .create_session_with_profile(self.authority, request, key, Some((agent, model)))
    }
    pub fn start_run(&mut self, request: StartRun, key: &str) -> Result<RunView, RunError> {
        self.start_bound_run(request, key, None)
    }
    pub(crate) fn start_bound_run(
        &mut self,
        request: StartRun,
        key: &str,
        parent: Option<&tenon_store::runs::ParentNode<'_>>,
    ) -> Result<RunView, RunError> {
        self.start_with_uploads(request, key, parent, &[])
    }
    pub fn start_uploaded_run(
        &mut self,
        request: StartRun,
        key: &str,
        uploads: &[tenon_store::uploads::TextUpload],
    ) -> Result<RunView, RunError> {
        self.start_with_uploads(request, key, None, uploads)
    }
    fn start_with_uploads(
        &mut self,
        request: StartRun,
        key: &str,
        parent: Option<&tenon_store::runs::ParentNode<'_>>,
        uploads: &[tenon_store::uploads::TextUpload],
    ) -> Result<RunView, RunError> {
        self.authority.authorize_write(self.store)?;
        let revision = self.config.ok_or(RunError::Unavailable)?;
        let config = revision.config();
        let (agent, model) = session_profiles(revision, &request.agent)?;
        self.store.admit_with_uploads(
            self.authority,
            request,
            key,
            Admission {
                config_revision: revision.revision(),
                agent_profile: &serde_jcs::to_vec(agent)?,
                model_profile: &serde_jcs::to_vec(model)?,
                max_queued: config.limits.max_queued.unwrap_or(128),
                max_input_bytes: config.limits.max_input_bytes.unwrap_or(1 << 20),
            },
            parent,
            uploads,
        )
    }
    pub fn status(&self, id: &RunId) -> Result<RunView, RunError> {
        self.store.run_view(self.authority, id)
    }
    pub fn inspect(&self, id: &RunId) -> Result<Inspection, RunError> {
        self.inspect_revision(id, None)
    }
    pub fn inspect_revision(
        &self,
        id: &RunId,
        revision: Option<&str>,
    ) -> Result<Inspection, RunError> {
        let run = self.status(id)?;
        let admission = self
            .store
            .events_after(id, Counter::default(), 1)?
            .pop()
            .ok_or(RunError::Unavailable)?;
        let workflow_definition = if let Some(rev) = revision {
            if self.authority.workspace.is_some() {
                return Err(RunError::Denied);
            }
            if rev.len() != 64 || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(RunError::Invalid("invalid revision"));
            }
            if admission.data["pinned_revisions"]["workflow"].as_str() != Some(rev) {
                return Err(RunError::NotFound);
            }
            Some(
                crate::workflow::admitted_definition(self.store, id, &admission)
                    .map_err(|_| RunError::Unavailable)?,
            )
        } else {
            None
        };
        let mut pins = admission.data.get("pinned_revisions").cloned();
        if self.authority.workspace.is_some()
            && let Some(Value::Object(fields)) = &mut pins
        {
            fields.retain(|key, value| {
                matches!(
                    key.as_str(),
                    "config" | "agent" | "adapter" | "workflow" | "contract" | "workspace"
                ) && value
                    .as_str()
                    .is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
            });
        }
        Ok(Inspection {
            run,
            pinned_revisions: pins,
            workflow_definition,
            admitted_at: admission.at,
        })
    }
    pub fn cancel(
        &mut self,
        id: &RunId,
        expected: Counter,
        key: &str,
    ) -> Result<RunView, RunError> {
        self.control(id, Control::Cancel, expected, key)
    }
    pub fn resume(
        &mut self,
        id: &RunId,
        expected: Counter,
        key: &str,
    ) -> Result<RunView, RunError> {
        self.control(id, Control::Resume, expected, key)
    }
    fn control(
        &mut self,
        id: &RunId,
        action: Control,
        expected: Counter,
        key: &str,
    ) -> Result<RunView, RunError> {
        self.store.control_run(
            self.authority,
            id,
            ControlRequest {
                action,
                expected,
                key,
                config: self.config.map(ConfigRevision::revision),
                queue_limit: self
                    .config
                    .and_then(|revision| revision.config().limits.max_queued)
                    .unwrap_or(128),
            },
        )
    }
    pub fn events(&self, id: &RunId, after: Counter, limit: u16) -> Result<Vec<Event>, RunError> {
        self.store.run_page(self.authority, id, after, limit)
    }
}

/// Two independently generated ULIDs carry 160 random bits.
pub fn request_key() -> String {
    format!("{}{}", ulid::Ulid::new(), ulid::Ulid::new())
}

impl RunService<'_> {
    pub fn mcp_command(&mut self, command: RunCommand) -> Result<Map<String, Value>, ServiceError> {
        let result = match command {
            RunCommand::Start {
                session_id,
                agent,
                input,
                contract_revision,
                idempotency_key,
            } => self.start_run(
                StartRun {
                    session_id,
                    agent,
                    input,
                    contract_revision,
                },
                &idempotency_key,
            ),
            RunCommand::Status { run_id } => self.status(&run_id),
            RunCommand::Cancel {
                run_id,
                expected_seq,
                idempotency_key,
            } => self.cancel(&run_id, expected_seq, &idempotency_key),
        }
        .map_err(|error| match error {
            RunError::Denied | RunError::NotFound => ServiceError::Denied,
            RunError::Conflict(_) => ServiceError::Conflict,
            RunError::Invalid(_) | RunError::TooLarge => ServiceError::Invalid,
            RunError::Unknown => ServiceError::OutcomeUnknown,
            _ => ServiceError::Unavailable,
        })?;
        serde_json::to_value(result)
            .and_then(serde_json::from_value)
            .map_err(|_| ServiceError::Unavailable)
    }
}

impl tenon_mcp::RunService for RunService<'_> {
    async fn execute(&mut self, command: RunCommand) -> Result<Map<String, Value>, ServiceError> {
        self.mcp_command(command)
    }
}
