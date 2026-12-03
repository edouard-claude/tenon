//! Local bootstrap material lives outside backup snapshots. A separate control database allows
//! the trusted OS owner to issue a login code while the runtime exclusively owns its journal.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, OpenFlags, params};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tenon_core::PrincipalId;
pub(super) mod tokens;
type Result<T> = std::result::Result<T, (u8, String)>;

fn unavailable(_: impl std::fmt::Display) -> (u8, String) {
    (4, "local credential store unavailable".into())
}
fn random() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(unavailable)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}
fn dir(home: &Path) -> Result<PathBuf> {
    let home = home.canonicalize().map_err(unavailable)?;
    let home_meta = fs::metadata(&home).map_err(unavailable)?;
    if home_meta.uid() != rustix::process::geteuid().as_raw() || home_meta.mode() & 0o022 != 0 {
        return Err((
            3,
            "the runtime home must be user-owned and writable only by its owner".into(),
        ));
    }
    let path = home.join("auth");
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(unavailable(e)),
    }
    let meta = fs::symlink_metadata(&path).map_err(unavailable)?;
    if !meta.is_dir()
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err((
            3,
            "auth directory must be private and owned by the current user".into(),
        ));
    }
    Ok(path)
}

pub(super) fn owner(home: &Path) -> Result<String> {
    let dir = dir(home)?;
    let path = dir.join("owner.token");
    if !path.try_exists().map_err(unavailable)? {
        let mut tmp = tempfile::NamedTempFile::new_in(&dir).map_err(unavailable)?;
        tmp.write_all(random()?.as_bytes()).map_err(unavailable)?;
        tmp.as_file().sync_all().map_err(unavailable)?;
        if let Err(e) = tmp.persist_noclobber(&path)
            && e.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(unavailable(e));
        }
        File::open(&dir)
            .and_then(|f| f.sync_all())
            .map_err(unavailable)?;
    }
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(
            rustix::fs::OFlags::NOFOLLOW.bits() as i32 | rustix::fs::OFlags::NONBLOCK.bits() as i32,
        )
        .open(&path)
        .map_err(unavailable)?;
    let meta = f.metadata().map_err(unavailable)?;
    if !meta.is_file()
        || meta.len() != 43
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err((3, "invalid owner credential file".into()));
    }
    let mut token = String::new();
    f.take(44).read_to_string(&mut token).map_err(unavailable)?;
    if URL_SAFE_NO_PAD.decode(&token).map_err(unavailable)?.len() != 32 {
        return Err((3, "invalid owner credential".into()));
    }
    Ok(token)
}

fn database(home: &Path, create: bool) -> Result<Connection> {
    let path = dir(home)?.join("login.sqlite");
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let db = Connection::open_with_flags(
        path,
        if create {
            flags | OpenFlags::SQLITE_OPEN_CREATE
        } else {
            flags
        },
    )
    .map_err(unavailable)?;
    db.busy_timeout(Duration::from_secs(1))
        .map_err(unavailable)?;
    Ok(db)
}
pub(super) fn initialize(home: &Path, principal: &PrincipalId) -> Result<()> {
    let mut db = database(home, true)?;
    let tx = db.transaction().map_err(unavailable)?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS identity(slot INTEGER PRIMARY KEY CHECK(slot=1), actor TEXT NOT NULL) STRICT;
        CREATE TABLE IF NOT EXISTS codes(digest BLOB PRIMARY KEY, actor TEXT NOT NULL, origin TEXT NOT NULL, expires INTEGER NOT NULL, consumed INTEGER) STRICT;").map_err(unavailable)?;
    tx.execute(
        "INSERT INTO identity VALUES(1,?1) ON CONFLICT(slot) DO UPDATE SET actor=excluded.actor",
        [principal.as_str()],
    )
    .map_err(unavailable)?;
    tx.execute_batch(tokens::SCHEMA).map_err(unavailable)?;
    tx.commit().map_err(unavailable)
}

pub(super) fn issue(home: &Path, origin: &str) -> Result<String> {
    validate_origin(origin)?;
    issue_code(home, origin)
}

