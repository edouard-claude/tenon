use rusqlite::{Connection, params};
use std::{fs, os::unix::fs::symlink};
use tenon_store::{Error, MAX_ARTIFACT_BYTES, Store};

#[test]
fn snapshot_pins_inventory_and_restores_every_blob_into_a_new_home() {
    let tmp = tempfile::tempdir().unwrap();
    let original = tmp.path().join("original");
    let archive = tmp.path().join("backup.sqlite");
    let restored = tmp.path().join("restored");
    let mut store = Store::open(&original).unwrap();
    let content = b"durable artifact";
    let first = store.put_artifact("text/plain", content).unwrap();
    assert_eq!(first, store.put_artifact("text/plain", content).unwrap());
    assert!(matches!(
        store.put_artifact("text/html", content),
        Err(Error::ArtifactConflict(_))
    ));
    let empty = store.put_artifact("application/octet-stream", b"").unwrap();
    store.backup(&archive).unwrap();
    let later = store.put_artifact("text/plain", b"later").unwrap();
    drop(store);
    fs::remove_dir_all(original).unwrap();
    Store::restore(&archive, &restored).unwrap();
    let copy = Store::open(&restored).unwrap();
    assert_eq!(copy.read_artifact(&first.digest).unwrap(), content);
    assert!(copy.read_artifact(&empty.digest).unwrap().is_empty());
    assert!(matches!(
        copy.read_artifact(&later.digest),
        Err(Error::ArtifactNotFound)
    ));
    let db = Connection::open(restored.join("tenon.sqlite")).unwrap();
    assert!(!db.table_exists(None, "backup_artifacts").unwrap());
}

#[test]
fn corrupt_pack_or_corrupt_disk_blob_stops_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("live");
    let backup = tmp.path().join("archive");
    let new_home = tmp.path().join("copy");
    let mut store = Store::open(&home).unwrap();
    let item = store.put_artifact("text/plain", b"abc").unwrap();
    store.backup(&backup).unwrap();
    let db = Connection::open(&backup).unwrap();
    db.execute("UPDATE backup_artifacts SET bytes=?1", [b"abd"])
        .unwrap();
    drop(db);
    assert!(
        matches!(Store::restore(&backup,&new_home),Err(Error::ArtifactIntegrity(d)) if d==item.digest)
    );
    assert!(!new_home.join("tenon.sqlite").exists());

    fs::write(home.join("artifacts").join(&item.digest), b"abd").unwrap();
    let second = tmp.path().join("second");
    assert!(matches!(store.backup(&second),Err(Error::ArtifactIntegrity(d)) if d==item.digest));
    assert!(!second.exists());
    drop(store);
    assert!(matches!(Store::open(&home),Err(Error::ArtifactIntegrity(d)) if d==item.digest));
}

#[test]
fn failed_inventory_commit_leaves_an_unpublished_blob_and_retry_is_safe() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let db = Connection::open(home.path().join("tenon.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER full_disk BEFORE INSERT ON artifacts BEGIN SELECT RAISE(ABORT,'simulated full disk'); END;").unwrap();
    assert!(store.put_artifact("text/plain", b"abc").is_err());
    let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert!(home.path().join("artifacts").join(hash).is_file());
    assert!(matches!(
        store.read_artifact(hash),
        Err(Error::ArtifactNotFound)
    ));
    db.execute_batch("DROP TRIGGER full_disk").unwrap();
    assert_eq!(
        store.put_artifact("text/plain", b"abc").unwrap().digest,
        hash
    );
    assert!(matches!(
        store.put_artifact("text/plain", &vec![0; MAX_ARTIFACT_BYTES + 1]),
        Err(Error::InvalidArtifact)
    ));
}

#[test]
fn corrupt_archive_cannot_install_a_path_outside_the_artifact_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("live");
    let packed = tmp.path().join("packed");
    let copy = tmp.path().join("copy");
    let mut store = Store::open(&home).unwrap();
    store.put_artifact("text/plain", b"abc").unwrap();
    store.backup(&packed).unwrap();
    let db = Connection::open(&packed).unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    for table in ["artifacts", "backup_artifacts"] {
        db.execute(&format!("UPDATE {table} SET digest=?1"), ["../escaped"])
            .unwrap();
    }
    assert!(Store::restore(&packed, &copy).is_err());
    assert!(!copy.join("escaped").exists());
    assert!(!copy.join("tenon.sqlite").exists());
}

