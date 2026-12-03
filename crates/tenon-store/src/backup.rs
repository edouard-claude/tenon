use crate::{
    Error, Store,
    artifact::{self, Blobs},
    journal, lock_home,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, backup::Backup, params};
use std::{fs::File, io, path::Path, time::Duration};
use tempfile::NamedTempFile;

impl Store {
    /// Captures a consistent SQLite snapshot, journal deltas and all registered artifact bytes.
    /// Publishes the verified file atomically without replacing a previous backup.
    pub fn backup(&self, destination: &Path) -> Result<(), Error> {
        publish_snapshot(&self.connection, destination, Snapshot::Pack(&self.blobs))
    }

    /// A second process may take an online backup without becoming a runtime owner.
    /// The pinned SQLite read transaction fixes the journal and CAS inventory at one boundary.
    pub fn backup_home(home: &Path, destination: &Path) -> Result<(), Error> {
        if !home.join("tenon.sqlite").is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no database in the selected home",
            )
            .into());
        }
        match Store::open(home) {
            Ok(store) => store.backup(destination),
            Err(Error::Busy) => {
                let home = home.canonicalize()?;
                let mut connection = Connection::open_with_flags(
                    home.join("tenon.sqlite"),
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                )?;
                connection.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
                let read = connection.transaction()?;
                let version: i64 = read.query_row("PRAGMA user_version", [], |r| r.get(0))?;
                if version != crate::STORE_VERSION {
                    return Err(Error::Version(version));
                }
                let blobs = Blobs::existing_directory(&File::open(home)?)?;
                publish_snapshot(&read, destination, Snapshot::Pack(&blobs))
            }
            Err(error) => Err(error),
        }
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
        publish_snapshot(&source, &home.join("tenon.sqlite"), Snapshot::Unpack(home))
    }
}

#[path = "backup/restore_fence.rs"]
mod restore_fence;

enum Snapshot<'a> {
    Pack(&'a Blobs),
    Unpack(&'a Path),
}

fn publish_snapshot(
    source: &Connection,
    destination: &Path,
    operation: Snapshot<'_>,
) -> Result<(), Error> {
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
        if !(2..=crate::STORE_VERSION).contains(&version) {
            return Err(Error::Version(version));
        }
        let integrity: String = copy.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            return Err(Error::Invalid);
        }
        journal::verify(&copy)?;
        if version >= 3 {
            match operation {
                Snapshot::Pack(blobs) => pack(&mut copy, blobs)?,
                Snapshot::Unpack(home) => {
                    let blobs = Blobs::open(home)?;
                    packed_inventory(&copy, |item, bytes| blobs.install(item, bytes))?;
                    if version >= 8 {
                        // A restored backup must not publish a historical edit into a host file.
                        copy.execute(
                            "DELETE FROM idempotency WHERE operation LIKE 'settings-pending/%'",
                            [],
                        )?;
                        crate::runs::close_restored_children(&mut copy, &blobs)?;
                    }
                    if version >= 14 {
                        copy.execute("DELETE FROM mcp_approved_profiles", [])?;
                    }
                    if version >= 9 {
                        copy.execute("UPDATE mcp_connections SET enabled=0,catalog_ref=NULL,epoch=lower(hex(randomblob(16)))", [])?;
                    }
                    if version >= 13 {
                        crate::keyed::close_restored_targets(&mut copy, &blobs)?;
                    }
                    if version >= 7 {
                        crate::plugin_effects::recover_restored_tools(&mut copy, &blobs)?;
                    }
                    if version >= 6 {
                        restore_fence::apply(&mut copy, &blobs, version)?;
                    }
                    journal::verify(&copy)?;
                    copy.execute_batch("DROP TABLE backup_artifacts; VACUUM;")?;
                }
            }
        }
        copy.close().map_err(|(_, error)| error)?;
    }
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(destination)
        .map_err(|error| error.error)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

fn pack(copy: &mut Connection, blobs: &Blobs) -> Result<(), Error> {
    let tx = copy.transaction()?;
    tx.execute_batch("CREATE TABLE backup_artifacts(digest TEXT PRIMARY KEY REFERENCES artifacts(digest), bytes BLOB NOT NULL) STRICT;")?;
    artifact::inventory(&tx, |item| {
        let bytes = blobs.read(&item)?;
        tx.execute(
            "INSERT INTO backup_artifacts VALUES (?1,?2)",
            params![item.digest, bytes],
        )?;
        Ok(())
    })?;
    packed_inventory(&tx, |_, _| Ok(()))?;
    tx.commit()?;
    Ok(())
}

fn packed_inventory(
    db: &Connection,
    mut visit: impl FnMut(&artifact::Artifact, &[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let extra:bool=db.query_row(
        "SELECT EXISTS(SELECT 1 FROM backup_artifacts b LEFT JOIN artifacts a USING(digest) WHERE a.digest IS NULL)",[],|row|row.get(0))?;
    if extra {
        return Err(Error::InvalidArtifact);
    }
    let mut fetch=db.prepare("SELECT bytes FROM backup_artifacts WHERE digest=?1 AND typeof(bytes)='blob' AND length(bytes)=?2")?;
    artifact::inventory(db, |item| {
        let bytes: Vec<u8> = fetch
            .query_row(params![item.digest, item.size], |row| row.get(0))
            .optional()?
            .ok_or_else(|| Error::ArtifactIntegrity(item.digest.clone()))?;
        item.verify(&bytes)?;
        visit(&item, &bytes)
    })
}

pub(crate) fn before_migration(db: &Connection, home: &Path, version: i64) -> Result<(), Error> {
    let backup = tempfile::Builder::new()
        .prefix(&format!("tenon-v{version}-backup-"))
        .tempdir_in(home)?;
    let blobs = Blobs::open(home)?;
    publish_snapshot(
        db,
        &backup.path().join("snapshot.sqlite"),
        Snapshot::Pack(&blobs),
    )?;
    let _directory = backup.keep();
    File::open(home)?.sync_all()?;
    Ok(())
}
