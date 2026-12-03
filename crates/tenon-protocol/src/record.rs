use crate::{Event, RunTransition};
use serde::Deserialize;
use tenon_core::Counter;

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", content = "data")]
pub enum Record {
    #[serde(rename = "run.transition")]
    RunTransition(RunTransition),
    #[serde(rename = "attempt.transition")]
    AttemptTransition(AttemptTransition),
    #[serde(rename = "effect.transition")]
    EffectTransition(EffectTransition),
    #[serde(rename = "node.transition")]
    NodeTransition(NodeTransition),
    #[serde(rename = "approval.decision")]
    ApprovalDecision(ApprovalDecision),
    #[serde(rename = "workspace.checkpoint")]
    WorkspaceCheckpoint(WorkspaceCheckpoint),
    #[serde(rename = "verification.result")]
    VerificationResult(VerificationResult),
    #[serde(rename = "message.finalized")]
    MessageFinalized(MessageFinalized),
}

impl Event {
    pub fn record(&self) -> Result<Record, serde_json::Error> {
        serde_json::from_value(serde_json::json!({"kind": self.kind, "data": self.data}))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CriterionResult {
    pub criterion_id: String,
    pub status: Verdict,
    pub evidence_refs: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptState {
    Created,
    Active,
    Completed,
    Aborted,
    Lost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectState {
    Prepared,
    AwaitingApproval,
    Authorized,
    Denied,
    IntentRecorded,
    Dispatching,
    Unsent,
    Succeeded,
    Failed,
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    Pending,
    Ready,
    Running,
    WaitingGate,
    BlockedUnknown,
    Skipped,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Grant,
    Deny,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Inconclusive,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptTransition {
    pub from: Option<AttemptState>,
    pub to: AttemptState,
    pub reason: String,
    pub adapter_revision: String,
    pub runner_ref: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectTransition {
    pub from: Option<EffectState>,
    pub to: EffectState,
    pub reason: String,
    pub effect_id: String,
    pub seal: String,
    pub receipt_ref: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeTransition {
    pub from: Option<NodeState>,
    pub to: NodeState,
    pub reason: String,
    pub workflow_revision: String,
    pub node_id: String,
    pub ordinal: Counter,
    pub output_ref: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalDecision {
    pub effect_id: String,
    pub approval_id: String,
    pub seal: String,
    pub decision: Decision,
    pub principal: String,
    pub expires_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCheckpoint {
    pub workspace_id: String,
    pub revision: String,
    pub checkpoint: String,
    pub source_checkpoint: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationResult {
    pub contract_revision: String,
    pub verifier_revision: String,
    pub candidate_ref: String,
    pub correction_ordinal: Counter,
    pub criteria: Vec<CriterionResult>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageFinalized {
    pub session_id: String,
    pub message_id: String,
    pub role: MessageRole,
    pub content_ref: String,
    pub tool_call_id: Option<String>,
}
