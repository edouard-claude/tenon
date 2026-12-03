use super::*;
use crate::definitions::WorkflowDefinition;
use std::{fs, path::Path, process::Command};

/// The subprocess exits inside SQLite's pre-commit hook. Its home lock and journal
/// connections are abandoned with both the run and the fire still uncommitted.
#[test]
fn abrupt_loss_at_fire_commit() {
    let now: DateTime<Utc> = "2026-01-01T12:01:00Z".parse().unwrap();
    if let Ok(home) = std::env::var("TENON_TEST_FIRE_CRASH_HOME") {
        let id = std::env::var("TENON_TEST_FIRE_CRASH_ID")
            .unwrap()
            .parse()
            .unwrap();
        let mut store = Store::open(Path::new(&home)).unwrap();
        store
            .connection
            .commit_hook(Some(|| -> bool { std::process::exit(73) }))
            .unwrap();
        store.tick_local_schedule(&id, now).unwrap();
        panic!("fire transaction did not reach commit hook");
    }
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let ws_root = tmp.path().join("workspace");
    fs::create_dir(&ws_root).unwrap();
    let mut store = Store::open(&home).unwrap();
    let ws = store.register_workspace(&ws_root, "fixture").unwrap();
    let wf = WorkflowDefinition::parse(include_bytes!(
        "../../../../specification/examples/workflow.json"
    ))
    .unwrap();
    store.publish_workflow(&wf, None).unwrap();
    let data = json!({"workspace_id":ws.id,"workflow_revision":wf.revision(),"inputs":{"proposal":"x"},
        "trigger":{"at":"2026-01-01T12:01:00Z"},"misfire":"skip","lookback_seconds":0,"enabled":true});
    let definition = ScheduleDefinition::parse(&serde_json::to_vec(&data).unwrap()).unwrap();
    let owner = store.owner_id().unwrap();
    let schedule = store
        .create_schedule(&definition, &owner, "2026-01-01T12:00:00Z".parse().unwrap())
        .unwrap();
    drop(store);
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "schedules::crash_tests::abrupt_loss_at_fire_commit",
        ])
        .env("TENON_TEST_FIRE_CRASH_HOME", &home)
        .env("TENON_TEST_FIRE_CRASH_ID", schedule.id.as_str())
        .output()
        .unwrap();
    assert_eq!(child.status.code(), Some(73), "{child:?}");
    let mut store = Store::open(&home).unwrap();
    assert_eq!(
        store
            .connection
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        0
    );
    assert!(
        store
            .schedule_fires(&schedule.id, None, 10)
            .unwrap()
            .is_empty()
    );
    let recovered = store.tick_local_schedule(&schedule.id, now).unwrap();
    assert_eq!(recovered.fires.len(), 1);
    assert_eq!(recovered.fires[0].status, FireStatus::Admitted);
    assert!(
        store
            .tick_local_schedule(&schedule.id, now)
            .unwrap()
            .fires
            .is_empty()
    );
    store.verify_projections().unwrap();
}
