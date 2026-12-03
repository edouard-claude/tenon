use serde_json::json;
use tenon_core::Counter;
use tenon_protocol::{Event, RunState};
use tenon_store::{Store, runs::*};

const REV: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const K1: &str = "019bf2b12865a5316ada0298a2bd7c32";
const K2: &str = "2842316c906f3daa76cf003ae31ee68a";
const K3: &str = "f70d53e0e491f95ec3016c25ba9fd4a7";
fn fixture() -> (tempfile::TempDir, Store, Authority, StartRun) {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    let mut db = Store::open(&dir.path().join("home")).unwrap();
    let auth = Authority::local(&db).unwrap();
    let ws = db.register_workspace(&workspace, "sample").unwrap();
    let query = StartSession {
        workspace_id: ws.id,
        title: Some("sample".into()),
    };
    let session = db.create_managed_session(&auth, query.clone(), K1).unwrap();
    assert_eq!(
        db.create_managed_session(&auth, query, K1).unwrap().id,
        session.id
    );
    assert!(
        db.list_chat_sessions(None, 10)
            .unwrap()
            .contains(&session.id)
    );
    let request = StartRun {
        session_id: session.id,
        agent: "sample".into(),
        input: "input".into(),
        contract_revision: None,
    };
    (dir, db, auth, request)
}
fn admission() -> Admission<'static> {
    Admission {
        config_revision: REV,
        agent_profile: br#"{"model":"mlx"}"#,
        model_profile: br#"{"kind":"mlx"}"#,
        max_queued: 1,
        max_input_bytes: 64,
    }
}
fn control<'a>(action: Control, view: &RunView, key: &'a str) -> ControlRequest<'a> {
    ControlRequest {
        action,
        expected: view.last_seq,
        key,
        config: Some(REV),
        queue_limit: 1,
    }
}
fn event(db: &Store, view: &RunView, to: RunState) -> Event {
    let p = db.run_projection(&view.id).unwrap();
    let claiming = p.state == Some(RunState::Queued) && to == RunState::Running;
    Event {
        version: 1,
        run_id: view.id.clone(),
        seq: p.last_seq.next().unwrap(),
        generation: if claiming {
            p.generation.next().unwrap()
        } else {
            p.generation
        },
        at: "2026-01-01T12:00:00Z".into(),
        kind: "run.transition".into(),
        data: serde_json::from_value(json!({"from":p.state,"to":to,"reason":"operator_test"}))
            .unwrap(),
        caused_by: None,
        effect_id: None,
        projection_delta_ref: None,
    }
}

#[test]
fn durable_bounded_admission_and_wire_paging() {
    let (dir, mut db, auth, req) = fixture();
    let first = db.admit_run(&auth, req.clone(), K1, admission()).unwrap();
    let page = db.list_runs(&auth, None, 100).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].id, first.id);
    assert!(db.list_runs(&auth, Some(&first.id), 1).unwrap().is_empty());
    assert!(db.list_runs(&auth, None, 102).is_err());
    let wire = serde_json::to_value(&first).unwrap();
    assert_eq!(
        wire,
        json!({"id":first.id,"state":"queued","session_id":req.session_id,"last_seq":"1","generation":"0"})
    );
    let mut next = req.clone();
    next.input = "another".into();
    assert!(matches!(
        db.admit_run(&auth, next.clone(), K1, admission()),
        Err(RunError::Conflict(_))
    ));
    assert!(matches!(
        db.admit_run(&auth, next.clone(), K2, admission()),
        Err(RunError::Capacity)
    ));
    let mut large = req.clone();
    large.input = "x".repeat(65);
    assert!(matches!(
        db.admit_run(&auth, large, K3, admission()),
        Err(RunError::TooLarge)
    ));
    drop(db);
    let mut db = Store::open(&dir.path().join("home")).unwrap();
    let first_page = db
        .run_page(&auth, &first.id, Counter::default(), 1)
        .unwrap();
    assert_eq!(first_page[0].data["pinned_revisions"]["config"], REV);
    assert_eq!(first_page.len(), 1);
    assert!(
        db.run_page(&auth, &first.id, first.last_seq, 10)
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        db.run_page(&auth, &first.id, first.last_seq.next().unwrap(), 1),
        Err(RunError::Conflict(_))
    ));
    let mut viewer = auth.clone();
    viewer.role = Role::Viewer;
    assert_eq!(
        db.run_view(&viewer, &first.id).unwrap().state,
        RunState::Queued
    );
    assert!(matches!(
        db.control_run(&viewer, &first.id, control(Control::Cancel, &first, K1)),
        Err(RunError::Denied)
    ));
    viewer.workspace = Some("ws_00000000000000000000000000".parse().unwrap());
    assert!(db.list_runs(&viewer, None, 1).unwrap().is_empty());
    assert!(matches!(
        db.run_view(&viewer, &first.id),
        Err(RunError::NotFound)
    ));
    let mut foreign = auth.clone();
    foreign.principal = "actor_00000000000000000000000000".parse().unwrap();
    assert!(matches!(
        db.run_page(&foreign, &first.id, Counter::default(), 1),
        Err(RunError::Denied)
    ));
    let cancelled = db
        .control_run(&auth, &first.id, control(Control::Cancel, &first, K1))
        .unwrap();
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert_eq!(cancelled.last_seq.get(), 3);
    assert_eq!(
        db.control_run(&auth, &first.id, control(Control::Cancel, &first, K1))
            .unwrap()
            .last_seq,
        cancelled.last_seq
    );
    assert!(matches!(
        db.control_run(&auth, &first.id, control(Control::Cancel, &first, K2)),
        Err(RunError::Conflict(_))
    ));
    assert_eq!(
        db.admit_run(&auth, req, K1, admission()).unwrap().id,
        first.id
    );
    assert_ne!(
        db.admit_run(&auth, next, K2, admission()).unwrap().id,
        first.id
    );
    db.verify_projections().unwrap();
}

