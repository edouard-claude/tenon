use super::{Error, Store};
use serde_json::json;
use std::{sync::mpsc, time::Duration};
use tenon_core::Counter;
use tenon_protocol::Event;

fn admission() -> Event {
    serde_json::from_value(json!({
        "version":1, "run_id":format!("run_{}",ulid::Ulid::new()), "seq":"1", "generation":"0",
        "kind":"run.transition", "at":"2026-12-03T00:00:00Z",
        "data":{"from":null,"to":"queued","reason":"admitted","pinned_revisions":{"profile":"0".repeat(64)}}
    })).unwrap()
}

#[test]
fn owner_shutdown_releases_lock_even_with_an_inherited_descriptor() {
    let temp = tempfile::tempdir().unwrap();
    let db = Store::open(temp.path()).unwrap();
    let inherited = db._ownership.file.try_clone().unwrap();
    assert!(matches!(Store::open(temp.path()), Err(Error::Busy)));
    drop(db);
    let next_owner = Store::open(temp.path()).unwrap();
    drop(inherited);
    assert!(matches!(Store::open(temp.path()), Err(Error::Busy)));
    drop(next_owner);
}

#[test]
fn disk_full_rolls_back_event_and_projection_then_allows_retry_after_restart() {
    let temp = tempfile::tempdir().unwrap();
    let mut db = Store::open(temp.path()).unwrap();
    let pages: i64 = db
        .connection
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    db.connection
        .pragma_update(None, "max_page_count", pages)
        .unwrap();
    let event = (0..256)
        .find_map(|_| {
            let event = admission();
            match db.append(&event, Counter::default()) {
                Ok(()) => None,
                Err(Error::Sql(rusqlite::Error::SqliteFailure(e, _)))
                    if e.code == rusqlite::ErrorCode::DiskFull =>
                {
                    Some(event)
                }
                other => panic!("unexpected result {other:?}"),
            }
        })
        .expect("SQLite must hit its page ceiling");
    assert!(
        db.events_after(&event.run_id, Counter::default(), 2)
            .unwrap()
            .is_empty()
    );
    assert!(db.run_projection(&event.run_id).unwrap().state.is_none());
    drop(db);
    let mut db = Store::open(temp.path()).unwrap();
    db.append(&event, Counter::default()).unwrap();
    db.verify_projections().unwrap();
    assert_eq!(
        db.events_after(&event.run_id, Counter::default(), 2)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn online_backup_while_owner_appends_restores_a_consistent_prefix() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("owner");
    let mut owner = Store::open(&home).unwrap();
    let (ready, start) = mpsc::channel();
    let (stop, stopped) = mpsc::channel();
    let writer = std::thread::spawn(move || {
        let mut rows = vec![];
        for i in 0..128u8 {
            let blob = owner
                .put_artifact("application/octet-stream", &[i])
                .unwrap();
            let e = admission();
            owner.append(&e, Counter::default()).unwrap();
            rows.push((e.run_id, blob.digest));
            if i == 0 {
                ready.send(()).unwrap();
            }
            if stopped.recv_timeout(Duration::from_millis(2)).is_ok() {
                break;
            }
        }
        rows
    });
    start.recv().unwrap();
    let target = temp.path().join("backup.sqlite");
    let backup = Store::backup_home(&home, &target);
    let _ = stop.send(());
    let written = writer.join().unwrap();
    backup.unwrap();
    let restore = temp.path().join("restored");
    Store::restore(&target, &restore).unwrap();
    let backup = Store::open(&restore).unwrap();
    let mut prefix = 0;
    for (i, (id, digest)) in written.iter().enumerate() {
        if backup.run_projection(id).unwrap().state.is_some() {
            assert_eq!(prefix, i);
            assert_eq!(backup.read_artifact(digest).unwrap(), [i as u8]);
            prefix += 1;
        }
    }
    assert!(prefix > 0);
    backup.verify_projections().unwrap();
}

#[test]
fn interrupted_upgrade_preserves_previous_schema_and_can_be_retried() {
    const ENV: &str = "TENON_TEST_CRASH_DURING_V9_UPGRADE";
    if let Some(home) = std::env::var_os(ENV) {
        let home = std::path::Path::new(&home);
        let mut connection = rusqlite::Connection::open(home.join("tenon.sqlite")).unwrap();
        connection
            .commit_hook(Some(|| -> bool { std::process::exit(79) }))
            .unwrap();
        super::migration::initialize(&mut connection, home, 9).unwrap();
        panic!("upgrade did not reach COMMIT");
    }

    let dir = tempfile::tempdir().unwrap();
    let mut db = Store::open(dir.path()).unwrap();
    let event = admission();
    db.append(&event, Counter::default()).unwrap();
    db.connection
        .execute_batch("DROP TABLE keyed_disputes; DROP TABLE keyed_acceptances; DROP TABLE keyed_claims; DROP TABLE command_proposals; DROP TABLE command_profiles; DROP TABLE workflow_sessions; DROP TABLE contract_heads; DROP TABLE codex_turns; PRAGMA user_version=9;")
        .unwrap();
    drop(db);
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "capacity_tests::interrupted_upgrade_preserves_previous_schema_and_can_be_retried",
        ])
        .env(ENV, dir.path())
        .status()
        .unwrap();
    assert_eq!(child.code(), Some(79));
    let old = rusqlite::Connection::open(dir.path().join("tenon.sqlite")).unwrap();
    let version: i64 = old
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 9);
    let tables: i64 = old
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='codex_turns'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
    drop(old);
    let db = Store::open(dir.path()).unwrap();
    assert_eq!(
        db.run_projection(&event.run_id).unwrap().last_seq,
        event.seq
    );
    db.verify_projections().unwrap();
}

