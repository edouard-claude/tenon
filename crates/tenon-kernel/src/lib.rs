#![forbid(unsafe_code)]

use tenon_core::Counter;
use tenon_protocol::{Event, RunState, RunTransition};
use thiserror::Error;

#[derive(Debug, Error)]
#[error("invalid run transition from {from:?} to {to:?}")]
pub struct InvalidTransition {
    from: Option<RunState>,
    to: RunState,
}

/// Checks the state edge. The coordinator must enforce the guards before append.
pub fn validate_edge(from: Option<RunState>, to: RunState) -> Result<(), InvalidTransition> {
    use RunState::{
        AwaitingApproval, BlockedUnknown, Cancelled, Cancelling, Failed, Interrupted, Queued,
        Running, Succeeded, Verifying,
    };
    match (from, to) {
        (None, Queued)
        | (Some(Queued), Running | Cancelling)
        | (
            Some(Running),
            AwaitingApproval | Verifying | Succeeded | Failed | Cancelling | Interrupted
            | BlockedUnknown,
        )
        | (Some(AwaitingApproval), Running | Failed | Cancelling | Interrupted | BlockedUnknown)
        | (
            Some(Verifying),
            Running | Succeeded | Failed | Cancelling | Interrupted | BlockedUnknown,
        )
        | (Some(Cancelling), Cancelled | Interrupted | BlockedUnknown)
        | (Some(Interrupted), Queued | Cancelling | BlockedUnknown)
        | (Some(BlockedUnknown), Interrupted) => Ok(()),
        _ => Err(InvalidTransition { from, to }),
    }
}

pub mod effect;
pub mod workflow;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Projection {
    pub state: Option<RunState>,
    pub generation: Counter,
    pub last_seq: Counter,
    pub attempt_active: bool,
    pub cancel_requested: bool,
}

#[derive(Debug, Error)]
pub enum ReduceError {
    #[error(transparent)]
    Transition(#[from] InvalidTransition),
    #[error("event does not follow the current state, sequence or generation")]
    Stale,
}

impl Projection {
    pub fn fold(self, event: &Event, transition: &RunTransition) -> Result<Self, ReduceError> {
        use RunState::{
            BlockedUnknown, Cancelled, Cancelling, Failed, Interrupted, Queued, Running, Succeeded,
        };
        let quarantine_cancel = transition.from == Some(BlockedUnknown)
            && transition.to == BlockedUnknown
            && transition.reason == "cancel_requested";
        if !quarantine_cancel {
            validate_edge(transition.from, transition.to)?;
        }
        if self.cancel_requested
            && (quarantine_cancel
                || matches!(
                    transition.to,
                    Queued | Running | RunState::Verifying | Succeeded
                ))
        {
            return Err(ReduceError::Stale);
        }
        let claiming = self.state == Some(Queued) && transition.to == Running;
        let generation = if claiming {
            self.generation.next().ok_or(ReduceError::Stale)?
        } else {
            self.generation
        };
        if transition.from != self.state
            || self.last_seq.next() != Some(event.seq)
            || generation != event.generation
        {
            return Err(ReduceError::Stale);
        }
        let closed = matches!(
            transition.to,
            Interrupted | BlockedUnknown | Failed | Succeeded | Cancelled
        );
        Ok(Self {
            state: Some(transition.to),
            generation,
            last_seq: event.seq,
            attempt_active: (self.attempt_active || claiming) && !closed,
            cancel_requested: self.cancel_requested
                || quarantine_cancel
                || transition.to == Cancelling,
        })
    }
}

pub mod contract;
