use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fs, path::PathBuf};
use tempfile::TempDir;
use tenon_core::Counter;
use tenon_store::{
    Store,
    definitions::WorkflowDefinition,
    schedules::{Authorization, DateTime, FireStatus, ScheduleDefinition, ScheduleStoreError, Utc},
};

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}
struct Fixture {
    _dir: TempDir,
    home: PathBuf,
    root: PathBuf,
    store: Store,
    definition: ScheduleDefinition,
}
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let root = dir.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let mut store = Store::open(&home).unwrap();
    let ws = store.register_workspace(&root, "test").unwrap();
    let wf = WorkflowDefinition::parse(include_bytes!(
        "../../../specification/examples/workflow.json"
    ))
    .unwrap();
    store.publish_workflow(&wf, None).unwrap();
    let raw = json!({"workflow_revision":wf.revision(),"workspace_id":ws.id,"inputs":{"proposal":"first"},
        "trigger":{"cron":"* * * * *","timezone":"UTC"},"misfire":"latest","lookback_seconds":3600,"enabled":true});
    let definition = ScheduleDefinition::parse(&serde_json::to_vec(&raw).unwrap()).unwrap();
    Fixture {
        _dir: dir,
        home,
        root,
        store,
        definition,
    }
}

#[test]
fn restart_rollback_overlap_and_historical_pins() {
    let mut f = fixture();
    let owner = f.store.owner_id().unwrap();
    let registered = f
        .store
        .create_schedule(&f.definition, &owner, at("2026-01-01T01:00:10Z"))
        .unwrap();
    let due = at("2026-01-01T01:01:00Z");
    // Fail after the run event was appended, at the fire insert. Reopening must find neither.
    let db = Connection::open(f.home.join("tenon.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_fire BEFORE INSERT ON fires BEGIN SELECT RAISE(ABORT,'test failure'); END;").unwrap();
    assert!(f.store.tick_local_schedule(&registered.id, due).is_err());
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM events", [], |row| row
            .get::<_, u32>(0))
            .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER fail_fire").unwrap();
    drop(db);
    drop(f.store);
    f.store = Store::open(&f.home).unwrap();
    let first = f.store.tick_local_schedule(&registered.id, due).unwrap();
    assert_eq!(first.fires.len(), 1);
    assert_eq!(first.fires[0].status, FireStatus::Admitted);
    let run = first.fires[0].run_id.as_ref().unwrap();
    let events = f.store.events_after(run, Counter::default(), 5).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data["to"], "queued");
    let scope = f.store.scheduled_launch(run).unwrap().unwrap();
    assert_eq!(scope.principal, owner);
    assert_eq!(scope.schedule_revision, registered.revision);
    assert_eq!(scope.workflow_id, "review");
    assert_eq!(scope.definition.inputs["proposal"], "first");
    assert_eq!(
        events[0].data["pinned_revisions"]["workspace"],
        scope.workspace_revision
    );
    drop(f.store);
    f.store = Store::open(&f.home).unwrap();
    assert!(
        f.store
            .tick_local_schedule(&registered.id, due)
            .unwrap()
            .fires
            .is_empty()
    );
    let overlap = f
        .store
        .tick_local_schedule(&registered.id, at("2026-01-01T01:02:00Z"))
        .unwrap();
    assert_eq!(overlap.fires[0].status, FireStatus::Overlap);
    assert!(overlap.fires[0].run_id.is_none());
    f.definition.inputs.insert("proposal".into(), json!("new"));
    let updated = f
        .store
        .replace_schedule(
            &registered.id,
            &registered.revision,
            &f.definition,
            at("2026-01-01T01:02:30Z"),
        )
        .unwrap();
    assert_ne!(updated.revision, registered.revision);
    assert_eq!(
        f.store
            .scheduled_launch(run)
            .unwrap()
            .unwrap()
            .definition
            .inputs["proposal"],
        "first"
    );
    let audit = f.store.schedule_fires(&registered.id, None, 10).unwrap();
    assert_eq!(audit.len(), 2);
    assert_eq!(audit[0].run_id.as_ref(), Some(run));
}

#[test]
fn authority_changes_and_workspace_replacement_block_admission() {
    let mut f = fixture();
    let owner = f.store.owner_id().unwrap();
    let registered = f
        .store
        .create_schedule(&f.definition, &owner, at("2026-01-01T00:00:10Z"))
        .unwrap();
    let due = at("2026-01-01T00:01:00Z");
    assert!(matches!(
        f.store
            .tick_schedule(&registered.id, due, |_| Authorization::Unavailable),
        Err(ScheduleStoreError::Unavailable)
    ));
    let denied = f
        .store
        .tick_schedule(&registered.id, due, |scope| {
            assert_eq!(scope.principal, &owner);
            assert_eq!(scope.workspace, &f.definition.workspace_id);
            Authorization::Denied
        })
        .unwrap();
    assert_eq!(denied.fires[0].status, FireStatus::Denied);
    fs::rename(&f.root, f.root.with_file_name("old")).unwrap();
    fs::create_dir(&f.root).unwrap();
    assert!(matches!(
        f.store
            .tick_local_schedule(&registered.id, at("2026-01-01T00:02:00Z")),
        Err(ScheduleStoreError::Unavailable)
    ));
    assert_eq!(
        f.store
            .schedule_fires(&registered.id, None, 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn no_retroactive_fires_after_pause_and_edit_and_unknown_revision_rejected() {
    let mut f = fixture();
    let owner = f.store.owner_id().unwrap();
    let start = at("2026-01-01T00:00:00Z");
    let reg = f
        .store
        .create_schedule(&f.definition, &owner, start)
        .unwrap();
    let mut bad = f.definition.clone();
    bad.workflow_revision = "0".repeat(64);
    assert!(matches!(
        f.store
            .replace_schedule(&reg.id, &reg.revision, &bad, start),
        Err(ScheduleStoreError::NotFound)
    ));
    f.definition.enabled = false;
    let paused = f
        .store
        .replace_schedule(&reg.id, &reg.revision, &f.definition, start)
        .unwrap();
    assert!(matches!(
        f.store
            .replace_schedule(&reg.id, &reg.revision, &f.definition, start),
        Err(ScheduleStoreError::Precondition)
    ));
    assert!(
        f.store
            .tick_local_schedule(&reg.id, at("2026-01-01T06:00:00Z"))
            .unwrap()
            .fires
            .is_empty()
    );
    f.definition.enabled = true;
    let resumed = f
        .store
        .replace_schedule(
            &reg.id,
            &paused.revision,
            &f.definition,
            at("2026-01-01T07:00:00Z"),
        )
        .unwrap();
    assert_eq!(resumed.status, "enabled");
    let fire = f
        .store
        .tick_local_schedule(&reg.id, at("2026-01-01T07:01:00Z"))
        .unwrap();
    assert_eq!(fire.fires.len(), 1);
    let events = f
        .store
        .events_after(
            fire.fires[0].run_id.as_ref().unwrap(),
            Counter::default(),
            1,
        )
        .unwrap();
    assert_ne!(events[0].data["pinned_revisions"]["schedule"], Value::Null);
}
