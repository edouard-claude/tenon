use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fs, path::PathBuf};
use tempfile::TempDir;
use tenon_core::Counter;
use tenon_store::{
    Store,
    definitions::WorkflowDefinition,
    schedules::{Authorization, FireStatus, ScheduleDefinition, ScheduleStoreError, Timestamp},
};

fn at(text: &str) -> Timestamp {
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
fn pages_existing_fire_keys_without_repeating_fractional_instants() {
    let mut f = fixture();
    let owner = f.store.owner_id().unwrap();
    let schedule = f
        .store
        .create_schedule(&f.definition, &owner, at("2026-01-01T00:00:00Z"))
        .unwrap();
    let db = Connection::open(f.home.join("tenon.sqlite")).unwrap();
    let keys = [
        "2026-01-01T01:00:00+00:00",
        "2026-01-01T01:00:00.100+00:00",
        "2026-01-01T01:00:00.100010+00:00",
        "2026-01-01T01:00:00.100010001+00:00",
    ];
    for key in keys {
        db.execute(
            "INSERT INTO fires(schedule_id, scheduled_utc, schedule_revision, status) VALUES(?1, ?2, ?3, 'misfire')",
            rusqlite::params![schedule.id.as_str(), key, schedule.revision],
        ).unwrap();
    }
    let mut cursor = None;
    for key in keys {
        let page = f.store.schedule_fires(&schedule.id, cursor, 1).unwrap();
        assert_eq!(page[0].scheduled_utc, at(key));
        assert_eq!(page[0].scheduled_utc.key(), key);
        cursor = Some(page[0].scheduled_utc);
    }
    assert!(
        f.store
            .schedule_fires(&schedule.id, cursor, 1)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn leap_second_fire_identities_survive_planning_storage_and_paging() {
    use tenon_store::schedules::parse_rfc3339;
    let mut f = fixture();
    let owner = f.store.owner_id().unwrap();
    let mut doc = serde_json::to_value(&f.definition).unwrap();
    doc["trigger"] = json!({"at":"2017-01-01T05:29:60.250+05:30"});
    doc["misfire"] = json!("skip");
    let once = ScheduleDefinition::parse(&serde_json::to_vec(&doc).unwrap()).unwrap();
    let schedule = f
        .store
        .create_schedule(&once, &owner, at("2016-12-31T23:59:00Z"))
        .unwrap();
    let leap = parse_rfc3339("2016-12-31T23:59:60.250Z").unwrap();
    // A POSIX clock cannot observe the slot before the next minute starts.
    let early = f
        .store
        .tick_local_schedule(&schedule.id, at("2016-12-31T23:59:59.999999999Z"))
        .unwrap();
    assert!(early.fires.is_empty());
    let minute = at("2017-01-01T00:00:00Z");
    let due = f.store.tick_local_schedule(&schedule.id, minute).unwrap();
    assert_eq!(due.fires.len(), 1);
    assert_eq!(due.fires[0].scheduled_utc, leap);
    assert_eq!(due.fires[0].status, FireStatus::Admitted);
    assert!(
        f.store
            .tick_local_schedule(&schedule.id, minute)
            .unwrap()
            .fires
            .is_empty()
    );
    let run = due.fires[0].run_id.clone().unwrap();
    assert_eq!(
        f.store
            .scheduled_launch(&run)
            .unwrap()
            .unwrap()
            .scheduled_utc,
        leap
    );
    let db = Connection::open(f.home.join("tenon.sqlite")).unwrap();
    let stored: String = db
        .query_row(
            "SELECT scheduled_utc FROM fires WHERE schedule_id=?1",
            [schedule.id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, "2016-12-31T23:59:60.250+00:00");
    // Keys written by earlier releases sort around it as text and as instants.
    let keys = [
        "2016-12-31T23:59:59.999+00:00",
        "2016-12-31T23:59:60+00:00",
        "2016-12-31T23:59:60.250+00:00",
        "2016-12-31T23:59:60.250001+00:00",
        "2017-01-01T00:00:00+00:00",
    ];
    for key in keys.iter().filter(|key| **key != stored) {
        db.execute(
            "INSERT INTO fires(schedule_id, scheduled_utc, schedule_revision, status) VALUES(?1, ?2, ?3, 'misfire')",
            rusqlite::params![schedule.id.as_str(), key, schedule.revision],
        ).unwrap();
    }
    let mut cursor = None;
    for key in keys {
        let page = f.store.schedule_fires(&schedule.id, cursor, 1).unwrap();
        assert_eq!(page[0].scheduled_utc, parse_rfc3339(key).unwrap());
        assert_eq!(page[0].scheduled_utc.key(), key);
        cursor = Some(page[0].scheduled_utc);
    }
    assert!(
        f.store
            .schedule_fires(&schedule.id, cursor, 1)
            .unwrap()
            .is_empty()
    );
    // A cursor persisted on a leap second stays readable and exclusive.
    db.execute(
        "UPDATE schedules SET cursor_utc='2016-12-31T23:59:60.250+00:00' WHERE id=?1",
        [schedule.id.as_str()],
    )
    .unwrap();
    assert!(
        f.store
            .preview_schedule(&schedule.id, minute)
            .unwrap()
            .fires
            .is_empty()
    );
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

#[test]
fn snapshot_import_fences_old_admissions_and_elapsed_slots_but_future_triggers_still_fire() {
    use std::time::Duration;
    use tenon_protocol::RunState;
    let mut f = fixture();
    let owner = f.store.owner_id().unwrap();
    let now = Timestamp::now();
    let cursor = now - Duration::from_secs(180);
    let old = now - Duration::from_secs(120);
    let elapsed = now - Duration::from_secs(60);
    let ahead = now + Duration::from_secs(3600);
    let once = |at: Timestamp| {
        let mut doc = serde_json::to_value(&f.definition).unwrap();
        doc["trigger"] = json!({"at":at.to_string()});
        ScheduleDefinition::parse(&serde_json::to_vec(&doc).unwrap()).unwrap()
    };
    let historical = f.store.create_schedule(&once(old), &owner, cursor).unwrap();
    let due_in_snapshot_gap = f
        .store
        .create_schedule(&once(elapsed), &owner, cursor)
        .unwrap();
    let future = f
        .store
        .create_schedule(&once(ahead), &owner, cursor)
        .unwrap();
    let before = f
        .store
        .tick_local_schedule(&historical.id, old)
        .unwrap()
        .fires[0]
        .run_id
        .clone()
        .unwrap();
    assert_eq!(
        f.store.run_projection(&before).unwrap().state,
        Some(RunState::Queued)
    );
    let archive = f._dir.path().join("archive.sqlite");
    f.store.backup(&archive).unwrap();
    // The original owner really did admit this slot after the backup.
    let original = f
        .store
        .tick_local_schedule(&due_in_snapshot_gap.id, now)
        .unwrap()
        .fires[0]
        .run_id
        .clone()
        .unwrap();
    assert_ne!(original, before);
    let imported = f._dir.path().join("imported");
    Store::restore(&archive, &imported).unwrap();
    assert_eq!(
        f.store.run_projection(&before).unwrap().state,
        Some(RunState::Queued)
    );
    let mut restored = Store::open(&imported).unwrap();
    assert_eq!(
        restored.run_projection(&before).unwrap().state,
        Some(RunState::Cancelled)
    );
    assert!(restored.next_managed_workflow(None, 1).unwrap().is_none());
    assert_eq!(
        restored.schedule(&future.id).unwrap().revision,
        future.revision
    );
    assert_eq!(
        restored.schedule_fires(&historical.id, None, 10).unwrap()[0]
            .run_id
            .as_ref(),
        Some(&before)
    );
    assert!(
        restored
            .tick_local_schedule(&due_in_snapshot_gap.id, now)
            .unwrap()
            .fires
            .is_empty()
    );
    assert!(
        restored
            .schedule_fires(&due_in_snapshot_gap.id, None, 10)
            .unwrap()
            .is_empty()
    );
    let receipts = restored.restored_schedule_cursors(None, 10).unwrap();
    assert_eq!(receipts.len(), 3);
    for receipt in &receipts {
        let schedule = receipt["receipt"]["schedule_id"].as_str().unwrap();
        assert!(
            [
                historical.id.as_str(),
                future.id.as_str(),
                due_in_snapshot_gap.id.as_str()
            ]
            .contains(&schedule)
        );
        let bytes = restored
            .read_artifact(receipt["receipt_ref"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            receipt["receipt"]
        );
    }
    let future_run = restored
        .tick_local_schedule(&future.id, ahead)
        .unwrap()
        .fires[0]
        .run_id
        .clone()
        .unwrap();
    let selected = restored.next_managed_workflow(None, 1).unwrap().unwrap();
    assert_eq!(selected, future_run);
    drop(restored);
    let mut restarted = Store::open(&imported).unwrap();
    assert!(
        restarted
            .tick_local_schedule(&future.id, ahead)
            .unwrap()
            .fires
            .is_empty()
    );
    assert_eq!(
        restarted.next_managed_workflow(None, 1).unwrap(),
        Some(future_run)
    );
    restarted.verify_projections().unwrap();
}

#[test]
fn import_quarantines_claimed_workflow_effect_and_preserves_overlap() {
    use std::time::Duration;
    use tenon_protocol::{Event, RunState};
    let mut f = fixture();
    let now = Timestamp::now();
    let schedule = f
        .store
        .create_schedule(
            &f.definition,
            &f.store.owner_id().unwrap(),
            now - Duration::from_secs(150),
        )
        .unwrap();
    let run = f
        .store
        .tick_local_schedule(&schedule.id, now - Duration::from_secs(60))
        .unwrap()
        .fires
        .into_iter()
        .find_map(|f| f.run_id)
        .unwrap();
    let generation = Counter::default().next().unwrap();
    let effect: tenon_core::EffectId = format!("fx_{}", ulid::Ulid::new()).parse().unwrap();
    let mut records = vec![(
        "run.transition",
        json!({"from":"queued","to":"running","reason":"worker_claim"}),
    )];
    let seal = "c".repeat(64);
    for (from, to) in [
        (None, "prepared"),
        (Some("prepared"), "authorized"),
        (Some("authorized"), "intent_recorded"),
        (Some("intent_recorded"), "dispatching"),
    ] {
        records.push((
            "effect.transition",
            json!({"from":from,"to":to,"reason":"dispatch_fixture","seal":seal,"effect_id":effect}),
        ));
    }
    for (kind, data) in records {
        let p = f.store.run_projection(&run).unwrap();
        let event = Event {
            version: 1,
            run_id: run.clone(),
            seq: p.last_seq.next().unwrap(),
            generation,
            kind: kind.into(),
            at: now.to_string(),
            effect_id: (kind == "effect.transition").then(|| effect.clone()),
            caused_by: None,
            data: serde_json::from_value(data).unwrap(),
            projection_delta_ref: None,
        };
        f.store.append(&event, p.generation).unwrap();
    }
    let archive = f._dir.path().join("dispatch.sqlite");
    f.store.backup(&archive).unwrap();
    let imported = f._dir.path().join("imported");
    Store::restore(&archive, &imported).unwrap();
    let mut db = Store::open(&imported).unwrap();
    assert_eq!(
        db.run_projection(&run).unwrap().state,
        Some(RunState::BlockedUnknown)
    );
    assert!(db.next_managed_workflow(None, 1).unwrap().is_none());
    let events = db.events_after(&run, Counter::default(), 30).unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.kind == "effect.transition" && event.data["to"] == "unknown")
    );
    let next = db
        .tick_local_schedule(&schedule.id, now + Duration::from_secs(65))
        .unwrap();
    assert!(next.fires.iter().any(|f| f.status == FireStatus::Overlap));
    assert!(next.fires.iter().all(|f| f.run_id.is_none()));
    db.verify_projections().unwrap();
}
