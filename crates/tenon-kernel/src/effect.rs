use tenon_protocol::record::{EffectState, EffectTransition};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum InvalidEffect {
    #[error("effect source state differs from the committed state")]
    Stale,
    #[error("effect seal differs from the prepared seal")]
    Seal,
    #[error("invalid effect transition from {0:?} to {1:?}")]
    Edge(Option<EffectState>, EffectState),
}

pub fn validate_transition(
    prior: Option<&EffectTransition>,
    next: &EffectTransition,
) -> Result<(), InvalidEffect> {
    use EffectState::{
        Authorized, AwaitingApproval, Denied, Dispatching, Failed, IntentRecorded, Prepared,
        Succeeded, Unknown, Unsent,
    };
    if prior.map(|row| row.to) != next.from {
        return Err(InvalidEffect::Stale);
    }
    if prior.is_some_and(|row| row.seal != next.seal) {
        return Err(InvalidEffect::Seal);
    }
    match (next.from, next.to) {
        (None, Prepared)
        | (Some(Prepared), AwaitingApproval | Authorized | Denied | Unsent)
        | (Some(AwaitingApproval), Authorized | Denied | Unsent)
        | (Some(Authorized), IntentRecorded | Unsent)
        | (Some(IntentRecorded), Dispatching | Unsent)
        | (Some(Dispatching), Succeeded | Failed | Unsent | Unknown)
        | (Some(Unknown), Succeeded | Failed | Unsent) => Ok(()),
        (from, to) => Err(InvalidEffect::Edge(from, to)),
    }
}
