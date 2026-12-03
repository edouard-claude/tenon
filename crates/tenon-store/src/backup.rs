use crate::{Error, Store, journal, lock_home};
use rusqlite::{Connection, OpenFlags, backup::Backup};
use std::{fs::File, io, path::Path, time::Duration};
use tempfile::NamedTempFile;

impl Store {
    /// Captures a consistent SQLite snapshot, including content-addressed journal deltas.
    /// Publishes the verified file atomically without replacing a previous backup.
    pub fn backup(&self, destination: &Path) -> Result<(), Error> {
        publish_snapshot(&self.connection, destination)
    }

    /// Imports a verified backup into a home without an existing database.
    pub fn restore(backup: &Path, home: &Path) -> Result<(), Error> {
        let source = Connection::open_with_flags(backup, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let _lock = lock_home(home)?;
        for name in [
            "tenon.sqlite",
            "tenon.sqlite-wal",
            "tenon.sqlite-shm",
            "tenon.sqlite-journal",
        ] {
            if home.join(name).try_exists()? {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "restore requires a home without an existing SQLite database",
                )
                .into());
            }
        }
        publish_snapshot(&source, &home.join("tenon.sqlite"))
    }
}

fn publish_snapshot(source: &Connection, destination: &Path) -> Result<(), Error> {
    let directory = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let staged = NamedTempFile::new_in(directory)?;
    {
        let mut copy = Connection::open(staged.path())?;
        let backup = Backup::new(source, &mut copy)?;
        backup.run_to_completion(256, Duration::from_millis(5), None)?;
        drop(backup);
        copy.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA journal_mode=DELETE;")?;
        let version: i64 = copy.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != 2 {
            return Err(Error::Version(version));
        }
        let integrity: String = copy.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            return Err(Error::Invalid);
        }
        journal::verify(&copy)?;
        copy.close().map_err(|(_, error)| error)?;
    }
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(destination)
        .map_err(|error| error.error)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}