pub(super) fn https_authority(origin: &str) -> Option<String> {
    let parsed = url::Url::parse(origin).ok()?;
    if parsed.scheme() != "https" || parsed.origin().ascii_serialization() != origin {
        return None;
    }
    Some(origin.strip_prefix("https://")?.to_owned())
}
fn validate_origin(origin: &str) -> Result<()> {
    if https_authority(origin).is_some() {
        return Ok(());
    }
    let authority = origin
        .strip_prefix("http://")
        .ok_or((2, "supply the loopback HTTP origin from serve".into()))?;
    let valid = authority
        .parse::<std::net::SocketAddr>()
        .map(|a| a.ip().is_loopback() && a.port() > 0)
        .unwrap_or(false)
        || authority
            .strip_prefix("localhost:")
            .and_then(|s| s.parse::<u16>().ok())
            .is_some_and(|p| p > 0);
    if !valid {
        return Err((
            2,
            "supply an exact loopback HTTP origin including port".into(),
        ));
    }
    Ok(())
}

fn issue_code(home: &Path, origin: &str) -> Result<String> {
    let mut db = database(home, false)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(unavailable)?;
    tx.execute("DELETE FROM codes WHERE expires < unixepoch()-86400", [])
        .map_err(unavailable)?;
    let count: i64 = tx
        .query_row(
            "SELECT count(*) FROM codes WHERE expires>unixepoch() AND consumed IS NULL",
            [],
            |r| r.get(0),
        )
        .map_err(unavailable)?;
    if count >= 128 {
        return Err((4, "too many outstanding login codes".into()));
    }
    let code = random()?;
    let digest = Sha256::digest(code.as_bytes());
    let inserted = tx
        .execute(
            "INSERT INTO codes SELECT ?1,actor,?2,unixepoch()+300,NULL FROM identity WHERE slot=1",
            params![digest.as_slice(), origin],
        )
        .map_err(unavailable)?;
    if inserted != 1 {
        return Err((4, "initialize this home before issuing login codes".into()));
    }
    tx.commit().map_err(unavailable)?;
    Ok(code)
}

pub(super) fn consume(home: &Path, actor: &PrincipalId, origin: &str, code: &str) -> Result<bool> {
    if code.len() != 43 {
        return Ok(false);
    }
    let db = database(home, false)?;
    let digest = Sha256::digest(code.as_bytes());
    let changed=db.execute("UPDATE codes SET consumed=unixepoch() WHERE digest=?1 AND actor=?2 AND origin=?3 AND consumed IS NULL AND expires>unixepoch()",params![digest.as_slice(),actor.as_str(),origin]).map_err(unavailable)?;
    Ok(changed == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, Barrier},
        thread,
    };

    #[test]
    fn private_owner_credential_survives_reopen_and_rejects_an_insecure_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let a = owner(tmp.path()).unwrap();
        assert_eq!(a, owner(tmp.path()).unwrap());
        let path = tmp.path().join("auth/owner.token");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(owner(tmp.path()).is_err());
    }

    #[test]
    fn one_shot_codes_bind_origin_principal_and_expiry() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let actor: PrincipalId = "actor_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
        let other = "actor_01ARZ3NDEKTSV4RRFFQ69G5FAW".parse().unwrap();
        let origin = "http://127.0.0.1:7337";
        initialize(home, &actor).unwrap();
        let code = issue(home, origin).unwrap();
        assert!(!consume(home, &actor, "http://localhost:7337", &code).unwrap());
        assert!(!consume(home, &other, origin, &code).unwrap());
        let gate = Arc::new(Barrier::new(2));
        thread::scope(|scope| {
            let workers: Vec<_> = (0..2)
                .map(|_| {
                    let gate = gate.clone();
                    let actor = &actor;
                    let code = &code;
                    scope.spawn(move || {
                        gate.wait();
                        consume(home, actor, origin, code).unwrap()
                    })
                })
                .collect();
            assert_eq!(
                workers
                    .into_iter()
                    .map(|w| w.join().unwrap())
                    .filter(|ok| *ok)
                    .count(),
                1
            );
        });
        let old = issue(home, origin).unwrap();
        database(home, false)
            .unwrap()
            .execute("UPDATE codes SET expires=unixepoch()-1", [])
            .unwrap();
        assert!(!consume(home, &actor, origin, &old).unwrap());
        assert!(issue(home, "https://example.com/path").is_err());
    }
}
