use crate::{Error, Store, Writer, write_event};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use tenon_core::{Counter, RunId, SessionId};
use tenon_protocol::Event;

pub struct ChatTurnRefs {
    pub run: String,
    pub metadata: String,
    pub input: String,
    pub output: Option<String>,
}

impl Store {
    /// Atomically record events for one run, checking its fence for every row.
    pub fn append_run_batch(&mut self, events: &[Event], expected: Counter) -> Result<(), Error> {
        let Some(first) = events.first() else {
            return Err(Error::Invalid);
        };
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut generation = expected;
        for event in events {
            if event.run_id != first.run_id {
                return Err(Error::Invalid);
            }
            write_event(&tx, event, generation, Writer::Coordinator)?;
            generation = event.generation;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn managed_session_exists(&self, id: &SessionId) -> Result<bool, Error> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM managed_sessions WHERE id=?1)",
            [id.as_str()],
            |r| r.get(0),
        )?)
    }

    /// Includes admitted text and workflow runs before they produce a chat transcript.
    pub fn latest_session_run(&self, session: &SessionId) -> Result<Option<RunId>, Error> {
        let id: Option<String> = self
            .connection
            .query_row(
                "SELECT run_id FROM (
            SELECT run_id FROM run_requests WHERE session_id=?1 UNION ALL
            SELECT run_id FROM workflow_sessions WHERE session_id=?1) ORDER BY run_id DESC LIMIT 1",
                [session.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        id.map(|id| id.parse().map_err(|_| Error::Invalid))
            .transpose()
    }

    pub fn session_request_text(
        &self,
        session: &SessionId,
        run: &RunId,
    ) -> Result<Option<(String, String)>, Error> {
        let row: Option<(String, String)> = self
            .connection
            .query_row(
                "SELECT agent,input_ref FROM run_requests WHERE session_id=?1 AND run_id=?2",
                params![session.as_str(), run.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(agent, input)| Ok((agent, serde_json::from_slice(&self.read_artifact(&input)?)?)))
            .transpose()
    }

    /// Display the model actually pinned by the worker and the provider's recorded
    /// assistant text during a tool round, before a final answer exists.
    pub fn chat_run_presentation(
        &self,
        run: &RunId,
    ) -> Result<(Option<String>, Option<String>), Error> {
        let (model,receipt):(Option<String>,Option<String>)=self.connection.query_row(
            "SELECT (SELECT json_extract(envelope,'$.data.pinned_revisions.adapter') FROM events
                     WHERE run_id=?1 AND json_type(envelope,'$.data.pinned_revisions.chat_turn')='text' ORDER BY seq LIMIT 1),
                    (SELECT json_extract(envelope,'$.data.receipt_ref') FROM events WHERE run_id=?1 AND
                     json_extract(envelope,'$.data.reason')='provider_tool_calls' AND json_extract(envelope,'$.data.to')='succeeded' ORDER BY seq DESC LIMIT 1)",
            [run.as_str()], |r|Ok((r.get(0)?,r.get(1)?)))?;
        let object = |digest: &str, limit: u32| -> Result<serde_json::Value, Error> {
            self.read_artifact_with_limit(digest, limit)?
                .map(|b| serde_json::from_slice(&b))
                .transpose()
                .map(|v| v.unwrap_or_default())
                .map_err(Into::into)
        };
        let model = model
            .map(|digest| object(&digest, 65536))
            .transpose()?
            .and_then(|v| v["model"].as_str().map(str::to_owned));
        let text = if let Some(receipt) = receipt {
            let r = object(&receipt, 16384)?;
            if let Some(result) = r["result_ref"].as_str() {
                let msg = object(result, 1 << 20)?;
                if msg["role"] == "assistant" {
                    msg["content"].as_str().map(str::to_owned)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        Ok((model, text))
    }

    pub fn list_chat_sessions(
        &self,
        after: Option<&SessionId>,
        limit: u8,
    ) -> Result<Vec<SessionId>, Error> {
        self.session_ids_after(after, u16::from(limit.min(100)))
    }
    pub fn session_ids_after(
        &self,
        after: Option<&SessionId>,
        limit: u16,
    ) -> Result<Vec<SessionId>, Error> {
        let mut stmt = self.connection.prepare(
            "SELECT DISTINCT json_extract(m.value,'$.session_id') AS sid FROM views m
            JOIN views a ON a.run_id=m.run_id AND a.collection='run' AND a.key='admission'
            WHERE m.collection='message' AND json_extract(m.value,'$.session_id')>?1
              AND json_extract(a.value,'$.pinned_revisions.chat_turn') IS NOT NULL
            UNION SELECT session_id AS sid FROM session_forks WHERE session_id>?1
            UNION SELECT id AS sid FROM managed_sessions WHERE id>?1
            ORDER BY sid LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![after.map_or("", SessionId::as_str), limit.min(101)],
            |r| r.get::<_, String>(0),
        )?;
        rows.map(|v| v?.parse().map_err(|_| Error::Invalid))
            .collect()
    }

    pub fn chat_turn_refs(
        &self,
        session: &SessionId,
        limit: u16,
    ) -> Result<Vec<ChatTurnRefs>, Error> {
        let mut stmt=self.connection.prepare("SELECT m.run_id, coalesce(json_extract(a.value,'$.pinned_revisions.chat_turn'),(
            SELECT json_extract(e.envelope,'$.data.pinned_revisions.chat_turn') FROM events e WHERE e.run_id=m.run_id
            AND json_extract(e.envelope,'$.data.pinned_revisions.chat_turn') IS NOT NULL ORDER BY e.seq LIMIT 1)) AS turn_meta,
          max(CASE json_extract(m.value,'$.role') WHEN 'user' THEN json_extract(m.value,'$.content_ref') END),
          max(CASE json_extract(m.value,'$.role') WHEN 'assistant' THEN json_extract(m.value,'$.content_ref') END)
          FROM views m JOIN views a ON a.run_id=m.run_id AND a.collection='run' AND a.key='admission'
          WHERE m.collection='message' AND json_extract(m.value,'$.session_id')=?1
          GROUP BY m.run_id HAVING turn_meta IS NOT NULL LIMIT ?2")?;
        stmt.query_map(params![session.as_str(), limit], |r| {
            Ok(ChatTurnRefs {
                run: r.get(0)?,
                metadata: r.get(1)?,
                input: r.get(2)?,
                output: r.get(3)?,
            })
        })?
        .collect::<Result<_, _>>()
        .map_err(Into::into)
    }
}
