#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tenon_core::{Counter, EffectId, RunId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Queued,
    Running,
    AwaitingApproval,
    Verifying,
    Cancelling,
    Interrupted,
    BlockedUnknown,
    Cancelled,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub version: u32,
    pub run_id: RunId,
    pub seq: Counter,
    pub generation: Counter,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection_delta_ref: Option<String>,
    pub at: String,
    pub data: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caused_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_id: Option<EffectId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunTransition {
    pub from: Option<RunState>,
    pub to: RunState,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_revisions: Option<Map<String, Value>>,
}

pub mod workflow;

pub mod record;

pub mod contract;
pub mod json;
