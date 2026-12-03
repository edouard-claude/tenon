use crate::{Error, Store};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use tenon_core::{Counter, RunId, SessionId};
use tenon_protocol::RunState;

#[derive(Debug, Serialize)]
pub struct SessionLineage {
    pub session_id: SessionId,
    pub source_session: SessionId,
    pub source_run: RunId,
    pub source_seq: Counter,
    pub checkpoint: Option<String>,
}

pub struct FrozenSession {
    pub lineage: SessionLineage,
    pub agent: String,
    pub snapshot: String,
}

pub struct RunPrefix {
    pub state: Option<RunState>,
    pub user: Option<String>,
    pub assistant: Option<String>,
    pub checkpoint: Option<String>,
}

impl Store {
    pub fn session_fork(&self, id: &SessionId) -> Result<Option<FrozenSession>, Error> {
        let record=self.connection.query_row(
            "SELECT source_session,source_run,source_seq,checkpoint,agent,snapshot FROM session_forks WHERE session_id=?1",
            [id.as_str()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get(3)?,r.get(4)?,r.get(5)?))
        ).optional()?;
        record
            .map(|(source, run, seq, checkpoint, agent, snapshot)| {
                Ok(FrozenSession {
                    lineage: SessionLineage {
                        session_id: id.clone(),
                        source_session: source.parse().map_err(|_| Error::Invalid)?,
                        source_run: run.parse().map_err(|_| Error::Invalid)?,
                        source_seq: seq.try_into().map_err(|_| Error::Invalid)?,
                        checkpoint,
                    },
                    agent,
                    snapshot,
                })
            })
            .transpose()
    }

    pub fn publish_fork(&mut self, fork: &FrozenSession) -> Result<(), Error> {
        let info = &fork.lineage;
        let tx = self.connection.transaction()?;
        let changes = tx.execute(
            "INSERT INTO session_forks(session_id,source_session,source_run,source_seq,checkpoint,agent,snapshot)
             SELECT ?1,?2,?3,?4,?5,?6,?7 WHERE NOT EXISTS
             (SELECT 1 FROM views WHERE collection='message' AND json_extract(value,'$.session_id')=?1)",
            params![info.session_id.as_str(),info.source_session.as_str(),info.source_run.as_str(),String::from(info.source_seq),info.checkpoint,fork.agent,fork.snapshot])?;
        if changes != 1 {
            return Err(Error::Invalid);
        }
        tx.execute("INSERT INTO managed_sessions(id, workspace,title) SELECT ?1, workspace,title FROM managed_sessions WHERE id=?2",params![info.session_id.as_str(),info.source_session.as_str()])?;
        tx.commit()?;
        Ok(())
    }

    /// Reads only public message, checkpoint and state references at a durable cursor.
    pub fn chat_prefix(
        &self,
        owner: &SessionId,
        id: &RunId,
        seq: Counter,
    ) -> Result<RunPrefix, Error> {
        let key = seq.get().to_be_bytes();
        let mut stmt=self.connection.prepare("SELECT json_extract(envelope,'$.kind'),
            json_extract(envelope,'$.data.role'),json_extract(envelope,'$.data.content_ref'),
            json_extract(envelope,'$.data.to'),json_extract(envelope,'$.data.checkpoint') FROM events
            WHERE run_id=?1 AND seq<=?2 AND json_extract(envelope,'$.kind') IN
            ('run.transition','message.finalized','workspace.checkpoint')
             AND (json_extract(envelope,'$.kind')!='message.finalized' OR json_extract(envelope,'$.data.session_id')=?3)
             ORDER BY seq")?;
        let mut rows = stmt.query(params![id.as_str(), key.as_slice(), owner.as_str()])?;
        let mut prefix = RunPrefix {
            state: None,
            user: None,
            assistant: None,
            checkpoint: None,
        };
        while let Some(row) = rows.next()? {
            let kind: String = row.get(0)?;
            match kind.as_str() {
                "message.finalized" => match row.get::<_, String>(1)?.as_str() {
                    "user" => prefix.user = Some(row.get(2)?),
                    "assistant" => prefix.assistant = Some(row.get(2)?),
                    _ => {}
                },
                "run.transition" => {
                    prefix.state = Some(serde_json::from_value(row.get::<_, String>(3)?.into())?)
                }
                "workspace.checkpoint" => prefix.checkpoint = Some(row.get(4)?),
                _ => return Err(Error::Invalid),
            }
        }
        Ok(prefix)
    }

    pub fn last_run_checkpoint(&self, id: &RunId, seq: Counter) -> Result<Option<String>, Error> {
        let key = seq.get().to_be_bytes();
        self.connection.query_row(
            "SELECT json_extract(envelope,'$.data.checkpoint') FROM events WHERE run_id=?1 AND seq<=?2
             AND json_extract(envelope,'$.kind')='workspace.checkpoint' ORDER BY seq DESC LIMIT 1",
            params![id.as_str(),key.as_slice()],|r|r.get(0)).optional().map_err(Into::into)
    }
}
