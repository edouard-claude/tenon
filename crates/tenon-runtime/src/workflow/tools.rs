use super::*;
use crate::plugin_tools::{self, NodeOwner, Proposal};

pub(super) fn target(value: &str) -> Result<(&str, &str, &str), Error> {
    let (tool, revision) = value.split_once('@').ok_or(Error::Unsupported)?;
    let (id, op) = tool.split_once('/').ok_or(Error::Unsupported)?;
    if revision.len() != 64
        || !revision
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(Error::Unsupported);
    }
    Ok((id, op, revision))
}
pub(super) fn validate_target(store: &Store, value: &str) -> Result<(), Error> {
    let (id, op, revision) = target(value)?;
    let item = store
        .plugin_revision(id, Some(revision))
        .map_err(|_| Error::Unsupported)?;
    let manifest = get(store, &item.revision)?;
    let usable = manifest["capabilities"]
        .as_array()
        .is_some_and(Vec::is_empty)
        && manifest["operations"]
            .as_array()
            .is_some_and(|ops| ops.iter().any(|v| v["id"] == op && v["kind"] == "tool"));
    if !usable {
        return Err(Error::Unsupported);
    }
    Ok(())
}

impl Coordinator<'_> {
    pub(super) fn prepare_tool(
        &mut self,
        execution: &ExecutionId,
        inputs: &Value,
    ) -> Result<(), Error> {
        let n = self
            .graph
            .nodes
            .iter()
            .find(|n| n.id == execution.node)
            .ok_or(Error::Stale)?;
        let (id, op, revision) = target(&n.target)?;
        let bytes = wire::canonical(inputs)?;
        let ttl = self.remaining(&execution.node).num_seconds().clamp(1, 3600) as u32;
        transition(self.store, self.run, RunState::Running, "workflow_progress")?;
        let generation = self.store.run_projection(self.run)?.generation;
        let owner = NodeOwner {
            run: self.run,
            generation,
            revision: self.revision,
            node: &execution.node,
            ordinal: execution.ordinal,
        };
        let proposal = Proposal {
            workspace: self.workspace,
            plugin: id,
            revision,
            operation: op,
            input: &bytes,
            ttl_seconds: ttl,
        };
        match plugin_tools::prepare_for(self.store, proposal, Some(owner)) {
            Ok(prepared) => {
                let seal = prepared["seal"].as_str().ok_or(Error::Stale)?.to_owned();
                self.engine.wait_for_gate(execution)?;
                let p = self.nodes.get_mut(&execution.node).ok_or(Error::Stale)?;
                p.phase = NodePhase::WaitingGate;
                p.tool_seal = Some(seal);
                Ok(())
            }
            Err(plugin_tools::Error::Store(e)) if !matches!(e, tenon_store::Error::Stale) => {
                Err(Error::Store(e))
            }
            Err(_) => {
                self.engine.complete(
                    execution,
                    Completion::Failure {
                        output: None,
                        retry: tenon_kernel::workflow::RetryDisposition::Stop,
                    },
                )?;
                self.node(
                    &execution.node,
                    NodePhase::Failed,
                    execution.ordinal,
                    "tool_unavailable",
                    None,
                )
            }
        }
    }
    pub(super) fn poll_tools(&mut self, cancelling: bool) -> Result<(), Error> {
        let waits: Vec<_> = self
            .nodes
            .iter()
            .filter_map(|(id, p)| {
                p.tool_seal
                    .as_ref()
                    .map(|s| (id.clone(), p.ordinal, s.clone()))
            })
            .collect();
        for (id, ordinal, seal) in waits {
            let execution = ExecutionId {
                node: id.clone(),
                ordinal,
            };
            let mut view = plugin_tools::status(self.store, &seal)?;
            let state = view["transition"]["to"].as_str().ok_or(Error::Stale)?;
            let max_ms = view["limits"]["timeout_ms"].as_i64().ok_or(Error::Stale)?;
            let expired = self.remaining(&id).num_milliseconds() < max_ms
                || view["effect"]["expires_at"]
                    .as_str()
                    .ok_or(Error::Stale)?
                    .parse::<DateTime<Utc>>()
                    .map_err(|_| Error::Stale)?
                    <= timestamp();
            if matches!(state, "authorized" | "awaiting_approval") && (expired || cancelling) {
                plugin_tools::close_pending(self.store, &seal)?;
                view = plugin_tools::status(self.store, &seal)?;
            } else if state == "authorized" {
                transition(self.store, self.run, RunState::Running, "tool_granted")?;
                let remaining = self.remaining(&id).to_std().unwrap_or_default();
                let deadline = std::time::Instant::now()
                    .checked_add(remaining)
                    .ok_or(Error::Limit)?;
                match plugin_tools::dispatch_for(self.store, &seal, Some((&id, ordinal, deadline)))
                {
                    Ok(_) | Err(plugin_tools::Error::Guest(_) | plugin_tools::Error::Unknown) => {}
                    Err(
                        plugin_tools::Error::Denied
                        | plugin_tools::Error::Store(tenon_store::Error::Stale),
                    ) => plugin_tools::close_pending(self.store, &seal)?,
                    Err(e) => return Err(e.into()),
                }
                view = plugin_tools::status(self.store, &seal)?;
            }
            let (phase, reason, output) = match view["transition"]["to"].as_str() {
                Some("awaiting_approval") => continue,
                Some("succeeded") => {
                    let digest = view["receipt"]["output_ref"].as_str().ok_or(Error::Stale)?;
                    let value = get(self.store, digest)?;
                    if limit(&value).is_ok() {
                        self.engine.decide_gate(&execution, true)?;
                        self.engine
                            .complete(&execution, Completion::Success(value))?;
                        (
                            NodePhase::Succeeded,
                            "tool_receipt",
                            Some(digest.to_owned()),
                        )
                    } else {
                        self.engine.decide_gate(&execution, false)?;
                        (NodePhase::Failed, "output_limit", None)
                    }
                }
                Some("failed") if !expired && !cancelling => {
                    // A fresh capability-free guest instance cannot have called any host service.
                    // The next ordinal produces another sealed request and a separate owner decision.
                    self.engine.decide_gate(&execution, true)?;
                    self.engine.complete(
                        &execution,
                        Completion::Failure {
                            output: None,
                            retry: tenon_kernel::workflow::RetryDisposition::ProvenNoChanges,
                        },
                    )?;
                    let phase = self.engine.node_phase(&id).ok_or(Error::Stale)?;
                    (
                        phase,
                        if phase == NodePhase::Ready {
                            "tool_retry"
                        } else {
                            "tool_failed"
                        },
                        None,
                    )
                }
                Some("denied" | "unsent" | "failed") => {
                    self.engine.decide_gate(&execution, false)?;
                    (NodePhase::Failed, "tool_closed", None)
                }
                Some("unknown") => {
                    self.engine.complete(&execution, Completion::Unknown)?;
                    (NodePhase::BlockedUnknown, "tool_unknown", None)
                }
                _ => return Err(Error::Stale),
            };
            self.node(&id, phase, ordinal, reason, output)?;
        }
        Ok(())
    }
}
