use super::*;
use crate::{
    config::{ConfigRevision, Provider},
    runs::{Authority, RunService, StartRun, StartSession},
};
use sha2::{Digest, Sha256};
use tenon_store::runs::{ParentNode, RunError};

pub(super) fn validate_profile<'a>(
    cfg: Option<&'a ConfigRevision>,
    id: &str,
) -> Result<&'a crate::config::Agent, Error> {
    let cfg = cfg.ok_or(Error::Denied)?.config();
    let agent = cfg.agents.get(id).ok_or(Error::Unsupported)?;
    let model = cfg.models.get(&agent.model).ok_or(Error::Unsupported)?;
    let selected_provider = match model.kind {
        Provider::Mlx => model.secret_ref.is_none(),
        Provider::Openrouter => {
            model.secret_ref.is_some() && agent.capabilities.contains("inference_request")
        }
        Provider::Codex => false,
    };
    if !selected_provider
        || !agent.tools.is_empty()
        || agent
            .capabilities
            .iter()
            .any(|cap| cap != "inference_request")
    {
        return Err(Error::Unsupported);
    }
    Ok(agent)
}
impl Coordinator<'_> {
    /// Record admitted child work for this pass and settle completed children.
    pub(super) fn agent(&mut self, execution: &ExecutionId, input: &Value) -> Result<(), Error> {
        let ordinal = execution.ordinal;
        let id = &execution.node;
        let n = self
            .graph
            .nodes
            .iter()
            .find(|n| &n.id == id)
            .ok_or(Error::Stale)?;
        if let Some(child) = self.store.workflow_child(self.run, id, ordinal)? {
            match child.state {
                RunState::Succeeded => {
                    let digest = child.output_ref.ok_or(Error::Stale)?;
                    let output = get(self.store, &digest)?;
                    if limit(&output).is_ok() {
                        self.engine
                            .complete(execution, Completion::Success(output))?;
                        self.node(
                            id,
                            NodePhase::Succeeded,
                            ordinal,
                            "agent_output",
                            Some(digest),
                        )?;
                        return Ok(());
                    }
                }
                RunState::Queued | RunState::Running | RunState::Cancelling => {
                    if !self.store.child_authorized(&child.run)? {
                        self.store.cancel_child(&child.run)?;
                        if child.state == RunState::Queued {
                            return Ok(());
                        }
                    }
                    self.pending_children.insert(id.clone(), Some(child.run));
                    return Ok(());
                }
                RunState::BlockedUnknown => {
                    self.engine.complete(execution, Completion::Unknown)?;
                    self.node(
                        id,
                        NodePhase::BlockedUnknown,
                        ordinal,
                        "agent_unknown",
                        None,
                    )?;
                    return Ok(());
                }
                _ => {}
            }
            self.engine.complete(
                execution,
                Completion::Failure {
                    output: None,
                    retry: tenon_kernel::workflow::RetryDisposition::Stop,
                },
            )?;
            self.node(id, NodePhase::Failed, ordinal, "agent_closed", None)?;
            return Ok(());
        }
        let profile = validate_profile(self.config, &n.target)?;
        let agent_deadline = self
            .now()
            .checked_add(SignedDuration::from_secs(
                profile.limits.wall_seconds.into(),
            ))
            .map_err(|_| Error::Limit)?;
        let deadline = self.deadline_for(id).min(agent_deadline);
        if deadline <= self.now() {
            self.engine.complete(
                execution,
                Completion::Failure {
                    output: None,
                    retry: tenon_kernel::workflow::RetryDisposition::Stop,
                },
            )?;
            return self.node(id, NodePhase::Failed, ordinal, "agent_deadline", None);
        }
        let generation = self.store.run_projection(self.run)?.generation;
        let owner = Authority::local(self.store)?;
        let mut svc = RunService::new(self.store, &owner, self.config);
        let identity = format!("{}/{}/{id}/{ordinal}", self.run.as_str(), generation.get());
        let key = format!("{:x}", Sha256::digest(identity.as_bytes()));
        let session = svc.start_session(
            StartSession {
                workspace_id: self.workspace.clone(),
                title: None,
            },
            &key,
        )?;
        let text = if input.as_object().is_some_and(|v| v.len() == 1)
            && let Some(text) = input["text"].as_str()
        {
            text.to_owned()
        } else {
            input.to_string()
        };
        let deadline = format!("{deadline:.3}");
        let parent = ParentNode {
            run: self.run,
            generation,
            node: id,
            ordinal,
            deadline: &deadline,
            tokens: profile.limits.max_tokens,
        };
        let admission = svc.start_bound_run(
            StartRun {
                session_id: session.id,
                agent: n.target.clone(),
                input: text,
                contract_revision: None,
            },
            &key,
            Some(&parent),
        );
        match admission {
            Ok(child) => {
                self.pending_children.insert(id.clone(), Some(child.id));
            }
            Err(RunError::Capacity) => {
                // Already admitted siblings can free capacity. Retry this node on the next pass.
                self.pending_children.insert(id.clone(), None);
            }
            Err(RunError::Invalid(_)) => {
                self.engine.complete(
                    execution,
                    Completion::Failure {
                        output: None,
                        retry: tenon_kernel::workflow::RetryDisposition::Stop,
                    },
                )?;
                self.node(
                    id,
                    NodePhase::Failed,
                    ordinal,
                    "agent_admission_rejected",
                    None,
                )?;
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}
