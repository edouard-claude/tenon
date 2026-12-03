use rusqlite::Connection;
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt};
use tenon_runtime::settings::{self, Error, Resource};
use tenon_store::Store;

const KEY: &str = "settings-atomic-recovery-0001";

#[test]
fn settings_interrupted_profile_publication_recovers_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = settings::ensure_default(dir.path()).unwrap();
    let original = format!(
        "# unrelated operator note\n{}",
        fs::read_to_string(&path).unwrap()
    );
    fs::write(&path, original).unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let db = Connection::open(dir.path().join("tenon.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER reject_receipt BEFORE INSERT ON idempotency WHEN NEW.operation LIKE 'settings-write/%' BEGIN SELECT RAISE(ABORT,'simulated receipt failure'); END;").unwrap();
    let definition = json!({"kind":"mlx","model":"demo","endpoint":"http://127.0.0.1:8000/v1"});
    let apply = |s: &mut Store| {
        settings::put(
            s,
            &path,
            Resource::Model("created"),
            None,
            KEY,
            definition.clone(),
        )
    };
    assert!(matches!(apply(&mut store), Err(Error::Store(_))));
    let updated = fs::read(&path).unwrap();
    assert!(updated.starts_with(b"# unrelated operator note"));
    assert_eq!(
        settings::get(&path, Resource::Model("created"))
            .unwrap()
            .body["definition"],
        definition
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let pending = || {
        db.query_row(
            "SELECT count(*) FROM idempotency WHERE operation LIKE 'settings-pending/%'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(pending(), 1);
    db.execute_batch("DROP TRIGGER reject_receipt").unwrap();
    drop(store);
    let mut store = Store::open(dir.path()).unwrap();
    settings::recover(&mut store, &path).unwrap();
    assert_eq!(pending(), 0);
    let receipt = apply(&mut store).unwrap();
    assert_eq!(receipt.body["definition"], definition);
    assert_eq!(fs::read(&path).unwrap(), updated);
    for artifact in fs::read_dir(dir.path().join("artifacts")).unwrap() {
        let artifact = artifact.unwrap();
        assert!(
            !String::from_utf8_lossy(&fs::read(artifact.path()).unwrap())
                .contains("unrelated operator note")
        );
    }
    assert!(matches!(
        settings::put(
            &mut store,
            &path,
            Resource::Model("created"),
            None,
            KEY,
            json!({})
        ),
        Err(Error::Conflict)
    ));
}

#[test]
fn settings_pending_external_edit_survives_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = settings::ensure_default(dir.path()).unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let db = Connection::open(dir.path().join("tenon.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER reject_receipt BEFORE INSERT ON idempotency WHEN NEW.operation LIKE 'settings-write/%' BEGIN SELECT RAISE(ABORT,'simulated receipt failure'); END;").unwrap();
    let model = json!({"kind":"mlx","model":"a","endpoint":"http://127.0.0.1/v1"});
    assert!(matches!(
        settings::put(
            &mut store,
            &path,
            Resource::Model("created"),
            None,
            KEY,
            model.clone()
        ),
        Err(Error::Store(_))
    ));
    db.execute_batch("DROP TRIGGER reject_receipt").unwrap();
    let external = format!(
        "# external revision\n{}",
        fs::read_to_string(&path).unwrap()
    );
    fs::write(&path, &external).unwrap();
    settings::recover(&mut store, &path).unwrap();
    assert!(matches!(
        settings::put(
            &mut store,
            &path,
            Resource::Model("created"),
            None,
            KEY,
            model
        ),
        Err(Error::Conflict)
    ));
    assert_eq!(fs::read_to_string(path).unwrap(), external);
}
