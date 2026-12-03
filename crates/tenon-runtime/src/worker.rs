//! A home owner shares one store across its transports and workers. Only local database phases
//! run under the mutex. The provider future has no database handle.
mod live;
use crate::{
    chat::{self, ChatError},
    config::{ConfigRevision, Provider},
    runs::{Authority, RunError, RunView},
};
pub use live::{LiveText, Preview};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tenon_core::RunId;
use tenon_protocol::RunState;
use tenon_store::Store;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WorkerError {
    #[error(transparent)]
    Control(#[from] RunError),
    #[error(transparent)]
    Store(#[from] tenon_store::Error),
    #[error(transparent)]
    Chat(#[from] ChatError),
    #[error("worker configuration unavailable")]
    Config,
    #[error("store worker unavailable")]
    Unavailable,
}
type Result<T> = std::result::Result<T, WorkerError>;
type Shared = Arc<Mutex<Store>>;
async fn access<T: Send + 'static>(
    store: Shared,
    op: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || {
        let mut db = store.lock().map_err(|_| WorkerError::Unavailable)?;
        op(&mut db)
    })
    .await
    .map_err(|_| WorkerError::Unavailable)?
}

pub(crate) enum Work {
    Idle,
    Rejected(RunView),
    Dispatch(Box<chat::Prepared>),
}

pub(crate) fn claim(store: &mut Store, path: &Path, selected: Option<&RunId>) -> Result<Work> {
    if !store.has_queued_request()? {
        return Ok(Work::Idle);
    }
    let revision = ConfigRevision::load(path).map_err(|_| WorkerError::Config)?;
    let cfg = revision.config();
    let agents = cfg
        .agents
        .iter()
        .filter(|(_, a)| {
            matches!(
                cfg.models[&a.model].kind,
                Provider::Mlx | Provider::Openrouter
            )
        })
        .map(|(id, _)| id.as_str())
        .collect::<Vec<_>>();
    let Some(job) = store.next_text_request(selected, &agents, cfg.limits.max_runs.unwrap_or(1))?
    else {
        return Ok(Work::Idle);
    };
    let guard = store.verify_text_request(&job, revision.revision());
    let failure = match guard {
        Ok(()) => {
            let bytes = store.read_artifact(&job.input_ref)?;
            let input = serde_json::from_slice::<String>(&bytes)
                .map_err(|_| WorkerError::Store(tenon_store::Error::InvalidArtifact))?;
            match chat::prepare(
                store,
                path,
                &revision,
                &job.agent,
                Some(&job.view.session_id),
                &input,
                Some(&job),
            ) {
                Ok(turn) => return Ok(Work::Dispatch(Box::new(turn))),
                Err(ChatError::Input(_)) => "invalid_text_request",
                Err(ChatError::Denied(_)) => "authority_denied",
                Err(ChatError::Provider { .. })
                    if store.run_projection(&job.view.id)?.state == Some(RunState::Failed) =>
                {
                    return Ok(Work::Rejected(
                        store.run_view(&Authority::local(store)?, &job.view.id)?,
                    ));
                }
                Err(ChatError::Provider { .. }) => "session_requires_reconciliation",
                Err(error) => return Err(error.into()),
            }
        }
        Err(RunError::Denied) => "authority_denied",
        Err(RunError::Conflict(_)) => "prior_effect_requires_new_turn",
        Err(error) => return Err(error.into()),
    };
    store.reject_text_request(&job, failure)?;
    Ok(Work::Rejected(
        store.run_view(&Authority::local(store)?, &job.view.id)?,
    ))
}

/// Execute one eligible, admitted text run, optionally selecting its ID. None means no eligible
/// claim or no capacity. A cancelled opaque request stays quarantined until evidence arrives.
pub async fn run_one(
    store: Shared,
    config_path: PathBuf,
    run: Option<RunId>,
) -> Result<Option<RunView>> {
    let turn = match access(store.clone(), move |db| {
        claim(db, &config_path, run.as_ref())
    })
    .await?
    {
        Work::Idle => return Ok(None),
        Work::Rejected(view) => return Ok(Some(view)),
        Work::Dispatch(turn) => turn,
    };
    Ok(Some(dispatch(store, *turn, None).await?))
}

async fn dispatch(
    store: Shared,
    mut turn: chat::Prepared,
    live: Option<LiveText>,
) -> Result<RunView> {
    let (id, generation) = turn.fence();
    let id = id.clone();
    let preview = live.and_then(|hub| hub.begin(&id, generation, turn.assistant_message()));
    loop {
        let cancelled = turn.uncertain("cancelled after dispatch without receipt");
        let outcome = {
            let provider = turn.infer(|text| {
                if let Some(active) = &preview {
                    active.push(text);
                }
            });
            tokio::pin!(provider);
            loop {
                tokio::select! {
                    result=&mut provider => break result,
                    _=tokio::time::sleep(Duration::from_millis(80))=>{
                        let checked=id.clone();
                        let (state,parent_ok)=access(store.clone(),move|db|Ok((db.run_projection(&checked)?,db.child_authorized(&checked)?))).await?;
                        if state.generation!=generation||!state.attempt_active{return Err(tenon_store::Error::Stale.into());}
                        if state.cancel_requested || !parent_ok {break Err(cancelled);}
                    }
                }
            }
        };
        let id = id.clone();
        let (continued, done) = access(store.clone(), move |db| {
            let finished = match turn.settle(db, outcome) {
                Ok(answer) => answer.is_some(),
                Err(ChatError::Provider { .. }) => true,
                Err(e) => return Err(e.into()),
            };
            let view = if finished {
                let view = db.run_view(&Authority::local(db)?, &id)?;
                if matches!(view.state, RunState::Running | RunState::Cancelling) {
                    return Err(WorkerError::Unavailable);
                }
                Some(view)
            } else {
                None
            };
            Ok((turn, view))
        })
        .await?;
        if let Some(view) = done {
            return Ok(view);
        }
        turn = continued;
    }
}

/// Runs a bounded worker until its owner aborts the task. A forced shutdown during dispatch
/// leaves durable recovery evidence. Call Store::recover_now once at home startup.
pub fn spawn_worker(store: Shared, config_path: PathBuf) -> tokio::task::JoinHandle<()> {
    spawn_worker_with_updates(store, config_path, LiveText::default())
}
pub fn spawn_worker_with_updates(
    store: Shared,
    config_path: PathBuf,
    live: LiveText,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut active = tokio::task::JoinSet::new();
        loop {
            // Reap completed tasks even if the input queue stays nonempty.
            while active.try_join_next().is_some() {}
            let path = config_path.clone();
            let idle = match access(store.clone(), move |db| claim(db, &path, None)).await {
                Ok(Work::Dispatch(turn)) => {
                    active.spawn(dispatch(store.clone(), *turn, Some(live.clone())));
                    continue;
                }
                Ok(Work::Rejected(_)) => continue,
                Ok(Work::Idle) => Duration::from_millis(250),
                Err(_) => Duration::from_secs(1),
            };
            tokio::select! {
                _=tokio::time::sleep(idle)=>{},
                _=active.join_next(),if !active.is_empty()=>{},
            }
        }
    })
}
