//! Capability-relative workspace operations for registered, supervisor-owned roots.
//! At registration, pass custom in-workspace Git hooks directories to
//! `protect_hook_directory`; refresh registration before executing under a new
//! hooks configuration. Standard VCS internals and conventional hooks directories
//! are reserved. Linux requires openat2 (kernel 5.6 or later).
//!
//! Registration must pin an authorized directory outside VCS internals. The
//! supervisor holds the root tree's exclusive write permit, including delegated
//! writers, through the whole call. Use an isolated workspace when external editors,
//! filesystem mounts or untrusted processes could write concurrently. The permit
//! must also serialize renames of ancestors and changes to file contents and links.
//! A directory descriptor pins an object even if someone subsequently moves it.
//! Conditional replacement compares content before an atomic rename; the kernel
//! has no rename primitive conditional on the old file's content digest. Creation
//! uses a kernel no-replace operation. An existing destination always wins that race.
//! A crash before rename can leave a reserved .tenon-write- staging file for offline cleanup.
//!
//! The supervisor rechecks policy, expiry, generation and approval, commits its
//! dispatch claim, and resolves content refs in the principal's scope before calling
//! this adapter. A process death after publication is reconciled by the supervisor.
#![forbid(unsafe_code)]

use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags},
    io::Errno,
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Write},
};
use tenon_core::WorkspaceId;
use tenon_effects::{Operation, SealedEffect};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("invalid registered workspace or byte limit")]
    Registration,
    #[error("effect is outside this workspace or its capabilities")]
    Denied,
    #[error("invalid or protected workspace path")]
    Path,
    #[error("workspace file exceeds the byte limit")]
    TooLarge,
    #[error("workspace content precondition failed")]
    Conflict,
    #[error("write content does not match its sealed digest")]
    Content,
    #[error("workspace operation failed: {0}")]
    Io(#[from] io::Error),
    #[error("file was published but directory sync failed: {0}")]
    PublicationUnknown(io::Error),
}

impl From<Errno> for WorkspaceError {
    fn from(error: Errno) -> Self {
        Self::Io(io::Error::from(error))
    }
}

pub struct Workspace {
    root: File,
    device: fs::Dev,
    hook_directories: Vec<(File, u64)>,
    id: WorkspaceId,
    revision: String,
    max_bytes: u32,
}

#[derive(Debug)]
pub enum Outcome {
    Read {
        content: Vec<u8>,
        digest: String,
    },
    Written {
        prior_digest: Option<String>,
        digest: String,
    },
}

const METADATA: &[&str] = &[".git", ".hg", ".svn", ".jj", ".bzr", ".githooks", ".husky"];
const TEMP_PREFIX: &str = ".tenon-write-";

