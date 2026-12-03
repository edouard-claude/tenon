#![forbid(unsafe_code)]

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    path::Path,
    time::Duration,
};
use tenon_core::{Counter, RunId};
use tenon_kernel::{Projection, ReduceError};
use tenon_protocol::{Event, RunTransition};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("another runtime owns this Tenon home")]
    Busy,
    #[error("unsupported store version {0}")]
    Version(i64),
    #[error("stale generation or journal sequence")]
    Stale,
    #[error("journal and run projection disagree for {0}")]
    ProjectionMismatch(String),
    #[error("invalid or inconsistent journal event")]
    Invalid,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Transition(#[from] tenon_kernel::InvalidTransition),
}

pub struct Store {
    connection: Connection,
    _ownership: File,
}

impl Store {
    /// Acquires the home lock before opening or initializing SQLite.
    pub fn open(home: &Path) -> Result<Self, Error> {
        fs::create_dir_all(home)?;
        let ownership = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(home.join("owner.lock"))?;
        match ownership.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::Busy),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }

        let mut connection = Connection::open(home.join("tenon.sqlite"))?;
        connection.busy_timeout(Duration::from_secs(2))?;
        let version = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if !matches!(version, 0 | 1) {
            return Err(Error::Version(version));
        }
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
        )?;
        if version == 0 {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            transaction.execute_batch(
                "CREATE TABLE runs (
                    run_id TEXT PRIMARY KEY,
                    state TEXT NOT NULL,
                    generation TEXT NOT NULL,
                    last_seq TEXT NOT NULL
                ) STRICT;
                CREATE TABLE events (
                    run_id TEXT NOT NULL REFERENCES runs(run_id),
                    seq BLOB NOT NULL CHECK (length(seq) = 8),
                    envelope TEXT NOT NULL,
                    PRIMARY KEY (run_id, seq)
                ) STRICT;
                PRAGMA user_version=1;",
            )?;
            transaction.commit()?;
        }
        Ok(Self {
            connection,
            _ownership: ownership,
        })
    }

    /// Appends a run transition and updates its projection in the same transaction.
    pub fn append(&mut self, event: &Event, expected_generation: Counter) -> Result<(), Error> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = transaction
            .query_row(
                "SELECT state, generation, last_seq FROM runs WHERE run_id = ?1",
                [event.run_id.as_str()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let transition = decode(event)?;
        let projection = match previous {
            Some((state, generation, last_seq)) => read_projection(state, generation, last_seq)?,
            None => Projection::default(),
        };
        if projection.generation != expected_generation {
            return Err(Error::Stale);
        }
        projection
            .fold(event, &transition)
            .map_err(|error| match error {
                ReduceError::Stale => Error::Stale,
                ReduceError::Transition(error) => Error::Transition(error),
            })?;
        transaction.execute(
            "INSERT INTO runs (run_id, state, generation, last_seq) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(run_id) DO UPDATE SET state = excluded.state,
                generation = excluded.generation, last_seq = excluded.last_seq",
            params![
                event.run_id.as_str(),
                serde_json::to_string(&transition.to)?,
                String::from(event.generation),
                String::from(event.seq)
            ],
        )?;
        transaction.execute(
            "INSERT INTO events (run_id, seq, envelope) VALUES (?1, ?2, ?3)",
            params![
                event.run_id.as_str(),
                event.seq.get().to_be_bytes().as_slice(),
                serde_json::to_string(event)?
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Reconstructs projections with the same reducer used for append.
    pub fn verify_projections(&self) -> Result<(), Error> {
        let mut runs = self
            .connection
            .prepare("SELECT run_id, state, generation, last_seq FROM runs ORDER BY run_id")?;
        let mut events = self
            .connection
            .prepare("SELECT seq, envelope FROM events WHERE run_id = ?1 ORDER BY seq")?;
        let mut run_rows = runs.query([])?;
        while let Some(run) = run_rows.next()? {
            let id: String = run.get(0)?;
            let expected = read_projection(run.get(1)?, run.get(2)?, run.get(3)?)?;
            let mut actual = Projection::default();
            let mut event_rows = events.query([&id])?;
            while let Some(row) = event_rows.next()? {
                let key: Vec<u8> = row.get(0)?;
                let envelope: String = row.get(1)?;
                let event: Event = serde_json::from_str(&envelope)?;
                if event.run_id.as_str() != id || key != event.seq.get().to_be_bytes() {
                    return Err(Error::ProjectionMismatch(id));
                }
                actual = actual
                    .fold(&event, &decode(&event)?)
                    .map_err(|_| Error::ProjectionMismatch(id.clone()))?;
            }
            if actual != expected {
                return Err(Error::ProjectionMismatch(id));
            }
        }
        let foreign_key_violation = self
            .connection
            .query_row("PRAGMA foreign_key_check", [], |_| Ok(()))
            .optional()?;
        if foreign_key_violation.is_some() {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    pub fn events_after(
        &self,
        run: &RunId,
        cursor: Counter,
        limit: u16,
    ) -> Result<Vec<Event>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT envelope FROM events WHERE run_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![
                run.as_str(),
                cursor.get().to_be_bytes().as_slice(),
                limit.min(1000)
            ],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }
}

fn decode(event: &Event) -> Result<RunTransition, Error> {
    if event.version != 1 || event.kind != "run.transition" || event.effect_id.is_some() {
        return Err(Error::Invalid);
    }
    let transition: RunTransition =
        serde_json::from_value(serde_json::Value::Object(event.data.clone()))?;
    if transition.reason.is_empty()
        || transition.from.is_none() != transition.pinned_revisions.is_some()
    {
        return Err(Error::Invalid);
    }
    Ok(transition)
}

fn read_projection(
    state: String,
    generation: String,
    last_seq: String,
) -> Result<Projection, Error> {
    Ok(Projection {
        state: Some(serde_json::from_str(&state)?),
        generation: parse_counter(generation)?,
        last_seq: parse_counter(last_seq)?,
    })
}

fn parse_counter(value: String) -> Result<Counter, Error> {
    value.try_into().map_err(|_| Error::Invalid)
}

#[cfg(test)]
mod tests {
    use super::{Error, Store};
    use serde_json::json;
    use tenon_protocol::Event;

    #[test]
    fn lock_and_stale_append_survive_reopen() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        assert!(matches!(Store::open(home.path()), Err(Error::Busy)));
        let event: Event = serde_json::from_value(json!({
            "version": 1,
            "run_id": "run_00000000000000000000000000",
            "seq": "1",
            "generation": "0",
            "kind": "run.transition",
            "at": "2026-01-01T00:00:00Z",
            "data": {"from": null, "to": "queued", "reason": "admitted", "pinned_revisions": {}}
        }))
        .unwrap();
        store.append(&event, Default::default()).unwrap();
        assert!(matches!(
            store.append(&event, Default::default()),
            Err(Error::Stale)
        ));
        drop(store);

        let store = Store::open(home.path()).unwrap();
        store.verify_projections().unwrap();
        assert_eq!(
            store
                .events_after(&event.run_id, Default::default(), 100)
                .unwrap(),
            vec![event]
        );
        store
            .connection
            .execute("UPDATE runs SET last_seq = '2'", [])
            .unwrap();
        assert!(matches!(
            store.verify_projections(),
            Err(Error::ProjectionMismatch(_))
        ));
    }
}