#[test]
fn explicit_resume_rechecks_config_and_preserves_fence_and_cancellation() {
    let (dir, mut db, auth, req) = fixture();
    let initial = db.admit_run(&auth, req, K1, admission()).unwrap();
    db.append(&event(&db, &initial, RunState::Running), initial.generation)
        .unwrap();
    db.recover_now().unwrap();
    let lost = db.run_view(&auth, &initial.id).unwrap();
    assert_eq!(
        (lost.state, lost.generation.get()),
        (RunState::Interrupted, 1)
    );
    let wrong = ControlRequest {
        config: None,
        ..control(Control::Resume, &lost, K1)
    };
    assert!(matches!(
        db.control_run(&auth, &lost.id, wrong),
        Err(RunError::Denied)
    ));
    let resumed = db
        .control_run(&auth, &lost.id, control(Control::Resume, &lost, K1))
        .unwrap();
    assert_eq!(
        (resumed.state, resumed.generation.get()),
        (RunState::Queued, 1)
    );
    db.append(&event(&db, &resumed, RunState::Running), resumed.generation)
        .unwrap();
    let active = db.run_view(&auth, &initial.id).unwrap();
    db.append(
        &event(&db, &active, RunState::BlockedUnknown),
        active.generation,
    )
    .unwrap();
    let blocked = db.run_view(&auth, &initial.id).unwrap();
    assert!(matches!(
        db.control_run(&auth, &blocked.id, control(Control::Resume, &blocked, K2)),
        Err(RunError::Unknown)
    ));
    let latched = db
        .control_run(&auth, &blocked.id, control(Control::Cancel, &blocked, K1))
        .unwrap();
    assert_eq!(latched.state, RunState::BlockedUnknown);
    drop(db);
    let mut db = Store::open(&dir.path().join("home")).unwrap();
    assert!(db.run_projection(&blocked.id).unwrap().cancel_requested);
    let repeat = db
        .control_run(&auth, &blocked.id, control(Control::Cancel, &latched, K2))
        .unwrap();
    assert_eq!(repeat.last_seq, latched.last_seq);
    let reconciled = event(&db, &latched, RunState::Interrupted);
    db.resolve_quarantine(
        &reconciled,
        latched.generation,
        true,
        "verified runner stopped",
    )
    .unwrap();
    let settled = db.run_view(&auth, &initial.id).unwrap();
    let cancelled = db
        .control_run(&auth, &initial.id, control(Control::Resume, &settled, K3))
        .unwrap();
    assert_eq!(
        (cancelled.state, cancelled.generation.get()),
        (RunState::Cancelled, 2)
    );
    db.verify_projections().unwrap();
}
