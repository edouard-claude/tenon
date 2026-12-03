use super::*;
use crate::runs::{RunService, StartRun, StartSession, request_key};
use tenon_core::Counter;
use tenon_store::adjudication::{Adjudication, Disposition, Evidence};

#[test]
fn retained_worker_callback_is_fenced_before_resume_and_after_the_next_claim() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let cfg_path = root.path().join("profiles.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"version=1
[models.local]
kind="mlx"
model="test"
endpoint="http://{}/v1"
[agents.writer]
model="local"
instructions="Test."
[agents.writer.limits]
max_tokens=1024
max_turns=1
wall_seconds=30
"#,
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let cfg = ConfigRevision::load(&cfg_path).unwrap();
    let mut db = Store::open(&root.path().join("home")).unwrap();
    let ws = db.register_workspace(&project, "fence").unwrap().id;
    let owner = Authority::local(&db).unwrap();
    let mut service = RunService::new(&mut db, &owner, Some(&cfg));
    let session = service
        .start_session(
            StartSession {
                workspace_id: ws,
                title: None,
            },
            &request_key(),
        )
        .unwrap();
    let start = service
        .start_run(
            StartRun {
                session_id: session.id,
                agent: "writer".into(),
                input: "hello".into(),
                contract_revision: None,
            },
            &request_key(),
        )
        .unwrap();
    assert_eq!(start.generation.get(), 0);
    let Work::Dispatch(mut old) = claim(&mut db, &cfg_path, Some(&start.id)).unwrap() else {
        panic!("expected initial claim")
    };
    let (_, first) = old.fence();
    assert_eq!(first.get(), 1);
    let hub = LiveText::default();
    let old_output = hub
        .begin(&start.id, first, old.assistant_message())
        .unwrap();
    db.recover_now().unwrap();
    let lost = db.run_view(&owner, &start.id).unwrap();
    assert_eq!(lost.state, RunState::BlockedUnknown);
    old_output.push("late before resume");
    assert!(hub.visible(&lost).is_none());
    let early = old.uncertain("delayed old callback");
    assert!(matches!(
        old.settle(&mut db, Err(early)),
        Err(ChatError::Store(tenon_store::Error::Stale))
    ));
    assert_eq!(
        db.run_projection(&start.id).unwrap().last_seq,
        lost.last_seq
    );
    let events = db.events_after(&start.id, Counter::default(), 64).unwrap();
    let claim_event = events
        .iter()
        .find(|e| e.kind == "effect.transition" && e.data["to"] == "dispatching")
        .unwrap();
    let evidence = Evidence {
        observation: "The instrumented provider received no request.".into(),
        quiescence: "The retained worker owns an unpolled provider future. No task was spawned."
            .into(),
        risk_attribution: "Local fixture operator observed the isolated peer.".into(),
    };
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let mut resolution = Adjudication {
        expected_seq: lost.last_seq,
        effect_id: claim_event.effect_id.clone().unwrap(),
        seal: claim_event.data["seal"].as_str().unwrap().into(),
        disposition: Disposition::Unsent,
        evidence_ref: evidence.digest().unwrap(),
        evidence: Some(evidence),
    };
    let resolved = db
        .adjudicate(&owner, &start.id, &resolution, &request_key())
        .unwrap();
    let queued = RunService::new(&mut db, &owner, Some(&cfg))
        .resume(&start.id, resolved.last_seq, &request_key())
        .unwrap();
    assert_eq!((queued.generation, queued.state), (first, RunState::Queued));
    let Work::Dispatch(mut new) = claim(&mut db, &cfg_path, Some(&start.id)).unwrap() else {
        panic!("expected fresh claim")
    };
    let (_, second) = new.fence();
    assert_eq!(second.get(), 2);
    let active = hub
        .begin(&start.id, second, new.assistant_message())
        .unwrap();
    active.push("current");
    old_output.push("late after generation two");
    assert!(
        hub.begin(&start.id, first, old.assistant_message())
            .is_none()
    );
    let now = db.run_view(&owner, &start.id).unwrap();
    assert_eq!(hub.visible(&now).unwrap().text, "current");
    let late = old.uncertain("delayed old callback");
    assert!(matches!(
        old.settle(&mut db, Err(late)),
        Err(ChatError::Store(tenon_store::Error::Stale))
    ));
    assert_eq!(db.run_projection(&start.id).unwrap().last_seq, now.last_seq);
    let stopping = RunService::new(&mut db, &owner, Some(&cfg))
        .cancel(&start.id, now.last_seq, &request_key())
        .unwrap();
    assert_eq!(
        (stopping.state, stopping.generation),
        (RunState::Cancelling, second)
    );
    old_output.push("late after cancellation");
    drop(old_output);
    active.push("generation two completion racing cancellation");
    assert!(hub.visible(&stopping).is_none());
    let late = old.uncertain("late settlement after cancellation");
    assert!(matches!(
        old.settle(&mut db, Err(late)),
        Err(ChatError::Store(tenon_store::Error::Stale))
    ));
    assert_eq!(
        db.run_projection(&start.id).unwrap().last_seq,
        stopping.last_seq
    );
    let interrupted = new.uncertain("worker observed cancellation after durable claim");
    assert!(matches!(
        new.settle(&mut db, Err(interrupted)),
        Err(ChatError::Provider { code: 5, .. })
    ));
    let blocked = db.run_projection(&start.id).unwrap();
    assert!(blocked.cancel_requested);
    assert_eq!(blocked.state, Some(RunState::BlockedUnknown));
    let events = db.events_after(&start.id, Counter::default(), 128).unwrap();
    let last_claim = events
        .iter()
        .find(|e| {
            e.generation == second && e.kind == "effect.transition" && e.data["to"] == "dispatching"
        })
        .unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    resolution.effect_id = last_claim.effect_id.clone().unwrap();
    resolution.seal = last_claim.data["seal"].as_str().unwrap().into();
    resolution.expected_seq = blocked.last_seq;
    let resolved = db
        .adjudicate(&owner, &start.id, &resolution, &request_key())
        .unwrap();
    let mut service = RunService::new(&mut db, &owner, Some(&cfg));
    let cancelled = service
        .resume(&start.id, resolved.last_seq, &request_key())
        .unwrap();
    assert_eq!(
        (cancelled.state, cancelled.generation),
        (RunState::Cancelled, second)
    );
    assert!(
        service
            .resume(&start.id, cancelled.last_seq, &request_key())
            .is_err()
    );
    assert!(matches!(
        claim(&mut db, &cfg_path, Some(&start.id)).unwrap(),
        Work::Idle
    ));
    let late = new.uncertain("late settlement after terminal cancellation");
    assert!(matches!(
        new.settle(&mut db, Err(late)),
        Err(ChatError::Store(tenon_store::Error::Stale))
    ));
    assert_eq!(
        db.run_projection(&start.id).unwrap().last_seq,
        cancelled.last_seq
    );
    db.verify_projections().unwrap();
}
