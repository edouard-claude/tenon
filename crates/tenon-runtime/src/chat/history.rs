use super::{ChatError, JSON, MAX_CONTEXT_BYTES, MAX_HISTORY_TURNS, Result, TurnInfo, typed_id};
use serde::{Deserialize, Serialize};
use tenon_core::{Counter, RunId, SessionId};
use tenon_protocol::RunState;
use tenon_store::{FrozenSession, SessionLineage, Store};

#[derive(Debug, Serialize)]
pub struct HistoryTurn {
    pub source_session: SessionId,
    pub run: RunId,
    pub through_seq: Counter,
    pub agent: String,
    pub user: String,
    pub assistant: Option<String>,
    pub state: RunState,
}

// Only transcript references are captured. Future branch execution starts a fresh run.
#[derive(Serialize, Deserialize)]
pub(super) struct TurnSnapshot {
    pub(super) source_session: SessionId,
    pub(super) run: RunId,
    pub(super) through_seq: Counter,
    pub(super) agent: String,
    pub(super) user: String,
    pub(super) assistant: Option<String>,
    pub(super) state: RunState,
    pub(super) checkpoint: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct TranscriptSnapshot {
    version: u32,
    turns: Vec<TurnSnapshot>,
}

#[derive(Serialize)]
pub struct SessionExport {
    pub schema_version: u32,
    pub lineage_version: u32,
    pub session_id: SessionId,
    pub lineage: Option<SessionLineage>,
    pub turns: Vec<HistoryTurn>,
}

pub(super) fn transcript_refs(
    store: &Store,
    session: &SessionId,
    fork: Option<&FrozenSession>,
) -> Result<Vec<TurnSnapshot>> {
    let mut turns = if let Some(fork) = fork {
        let bytes = store.read_artifact(&fork.snapshot)?;
        if bytes.len() > 1 << 20 {
            return Err(tenon_store::Error::Invalid.into());
        }
        let snapshot: TranscriptSnapshot = serde_json::from_slice(&bytes)?;
        if snapshot.version != 1 || snapshot.turns.len() > MAX_HISTORY_TURNS {
            return Err(tenon_store::Error::Invalid.into());
        }
        snapshot.turns
    } else {
        Vec::new()
    };
    let refs = store.chat_turn_refs(session, (MAX_HISTORY_TURNS - turns.len() + 1) as u16)?;
    if refs.is_empty() && fork.is_none() && !store.managed_session_exists(session)? {
        return Err(ChatError::Input("unknown chat session"));
    }
    if turns.len() + refs.len() > MAX_HISTORY_TURNS {
        return Err(ChatError::Input("session history exceeds turn limit"));
    }
    let mut rows = Vec::with_capacity(refs.len());
    for row in refs {
        let bytes = store.read_artifact(&row.metadata)?;
        if bytes.len() > 4096 {
            return Err(tenon_store::Error::Invalid.into());
        }
        let meta: TurnInfo = serde_json::from_slice(&bytes)?;
        if meta.version != 1 || &meta.session != session {
            return Err(tenon_store::Error::Invalid.into());
        }
        rows.push((meta, row));
    }
    rows.sort_by_key(|(meta, _)| meta.ordinal);
    for (meta, row) in rows {
        if meta.ordinal != turns.len() || meta.parent.as_ref() != turns.last().map(|t| &t.run) {
            return Err(tenon_store::Error::Invalid.into());
        }
        let run: RunId = row.run.parse().map_err(|_| tenon_store::Error::Invalid)?;
        let projection = store.run_projection(&run)?;
        let checkpoint = store.last_run_checkpoint(&run, projection.last_seq)?;
        turns.push(TurnSnapshot {
            source_session: session.clone(),
            run,
            agent: meta.agent,
            through_seq: projection.last_seq,
            user: row.input,
            assistant: row.output,
            state: projection.state.ok_or(tenon_store::Error::Invalid)?,
            checkpoint,
        });
    }
    Ok(turns)
}

pub fn history(store: &Store, session: &SessionId) -> Result<Vec<HistoryTurn>> {
    transcript(store, session, MAX_CONTEXT_BYTES)
}

fn transcript(store: &Store, session: &SessionId, limit: usize) -> Result<Vec<HistoryTurn>> {
    let fork = store.session_fork(session)?;
    let refs = transcript_refs(store, session, fork.as_ref())?;
    let mut size = 0usize;
    let mut text = |digest: &str| -> Result<String> {
        let bytes = store.read_artifact(digest)?;
        size += bytes.len();
        if size > limit {
            return Err(ChatError::Input("session history exceeds byte limit"));
        }
        Ok(serde_json::from_slice(&bytes)?)
    };
    refs.into_iter()
        .map(|r| {
            Ok(HistoryTurn {
                source_session: r.source_session,
                run: r.run,
                through_seq: r.through_seq,
                agent: r.agent,
                user: text(&r.user)?,
                assistant: r.assistant.as_deref().map(&mut text).transpose()?,
                state: r.state,
            })
        })
        .collect()
}

pub fn export(store: &Store, session: &SessionId) -> Result<SessionExport> {
    let lineage = store.session_fork(session)?.map(|fork| fork.lineage);
    Ok(SessionExport {
        schema_version: 1,
        lineage_version: 1,
        session_id: session.clone(),
        lineage,
        // A completed last turn can grow beyond the context budget used at admission.
        turns: transcript(
            store,
            session,
            MAX_CONTEXT_BYTES + 2 * tenon_store::MAX_ARTIFACT_BYTES,
        )?,
    })
}

/// Creates a branch with a frozen transcript prefix. No runner or executor is called here.
pub fn fork(
    store: &mut Store,
    source: &SessionId,
    run: &RunId,
    seq: Counter,
) -> Result<SessionLineage> {
    let parent = store.session_fork(source)?;
    let mut turns = transcript_refs(store, source, parent.as_ref())?;
    let index = turns
        .iter()
        .position(|turn| &turn.run == run)
        .ok_or(ChatError::Input(
            "run does not belong to the selected session history",
        ))?;
    turns.truncate(index + 1);
    let mut target = turns.pop().ok_or(tenon_store::Error::Invalid)?;
    if seq.get() > target.through_seq.get() {
        return Err(ChatError::Input("sequence exceeds the visible run history"));
    }
    let prefix = store.chat_prefix(&target.source_session, run, seq)?;
    let agent = target.agent.clone();
    let inherited_checkpoint = if &target.source_session == source {
        turns
            .iter()
            .rev()
            .filter(|turn| &turn.source_session == source)
            .find_map(|turn| turn.checkpoint.clone())
            .or_else(|| {
                parent
                    .as_ref()
                    .and_then(|fork| fork.lineage.checkpoint.clone())
            })
    } else {
        turns.iter().rev().find_map(|turn| turn.checkpoint.clone())
    };
    let checkpoint = prefix.checkpoint.clone().or(inherited_checkpoint);
    if let Some(user) = prefix.user {
        target.user = user;
        target.assistant = prefix.assistant;
        target.through_seq = seq;
        target.state = prefix.state.ok_or(tenon_store::Error::Invalid)?;
        target.checkpoint = prefix.checkpoint;
        turns.push(target);
    }
    let frozen = TranscriptSnapshot { version: 1, turns };
    let snapshot = store.put_artifact(JSON, &serde_json::to_vec(&frozen)?)?;
    let record = FrozenSession {
        lineage: SessionLineage {
            session_id: typed_id("ses")?,
            source_session: source.clone(),
            source_run: run.clone(),
            source_seq: seq,
            checkpoint,
        },
        snapshot: snapshot.digest,
        agent,
    };
    store.publish_fork(&record)?;
    Ok(record.lineage)
}
