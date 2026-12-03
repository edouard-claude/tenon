#![forbid(unsafe_code)]

use rusqlite::{Connection, TransactionBehavior, params};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    path::Path,
    time::Duration,
};
use tenon_core::{Counter, RunId};
use tenon_kernel::Projection;
use tenon_protocol::{Event, RunState};
pub mod adjudication;
mod artifact;
mod backup;
#[cfg(test)]
mod capacity_tests;
pub use artifact::{Artifact, MAX_ARTIFACT_BYTES};
mod journal;
mod lineage;
pub use lineage::{FrozenSession, RunPrefix, SessionLineage};
pub mod atelier;
pub mod codex;
pub mod commands;
pub mod keyed;
mod migration;
pub mod plugin_effects;
pub mod plugins;
mod recovery;
mod sessions;
pub use recovery::RecoveryReport;
pub use sessions::ChatTurnRefs;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("unknown plugin revision")]
    UnknownPlugin,
    #[error("invalid artifact metadata or artifact exceeds size limit")]
    InvalidArtifact,
    #[error("missing or corrupt artifact {0}")]
    ArtifactIntegrity(String),
    #[error("conflicting metadata for immutable artifact {0}")]
    ArtifactConflict(String),
    #[error("artifact not found")]
    ArtifactNotFound,
    #[error("another runtime owns this Tenon home")]
    Busy,
    #[error("unsupported store version {0}")]
    Version(i64),
    #[error("stale generation or journal sequence")]
    Stale,
    #[error("journal and run projection disagree for {0}")]
    ProjectionMismatch(String),
    #[error("missing or corrupt projection delta {0}")]
    Delta(String),
    #[error(transparent)]
    Effect(#[from] tenon_kernel::effect::InvalidEffect),
    #[error("{0}")]
    Workspace(&'static str),
    #[error("run has unsettled effects")]
    UnsettledEffects,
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

pub mod integrations;
pub mod mcp;
pub mod resources;
pub mod runs;
pub mod uploads;
pub const STORE_VERSION: i64 = 15;
pub mod workspaces;

pub struct Store {
    blobs: artifact::Blobs,
    connection: Connection,
    // Field order releases ownership after the database connection closes.
    _ownership: HomeLock,
}

impl Store {
    /// Acquires the home lock before opening or initializing SQLite.
    pub fn open(home: &Path) -> Result<Self, Error> {
        let ownership = lock_home(home)?;

        let mut connection = Connection::open(home.join("tenon.sqlite"))?;
        connection.busy_timeout(Duration::from_secs(2))?;
        let version = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if !(0..=STORE_VERSION).contains(&version) {
            return Err(Error::Version(version));
        }
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
        )?;
        migration::initialize(&mut connection, home, version)?;
        journal::verify(&connection)?;
        connection.execute_batch("CREATE INDEX IF NOT EXISTS message_sessions ON views(json_extract(value,'$.session_id'),run_id) WHERE collection='message'")?;
        let blobs = artifact::Blobs::open(home)?;
        artifact::inventory(&connection, |item| blobs.read(&item).map(drop))?;
        Ok(Self {
            blobs,
            connection,
            _ownership: ownership,
        })
    }

    /// Appends an owner/coordinator event, serialized with cancellation and runner claims.
    pub fn append(&mut self, event: &Event, expected_generation: Counter) -> Result<(), Error> {
        self.write(event, expected_generation, Writer::Coordinator)
    }

    /// Every adapter callback must use its original generation and a still-active attempt.
    pub fn append_runner(&mut self, event: &Event, generation: Counter) -> Result<(), Error> {
        self.write(event, generation, Writer::Runner)
    }

    /// Called by the privileged reconciliation coordinator after verifying the evidence and quiescence.
    pub fn resolve_quarantine(
        &mut self,
        event: &Event,
        generation: Counter,
        quiescent: bool,
        evidence: &str,
    ) -> Result<(), Error> {
        if !quiescent || evidence.trim().is_empty() {
            return Err(Error::Invalid);
        }
        self.write(event, generation, Writer::Reconciliation(evidence))
    }

    fn write(
        &mut self,
        event: &Event,
        generation: Counter,
        writer: Writer<'_>,
    ) -> Result<(), Error> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        write_event(&tx, event, generation, writer)?;
        tx.commit()?;
        Ok(())
    }

    pub fn runs_awaiting_approval(
        &self,
        after: Option<&RunId>,
        limit: u8,
    ) -> Result<Vec<RunId>, Error> {
        if !(1..=101).contains(&limit) {
            return Err(Error::Invalid);
        }
        let mut statement = self.connection.prepare(
            "SELECT run_id FROM views WHERE collection='run' AND key=run_id
             AND json_extract(value,'$.state')='awaiting_approval' AND run_id>?1
             ORDER BY run_id LIMIT ?2",
        )?;
        let ids = statement.query_map(params![after.map_or("", RunId::as_str), limit], |row| {
            row.get::<_, String>(0)
        })?;
        ids.map(|id| id?.parse().map_err(|_| Error::Invalid))
            .collect()
    }

    /// Bounded operator audit metadata. Omit message contents and effect arguments.
    pub fn audit_page(&self, after: u64, limit: usize) -> Result<Vec<serde_json::Value>, Error> {
        if !(1..=101).contains(&limit) || after > i64::MAX as u64 {
            return Err(Error::Invalid);
        }
        let mut stmt=self.connection.prepare(
            "SELECT rowid,run_id,json_extract(envelope,'$.seq'),json_extract(envelope,'$.generation'),
                    json_extract(envelope,'$.kind'),json_extract(envelope,'$.at'),json_extract(envelope,'$.effect_id')
             FROM events WHERE rowid>?1 ORDER BY rowid LIMIT ?2")?;
        let rows = stmt.query_map(rusqlite::params![after as i64, limit as u8], |row| {
            let id: i64 = row.get(0)?;
            Ok(
                serde_json::json!({"id":id.to_string(),"run_id":row.get::<_,String>(1)?,
                "seq":row.get::<_,String>(2)?,"generation":row.get::<_,String>(3)?,
                "kind":row.get::<_,String>(4)?,"at":row.get::<_,String>(5)?,
                "effect_id":row.get::<_,Option<String>>(6)?}),
            )
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn verify_projections(&self) -> Result<(), Error> {
        journal::verify(&self.connection)
    }

    pub fn run_projection(&self, id: &RunId) -> Result<Projection, Error> {
        journal::projection(&self.connection, id.as_str())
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

fn write_event(
    tx: &rusqlite::Transaction<'_>,
    event: &Event,
    generation: Counter,
    writer: Writer<'_>,
) -> Result<(), Error> {
    let current = journal::projection(tx, event.run_id.as_str())?;
    if current.generation != generation {
        return Err(Error::Stale);
    }
    let transition = event.kind == "run.transition";
    let resolution = current.state == Some(RunState::BlockedUnknown)
        && transition
        && event.data.get("to").and_then(|v| v.as_str()) == Some("interrupted");
    match writer {
        Writer::Runner
            if !current.attempt_active
                || current.cancel_requested
                || event.generation != generation =>
        {
            return Err(Error::Stale);
        }
        Writer::Reconciliation(evidence) if resolution => {
            let unresolved: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM views WHERE run_id=?1 AND collection='effect'
                     AND json_extract(value,'$.to') IN ('dispatching','unknown'))",
                [event.run_id.as_str()],
                |row| row.get(0),
            )?;
            let children: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM workflow_children c JOIN views v ON
                v.run_id=c.child AND v.collection='run' AND v.key=c.child WHERE c.parent=?1 AND
                json_extract(v.value,'$.state') NOT IN ('succeeded','failed','cancelled'))",
                [event.run_id.as_str()],
                |r| r.get(0),
            )?;
            if unresolved || children {
                return Err(Error::Invalid);
            }
            tx.execute(
                "INSERT INTO resolutions VALUES (?1,?2,?3)",
                params![event.run_id.as_str(), String::from(event.seq), evidence],
            )?;
        }
        Writer::Reconciliation(_) => return Err(Error::Invalid),
        _ if resolution => return Err(Error::Invalid),
        _ => {}
    }
    if current.cancel_requested
        && current.state == Some(RunState::BlockedUnknown)
        && transition
        && event.data.get("to").and_then(|v| v.as_str()) == Some("blocked_unknown")
        && event.data.get("reason").and_then(|v| v.as_str()) == Some("cancel_requested")
    {
        return Ok(());
    }
    journal::append(tx, current, event)?;
    Ok(())
}

enum Writer<'a> {
    Coordinator,
    Runner,
    Reconciliation(&'a str),
}

struct HomeLock {
    file: File,
    owner_pid: u32,
}

impl Drop for HomeLock {
    fn drop(&mut self) {
        // A fork can temporarily retain the open file description until exec. Release
        // it at owner shutdown, even when another process still holds that description.
        if self.owner_pid == std::process::id() {
            let _ = self.file.unlock();
        }
    }
}

fn lock_home(home: &Path) -> Result<HomeLock, Error> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home)?;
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
    Ok(HomeLock {
        file: ownership,
        owner_pid: std::process::id(),
    })
}

pub mod definitions;

pub mod schedules;
pub mod settings;

pub mod telemetry;
