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
        | (Some(AwaitingApproval), Running | Failed | Cancelling | Interrupted)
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

pub mod workflow;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Projection {
    pub state: Option<RunState>,
    pub generation: Counter,
    pub last_seq: Counter,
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
        validate_edge(transition.from, transition.to)?;
        let resume = self.state == Some(RunState::Interrupted)
            && matches!(transition.to, RunState::Queued | RunState::Cancelling);
        let generation = if resume {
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
        Ok(Self {
            state: Some(transition.to),
            generation,
            last_seq: event.seq,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Projection, ReduceError, RunState};
    use tenon_core::Counter;
    use tenon_protocol::{Event, RunTransition};

    #[test]
    fn resumed_run_rejects_the_previous_generation() {
        let previous = Projection {
            state: Some(RunState::Interrupted),
            generation: Counter::default(),
            last_seq: "3".to_owned().try_into().unwrap(),
        };
        let transition = RunTransition {
            from: previous.state,
            to: RunState::Queued,
            reason: "resume".to_owned(),
            pinned_revisions: None,
        };
        let mut event = Event {
            version: 1,
            run_id: "run_00000000000000000000000000".parse().unwrap(),
            seq: previous.last_seq.next().unwrap(),
            generation: previous.generation,
            kind: "run.transition".to_owned(),
            at: "2026-01-01T00:00:00Z".to_owned(),
            data: Default::default(),
            caused_by: None,
            effect_id: None,
        };
        assert!(matches!(
            previous.fold(&event, &transition),
            Err(ReduceError::Stale)
        ));
        event.generation = previous.generation.next().unwrap();
        let resumed = previous.fold(&event, &transition).unwrap();
        assert_eq!(resumed.generation, event.generation);
        assert_eq!(resumed.last_seq, event.seq);
    }
}
