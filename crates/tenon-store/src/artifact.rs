use crate::Error;
use rusqlite::{Connection, OptionalExtension, params};
use rustix::{
    fs::{self, AtFlags, Mode, OFlags},
    io::Errno,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

pub const MAX_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Artifact {
    pub digest: String,
    pub size: u32,
    pub content_type: String,
}

#[derive(Debug)]
pub(crate) struct Blobs {
    directory: File,
}

impl Artifact {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.digest.len() != 64
            || !self
                .digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || self.size as usize > MAX_ARTIFACT_BYTES
            || self.content_type.is_empty()
            || self.content_type.len() > 255
            || !self
                .content_type
                .bytes()
                .all(|b| b.is_ascii_graphic() || b == b' ')
        {
            return Err(Error::InvalidArtifact);
        }
        Ok(())
    }

    pub(crate) fn verify(&self, bytes: &[u8]) -> Result<(), Error> {
        self.validate()?;
        if bytes.len() != self.size as usize || hash(bytes) != self.digest {
            return Err(Error::ArtifactIntegrity(self.digest.clone()));
        }
        Ok(())
    }
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

impl Blobs {
    pub(crate) fn open(home: &Path) -> Result<Self, Error> {
        let root = File::open(home)?;
        match fs::mkdirat(&root, "artifacts", Mode::RWXU) {
            Ok(()) => root.sync_all()?,
            Err(Errno::EXIST) => {}
            Err(err) => return Err(std::io::Error::from(err).into()),
        }
        Self::existing_directory(&root)
    }

    pub(crate) fn existing_directory(root: &File) -> Result<Self, Error> {
        let directory = fs::openat(
            root,
            "artifacts",
            OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        Ok(Self {
            directory: directory.into(),
        })
    }

    pub(crate) fn read(&self, item: &Artifact) -> Result<Vec<u8>, Error> {
        item.validate()?;
        let fd = fs::openat(
            &self.directory,
            item.digest.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|_| Error::ArtifactIntegrity(item.digest.clone()))?;
        let file = File::from(fd);
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != item.size as u64 {
            return Err(Error::ArtifactIntegrity(item.digest.clone()));
        }
        let mut bytes = Vec::with_capacity(item.size as usize);
        file.take(item.size as u64 + 1).read_to_end(&mut bytes)?;
        item.verify(&bytes)?;
        Ok(bytes)
    }

    /// Sync bytes before publishing the immutable name. A crash can only leave unreachable files.
    pub(crate) fn install(&self, item: &Artifact, bytes: &[u8]) -> Result<(), Error> {
        item.verify(bytes)?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (name, file) = loop {
            let name = format!(
                ".stage-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            match fs::openat(
                &self.directory,
                name.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            ) {
                Ok(fd) => break (name, File::from(fd)),
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(std::io::Error::from(error).into()),
            }
        };
        let publish = || -> Result<(), Error> {
            let mut file = file;
            file.write_all(bytes)?;
            file.sync_all()?;
            match fs::linkat(
                &self.directory,
                name.as_str(),
                &self.directory,
                item.digest.as_str(),
                AtFlags::empty(),
            ) {
                Ok(()) => {}
                Err(Errno::EXIST) => {
                    self.read(item)?;
                }
                Err(err) => return Err(std::io::Error::from(err).into()),
            }
            Ok(())
        };
        let result = publish();
        let cleanup = fs::unlinkat(&self.directory, name.as_str(), AtFlags::empty());
        result?;
        cleanup.map_err(std::io::Error::from)?;
        self.directory.sync_all()?;
        Ok(())
    }
}

impl crate::Store {
    /// Publish a bounded immutable blob and register its digest and content type atomically.
    /// Repeating an identical publication returns the existing item.
    pub fn put_artifact(&mut self, content_type: &str, bytes: &[u8]) -> Result<Artifact, Error> {
        let tx = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let item = put(&tx, &self.blobs, content_type, bytes)?;
        tx.commit()?;
        Ok(item)
    }

    /// Return None for an oversized artifact before allocating or reading its contents.
    pub fn read_artifact_with_limit(
        &self,
        digest: &str,
        limit: u32,
    ) -> Result<Option<Vec<u8>>, Error> {
        let item = lookup(&self.connection, digest)?.ok_or(Error::ArtifactNotFound)?;
        if item.size > limit {
            return Ok(None);
        }
        self.blobs.read(&item).map(Some)
    }

    /// Read only registered bytes and verify their size and SHA-256 before returning them.
    pub fn read_artifact(&self, digest: &str) -> Result<Vec<u8>, Error> {
        let item = lookup(&self.connection, digest)?.ok_or(Error::ArtifactNotFound)?;
        self.blobs.read(&item)
    }
}

pub(crate) fn lookup(db: &Connection, digest: &str) -> Result<Option<Artifact>, Error> {
    db.query_row(
        "SELECT digest,size,content_type FROM artifacts WHERE digest=?1",
        [digest],
        row,
    )
    .optional()
    .map_err(Into::into)
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Artifact> {
    Ok(Artifact {
        digest: row.get(0)?,
        size: row.get(1)?,
        content_type: row.get(2)?,
    })
}

pub(crate) fn inventory(
    db: &Connection,
    mut visit: impl FnMut(Artifact) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut statement =
        db.prepare("SELECT digest,size,content_type FROM artifacts ORDER BY digest")?;
    for item in statement.query_map([], row)? {
        let item = item?;
        item.validate()?;
        visit(item)?;
    }
    Ok(())
}

pub(crate) fn put(
    tx: &rusqlite::Transaction,
    blobs: &Blobs,
    content_type: &str,
    bytes: &[u8],
) -> Result<Artifact, Error> {
    if bytes.len() > MAX_ARTIFACT_BYTES || content_type.len() > 255 {
        return Err(Error::InvalidArtifact);
    }
    let item = Artifact {
        digest: hash(bytes),
        size: bytes.len() as u32,
        content_type: content_type.to_owned(),
    };
    item.validate()?;
    if let Some(existing) = lookup(tx, &item.digest)? {
        if existing != item {
            return Err(Error::ArtifactConflict(item.digest));
        }
        blobs.read(&item)?;
    } else {
        blobs.install(&item, bytes)?;
        tx.execute(
            "INSERT INTO artifacts(digest,size,content_type) VALUES (?1,?2,?3)",
            params![item.digest, item.size, item.content_type],
        )?;
    }
    Ok(item)
}
