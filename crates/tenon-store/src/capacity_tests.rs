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