#[test]
fn refuses_symbolic_links_to_blob_files_and_storage_directory() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let outside = temp.path().join("external");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir(&outside).unwrap();
    symlink(&outside, home.join("artifacts")).unwrap();
    assert!(Store::open(&home).is_err());
    fs::remove_file(home.join("artifacts")).unwrap();
    let mut store = Store::open(&home).unwrap();
    let item = store.put_artifact("text/plain", b"abc").unwrap();
    let blob = home.join("artifacts").join(&item.digest);
    let external = outside.join("abc");
    fs::rename(&blob, &external).unwrap();
    symlink(&external, &blob).unwrap();
    assert!(matches!(
        store.read_artifact(&item.digest),
        Err(Error::ArtifactIntegrity(_))
    ));
}

#[test]
fn restore_of_format_two_preserves_history_and_migrates_on_open() {
    let tmp = tempfile::tempdir().unwrap();
    let old = tmp.path().join("old");
    fs::create_dir(&old).unwrap();
    fs::write(
        old.join("tenon.sqlite"),
        include_bytes!("fixtures/pre-r2.sqlite"),
    )
    .unwrap();
    drop(Store::open(&old).unwrap());
    let db = Connection::open(old.join("tenon.sqlite")).unwrap();
    db.execute_batch("DROP TABLE keyed_disputes; DROP TABLE keyed_acceptances; DROP TABLE keyed_claims; DROP TABLE command_proposals; DROP TABLE command_profiles; DROP TABLE workflow_sessions; DROP TABLE contract_heads; DROP TABLE codex_turns; DROP TABLE mcp_connections; DROP TABLE plugin_audit; DROP TABLE plugins; DROP TABLE plugin_versions; DROP TABLE workflow_children; DROP TABLE run_requests; DROP TABLE managed_sessions; DROP TABLE session_forks; DROP TABLE fires; DROP TABLE schedules; DROP TABLE schedule_revisions; DROP TABLE idempotency; DROP TABLE local_owner; DROP TABLE workspaces; DROP TABLE artifacts; PRAGMA user_version=2;")
        .unwrap();
    drop(db);
    let restored = tmp.path().join("migrated");
    Store::restore(&old.join("tenon.sqlite"), &restored).unwrap();
    let mut store = Store::open(&restored).unwrap();
    let id = "run_00000000000000000000000000".parse().unwrap();
    assert_eq!(
        store
            .events_after(&id, Default::default(), 10)
            .unwrap()
            .len(),
        5
    );
    store.put_artifact("text/plain", b"abc").unwrap();
    let db = Connection::open(restored.join("tenon.sqlite")).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", params![], |row| row.get::<_, i64>(0))
            .unwrap(),
        tenon_store::STORE_VERSION
    );
    let backups: Vec<_> = fs::read_dir(&restored)
        .unwrap()
        .map(Result::unwrap)
        .filter(|file| file.file_name().to_string_lossy().starts_with("tenon-v2-"))
        .collect();
    assert_eq!(backups.len(), 1);
}

#[test]
fn format_three_upgrade_saves_an_independent_blob_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let mut store = tenon_store::Store::open(home.path()).unwrap();
    let blob = store.put_artifact("text/plain", b"prior content").unwrap();
    drop(store);
    let db = rusqlite::Connection::open(home.path().join("tenon.sqlite")).unwrap();
    db.execute_batch("DROP TABLE keyed_disputes; DROP TABLE keyed_acceptances; DROP TABLE keyed_claims; DROP TABLE command_proposals; DROP TABLE command_profiles; DROP TABLE workflow_sessions; DROP TABLE contract_heads; DROP TABLE codex_turns; DROP TABLE mcp_connections; DROP TABLE plugin_audit; DROP TABLE plugins; DROP TABLE plugin_versions; DROP TABLE workflow_children; DROP TABLE run_requests; DROP TABLE managed_sessions; DROP TABLE session_forks; DROP TABLE fires; DROP TABLE schedules; DROP TABLE schedule_revisions; DROP TABLE idempotency; DROP TABLE local_owner; DROP TABLE workspaces; DROP TABLE workflow_layouts; DROP TABLE workflow_heads; DROP TABLE workflow_revisions; PRAGMA user_version=3;").unwrap();
    drop(db);
    let upgraded = tenon_store::Store::open(home.path()).unwrap();
    assert_eq!(
        upgraded.read_artifact(&blob.digest).unwrap(),
        b"prior content"
    );
    let backup = std::fs::read_dir(home.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|entry| {
            entry
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("tenon-v3-backup-")
        })
        .unwrap()
        .join("snapshot.sqlite");
    let restored = tempfile::tempdir().unwrap();
    tenon_store::Store::restore(&backup, restored.path()).unwrap();
    assert_eq!(
        tenon_store::Store::open(restored.path())
            .unwrap()
            .read_artifact(&blob.digest)
            .unwrap(),
        b"prior content"
    );
}
