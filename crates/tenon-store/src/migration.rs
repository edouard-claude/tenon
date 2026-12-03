use crate::{Error, journal};
use rusqlite::{Connection, TransactionBehavior};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::Path;
use tenon_protocol::{Event, RunState, RunTransition};

pub fn initialize(db: &mut Connection, home: &Path, version: i64) -> Result<(), Error> {
    if version == crate::STORE_VERSION {
        return Ok(());
    }
    if version >= 3 {
        crate::backup::before_migration(db, home, version)?;
    }
    if matches!(version, 1 | 2) {
        let backup = tempfile::Builder::new()
            .prefix(&format!("tenon-v{version}-"))
            .suffix(".sqlite")
            .tempfile_in(home)?;
        db.execute(
            "VACUUM INTO ?1",
            [backup.path().to_str().ok_or(Error::Invalid)?],
        )?;
        let copy = Connection::open(backup.path())?;
        if copy.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))? != "ok" {
            return Err(Error::Invalid);
        }
        if version == 2 {
            journal::verify(&copy)?;
        }
        drop(copy);
        backup.as_file().sync_all()?;
        backup.keep().map_err(|error| error.error)?;
        std::fs::File::open(home)?.sync_all()?;
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if version == 1 {
        tx.execute_batch("ALTER TABLE events RENAME TO legacy_events;")?;
    }
    if version < 2 {
        tx.execute_batch("CREATE TABLE events(run_id TEXT NOT NULL, seq BLOB NOT NULL, envelope TEXT NOT NULL, PRIMARY KEY(run_id,seq)) STRICT;
        CREATE TABLE views(run_id TEXT NOT NULL, collection TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY(run_id,collection,key)) STRICT;
        CREATE TABLE deltas(digest TEXT PRIMARY KEY, bytes BLOB NOT NULL) STRICT;
        CREATE TABLE resolutions(run_id TEXT NOT NULL, seq TEXT NOT NULL, evidence TEXT NOT NULL, PRIMARY KEY(run_id,seq)) STRICT;")?;
    }
    if version == 1 {
        upcast(&tx)?;
        journal::verify(&tx)?;
        tx.execute_batch("DROP TABLE legacy_events; DROP TABLE runs;")?;
    }
    if version < 3 {
        tx.execute_batch("CREATE TABLE artifacts(digest TEXT PRIMARY KEY, size INTEGER NOT NULL CHECK(size>=0), content_type TEXT NOT NULL) STRICT;")?;
    }
    tx.execute_batch(include_str!("definitions.sql"))?;
    if version < 5 {
        tx.execute_batch("CREATE TABLE workspaces(id TEXT PRIMARY KEY, revision TEXT NOT NULL, root TEXT NOT NULL UNIQUE, label TEXT NOT NULL, dev TEXT NOT NULL, ino TEXT NOT NULL, UNIQUE(dev,ino)) STRICT;
        CREATE TABLE local_owner(singleton INTEGER PRIMARY KEY CHECK(singleton=1), principal TEXT NOT NULL) STRICT;")?;
        tx.execute(
            "INSERT INTO local_owner VALUES(1,?1)",
            [format!("actor_{}", ulid::Ulid::new())],
        )?;
    }
    if version < 6 {
        tx.execute_batch(include_str!("schedules.sql"))?;
        tx.execute_batch(include_str!("lineage.sql"))?;
        tx.execute_batch(include_str!("idempotency.sql"))?;
    }
    if version < 7 {
        tx.execute_batch(include_str!("runs.sql"))?;
        tx.execute_batch(include_str!("plugins.sql"))?;
    }
    if version < 8 {
        tx.execute_batch(include_str!("runs/children.sql"))?;
    }
    if version < 9 {
        tx.execute_batch(include_str!("mcp.sql"))?;
    }
    if version < 10 {
        tx.execute_batch(include_str!("codex.sql"))?;
    }
    if version < 11 {
        tx.execute_batch(include_str!("resources.sql"))?;
    }
    if version < 12 {
        tx.execute_batch(include_str!("commands.sql"))?;
    }
    if version < 13 {
        tx.execute_batch(include_str!("keyed.sql"))?;
    }
    if version < 14 {
        tx.execute_batch(include_str!("mcp_profiles.sql"))?;
    }
    if version < 15 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_profiles (
            session_id TEXT PRIMARY KEY REFERENCES managed_sessions(id),
            agent TEXT NOT NULL, model TEXT NOT NULL
        ) STRICT;",
        )?;
    }
    tx.pragma_update(None, "user_version", crate::STORE_VERSION)?;
    tx.commit()?;
    Ok(())
}

fn upcast(db: &Connection) -> Result<(), Error> {
    let mut runs = db.prepare("SELECT run_id,state,generation,last_seq FROM runs")?;
    let mut histories = runs.query([])?;
    while let Some(row) = histories.next()? {
        let id: String = row.get(0)?;
        let mut legacy_generation = tenon_core::Counter::default();
        let mut state = tenon_kernel::Projection::default();
        let mut stmt =
            db.prepare("SELECT seq,envelope FROM legacy_events WHERE run_id=?1 ORDER BY seq")?;
        let mut records = stmt.query([&id])?;
        while let Some(record) = records.next()? {
            let bytes: String = record.get(1)?;
            let mut event: Event = serde_json::from_str(&bytes)?;
            let transition: RunTransition =
                serde_json::from_value(serde_json::Value::Object(event.data.clone()))?;
            if transition.from == Some(RunState::Interrupted)
                && matches!(transition.to, RunState::Queued | RunState::Cancelling)
            {
                legacy_generation = legacy_generation.next().ok_or(Error::Invalid)?;
            }
            if event.run_id.as_str() != id
                || event.seq.get().to_be_bytes().as_slice() != record.get::<_, Vec<u8>>(0)?
                || event.generation != legacy_generation
            {
                return Err(Error::Invalid);
            }
            event.generation = if transition.from == Some(RunState::Queued)
                && transition.to == RunState::Running
            {
                state.generation.next().ok_or(Error::Invalid)?
            } else {
                state.generation
            };
            if transition.from.is_none()
                && transition
                    .pinned_revisions
                    .as_ref()
                    .is_some_and(|map| map.is_empty())
            {
                event.data.insert(
                    "pinned_revisions".into(),
                    json!({"legacy_envelope":format!("{:x}",Sha256::digest(bytes.as_bytes()))}),
                );
            }
            journal::append(db, state, &event)?;
            state = journal::projection(db, &id)?;
        }
        if serde_json::to_string(&state.state)? != row.get::<_, String>(1)?
            || String::from(legacy_generation) != row.get::<_, String>(2)?
            || String::from(state.last_seq) != row.get::<_, String>(3)?
        {
            return Err(Error::ProjectionMismatch(id));
        }
    }
    let violations: i64 =
        db.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })?;
    if violations != 0 {
        return Err(Error::Invalid);
    }
    Ok(())
}