#[test]
#[ignore = "release performance measurement"]
fn measure_durable_event_append() {
    let tmp = tempfile::tempdir().unwrap();
    let mut db = Store::open(tmp.path()).unwrap();
    let mut micros = Vec::new();
    for _ in 0..100 {
        let event = admission();
        let started = std::time::Instant::now();
        db.append(&event, Counter::default()).unwrap();
        micros.push(started.elapsed().as_micros() as u64);
    }
    micros.sort_unstable();
    db.verify_projections().unwrap();
    let report = json!({"test_id":"T03","operation":"one journal event and its projection, synchronous FULL",
        "samples":micros.len(),"p95_us":micros[94],"max_us":micros[99],"p95_limit_us":250_000,
        "source_commit":std::env::var("GITHUB_SHA").ok(),"os":std::env::consts::OS,"arch":std::env::consts::ARCH});
    println!("{report}");
    if let Some(path) = std::env::var_os("TENON_APPEND_REPORT") {
        std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
    assert!(
        micros[94] <= 250_000,
        "journal append exceeded the CI limit"
    );
}

#[test]
fn journal_commit_survives_process_loss_at_transaction_boundaries() {
    const CHILD: &str = "TENON_TEST_JOURNAL_BOUNDARY";
    const HOME: &str = "TENON_TEST_JOURNAL_HOME";
    const ID: &str = "run_00000000000000000000000001";
    if let Ok(point) = std::env::var(CHILD) {
        let mut db = Store::open(std::path::Path::new(&std::env::var_os(HOME).unwrap())).unwrap();
        let mut event = admission();
        event.run_id = ID.parse().unwrap();
        match point.as_str() {
            "insert" => db.connection.update_hook(Some(
                |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                    if table == "events" {
                        std::process::exit(71);
                    }
                },
            )),
            "commit" => db
                .connection
                .commit_hook(Some(|| -> bool { std::process::exit(72) })),
            "published" => Ok(()),
            _ => panic!("unknown boundary"),
        }
        .unwrap();
        db.append(&event, Counter::default()).unwrap();
        std::process::exit(73);
    }
    let id = ID.parse().unwrap();
    for (point, code, committed) in [
        ("insert", 71, false),
        ("commit", 72, false),
        ("published", 73, true),
    ] {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "capacity_tests::journal_commit_survives_process_loss_at_transaction_boundaries",
            ])
            .env(CHILD, point)
            .env(HOME, home.path())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(code), "{point}");
        for _ in 0..2 {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let db = loop {
                match Store::open(home.path()) {
                    Ok(db) => break db,
                    Err(Error::Busy) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("reopen after {point}: {error}"),
                }
            };
            db.verify_projections().unwrap();
            let events = db.events_after(&id, Counter::default(), 2).unwrap();
            assert_eq!(events.len(), usize::from(committed), "{point}");
            let view = db.run_projection(&id).unwrap();
            assert_eq!(view.last_seq.get(), u64::from(committed), "{point}");
            assert_eq!(
                view.state,
                committed.then_some(tenon_protocol::RunState::Queued)
            );
        }
    }
}