impl Workspace {
    /// Consumes an already-authorized directory descriptor. No path is reopened on dispatch.
    pub fn from_directory(
        id: WorkspaceId,
        revision: String,
        directory: File,
        max_bytes: u32,
    ) -> Result<Self, WorkspaceError> {
        let metadata = directory.metadata()?;
        if !metadata.is_dir()
            || max_bytes == 0
            || revision.len() != 64
            || !revision
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(WorkspaceError::Registration);
        }
        reject_bare_repository(&directory)?;
        Ok(Self {
            device: fs::fstat(&directory)?.st_dev,
            root: directory,
            hook_directories: Vec::new(),
            id,
            revision,
            max_bytes,
        })
    }

    /// Pins an additional hooks directory so filesystem aliases cannot bypass its exclusion.
    pub fn protect_hook_directory(&mut self, directory: File) -> Result<(), WorkspaceError> {
        let hooks = fs::fstat(&directory)?;
        if hooks.st_dev != self.device
            || FileType::from_raw_mode(hooks.st_mode) != FileType::Directory
            || fs::fstat(&self.root)?.st_ino == hooks.st_ino
        {
            return Err(WorkspaceError::Registration);
        }
        self.hook_directories.push((directory, hooks.st_ino));
        Ok(())
    }

    /// Read the selected regular file through the pinned root. An absent leaf produces None.
    /// Missing or untrusted parent directories fail validation; the caller must hold the workspace permit.
    pub fn checkpoint_file(&self, path: &str) -> Result<Option<Vec<u8>>, WorkspaceError> {
        let (parent, name) = self.parent(path)?;
        match self.open_regular(&parent, name) {
            Ok(file) => Ok(Some(read_bounded(&file, self.max_bytes)?)),
            Err(WorkspaceError::Io(err)) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Inventory within the pinned root. Metadata directories are excluded by the
    /// same policy as reads. Inaccessible links, mounts and special entries fail closed.
    pub fn checkpoint_paths(&self, limit: usize) -> Result<Vec<String>, WorkspaceError> {
        let mut paths = Vec::new();
        let mut remaining = 4096;
        self.collect_paths(&self.root, "", 0, limit, &mut remaining, &mut paths)?;
        paths.sort_unstable();
        Ok(paths)
    }

    fn collect_paths(
        &self,
        dir: &File,
        prefix: &str,
        depth: usize,
        limit: usize,
        remaining: &mut usize,
        paths: &mut Vec<String>,
    ) -> Result<(), WorkspaceError> {
        for entry in fs::Dir::read_from(dir)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .to_str()
                .map_err(|_| WorkspaceError::Path)?;
            if matches!(name, "." | "..") {
                continue;
            }
            *remaining = remaining.checked_sub(1).ok_or(WorkspaceError::TooLarge)?;
            if protected_name(name)
                || name
                    .get(..TEMP_PREFIX.len())
                    .is_some_and(|v| v.eq_ignore_ascii_case(TEMP_PREFIX))
            {
                continue;
            }
            let path = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            if path.len() > 4096 || depth >= 32 {
                return Err(WorkspaceError::TooLarge);
            }
            let stat = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            self.check_identity(dir, &stat)?;
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile if stat.st_nlink == 1 => {
                    if paths.len() >= limit {
                        return Err(WorkspaceError::TooLarge);
                    }
                    paths.push(path);
                }
                FileType::Directory => {
                    let child =
                        open_child(dir, name, OFlags::DIRECTORY | OFlags::RDONLY, Mode::empty())?;
                    let opened = fs::fstat(&child)?;
                    if (opened.st_dev, opened.st_ino) != (stat.st_dev, stat.st_ino) {
                        return Err(WorkspaceError::Conflict);
                    }
                    reject_bare_repository(&child)?;
                    self.collect_paths(&child, &path, depth + 1, limit, remaining, paths)?;
                }
                _ => return Err(WorkspaceError::Path),
            }
        }
        Ok(())
    }

    pub fn execute(
        &mut self,
        seal: &SealedEffect,
        content: Option<&[u8]>,
    ) -> Result<Outcome, WorkspaceError> {
        let effect = seal.effect();
        if effect.workspace_id != self.id || effect.workspace_revision != self.revision {
            return Err(WorkspaceError::Denied);
        }
        match &effect.operation {
            Operation::Read { path, max_bytes }
                if content.is_none()
                    && effect.capabilities.iter().any(|c| c == "workspace_read") =>
            {
                let (parent, name) = self.parent(path)?;
                let file = self.open_regular(&parent, name)?;
                let content = read_bounded(&file, self.max_bytes.min(*max_bytes))?;
                let digest = hash(&content);
                Ok(Outcome::Read { content, digest })
            }
            Operation::Write {
                path,
                content_ref,
                expected_digest,
            } if effect.capabilities.iter().any(|c| c == "workspace_write") => {
                let bytes = content.ok_or(WorkspaceError::Content)?;
                if bytes.len() > self.max_bytes as usize {
                    return Err(WorkspaceError::TooLarge);
                }
                let digest = hash(bytes);
                if digest != *content_ref {
                    return Err(WorkspaceError::Content);
                }
                let (parent, name) = self.parent(path)?;
                let mode = match expected_digest {
                    None => {
                        match fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                            Err(Errno::NOENT) => {}
                            Ok(_) => return Err(WorkspaceError::Conflict),
                            Err(error) => return Err(error.into()),
                        }
                        Mode::RUSR | Mode::WUSR
                    }
                    Some(expected) => {
                        let file =
                            self.open_regular(&parent, name)
                                .map_err(|error| match error {
                                    WorkspaceError::Io(ref e)
                                        if e.kind() == io::ErrorKind::NotFound =>
                                    {
                                        WorkspaceError::Conflict
                                    }
                                    other => other,
                                })?;
                        if hash(&read_bounded(&file, self.max_bytes)?) != *expected {
                            return Err(WorkspaceError::Conflict);
                        }
                        // Preserve ordinary permissions, never copy setuid or setgid.
                        Mode::from_raw_mode(fs::fstat(&file)?.st_mode & 0o777)
                    }
                };
                publish(&parent, name, bytes, mode, expected_digest.is_none())?;
                Ok(Outcome::Written {
                    prior_digest: expected_digest.clone(),
                    digest,
                })
            }
            _ => Err(WorkspaceError::Denied),
        }
    }

    fn parent<'a>(&self, path: &'a str) -> Result<(File, &'a str), WorkspaceError> {
        let mut parts = path.split('/').peekable();
        let mut parent = self.root.try_clone()?;
        while let Some(part) = parts.next() {
            if part.is_empty()
                || matches!(part, "." | "..")
                || part.as_bytes().contains(&0)
                || protected_name(part)
                || part
                    .get(..TEMP_PREFIX.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(TEMP_PREFIX))
            {
                return Err(WorkspaceError::Path);
            }
            if parts.peek().is_none() {
                return Ok((parent, part));
            }
            let child = open_child(
                &parent,
                part,
                OFlags::DIRECTORY | OFlags::RDONLY,
                Mode::empty(),
            )?;
            self.check_identity(&parent, &fs::fstat(&child)?)?;
            reject_bare_repository(&child)?;
            parent = child;
        }
        Err(WorkspaceError::Path)
    }

    fn check_identity(&self, parent: &File, metadata: &fs::Stat) -> Result<(), WorkspaceError> {
        if metadata.st_dev != self.device
            || self
                .hook_directories
                .iter()
                .any(|(_, ino)| *ino == metadata.st_ino)
        {
            return Err(WorkspaceError::Path);
        }
        // A case- or normalization-insensitive filesystem may resolve other spellings
        // to a protected inode. Compare object identity in addition to spelling.
        for name in METADATA {
            match fs::statat(parent, *name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) if stat.st_dev == metadata.st_dev && stat.st_ino == metadata.st_ino => {
                    return Err(WorkspaceError::Path);
                }
                Ok(_) | Err(Errno::NOENT) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn open_regular(&self, parent: &File, name: &str) -> Result<File, WorkspaceError> {
        let before = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile || before.st_nlink != 1
        {
            return Err(WorkspaceError::Path);
        }
        let file = open_child(
            parent,
            name,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
        )?;
        let actual = fs::fstat(&file)?;
        if FileType::from_raw_mode(actual.st_mode) != FileType::RegularFile
            || actual.st_nlink != 1
            || before.st_dev != actual.st_dev
            || before.st_ino != actual.st_ino
        {
            return Err(WorkspaceError::Path);
        }
        self.check_identity(parent, &actual)?;
        Ok(file)
    }
}

// HFS+ treats these formatting characters as ignorable when looking up names.
// Reject those aliases even when the protected entry does not exist yet.
fn protected_name(component: &str) -> bool {
    let folded: String = component
        .chars()
        .filter(|c| {
            !matches!(*c,
                '\u{200c}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{206a}'..='\u{206f}'|'\u{feff}'
            )
        })
        .map(|c| c.to_ascii_lowercase())
        .collect();
    METADATA.contains(&folded.as_str())
}

fn reject_bare_repository(directory: &File) -> Result<(), WorkspaceError> {
    // A bare repository has no enclosing .git path component.
    for entry in ["HEAD", "objects", "refs"] {
        match fs::statat(directory, entry, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => return Ok(()),
            Err(error) => return Err(error.into()),
            Ok(stat) => {
                let kind = FileType::from_raw_mode(stat.st_mode);
                let matches_layout = match entry {
                    "HEAD" => matches!(kind, FileType::RegularFile | FileType::Symlink),
                    _ => kind == FileType::Directory,
                };
                if !matches_layout {
                    return Ok(());
                }
            }
        }
    }
    Err(WorkspaceError::Path)
}

fn open_child(
    parent: &File,
    name: &str,
    flags: OFlags,
    mode: Mode,
) -> Result<File, WorkspaceError> {
    let flags = flags | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    #[cfg(target_os = "linux")]
    let fd = fs::openat2(
        parent,
        name,
        flags,
        mode,
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_XDEV | fs::ResolveFlags::NO_SYMLINKS,
    )?;
    #[cfg(target_os = "macos")]
    let fd = fs::openat(parent, name, flags, mode)?;
    Ok(fd.into())
}

fn read_bounded(mut file: &File, limit: u32) -> Result<Vec<u8>, WorkspaceError> {
    if file.metadata()?.len() > u64::from(limit) {
        return Err(WorkspaceError::TooLarge);
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(u64::from(limit) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit as usize {
        return Err(WorkspaceError::TooLarge);
    }
    Ok(bytes)
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

struct Staged<'a> {
    parent: &'a File,
    name: String,
    published: bool,
}

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::unlinkat(self.parent, self.name.as_str(), AtFlags::empty());
        }
    }
}

fn publish(
    parent: &File,
    name: &str,
    bytes: &[u8],
    mode: Mode,
    absent: bool,
) -> Result<(), WorkspaceError> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(|_| io::Error::other("system entropy unavailable"))?;
    let nonce = u128::from_be_bytes(random);
    let temp_name = format!("{TEMP_PREFIX}{nonce:032x}");
    let mut file = open_child(
        parent,
        &temp_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        Mode::RUSR | Mode::WUSR,
    )?;
    let mut staged = Staged {
        parent,
        name: temp_name,
        published: false,
    };
    file.write_all(bytes)?;
    fs::fchmod(&file, mode)?;
    file.sync_all()?;
    if absent {
        match fs::renameat_with(
            parent,
            staged.name.as_str(),
            parent,
            name,
            RenameFlags::NOREPLACE,
        ) {
            Err(Errno::EXIST) => return Err(WorkspaceError::Conflict),
            other => other?,
        }
    } else {
        fs::renameat(parent, staged.name.as_str(), parent, name)?;
    }
    staged.published = true;
    parent
        .sync_all()
        .map_err(WorkspaceError::PublicationUnknown)
}
