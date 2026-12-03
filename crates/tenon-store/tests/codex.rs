use serde_json::{Value, json};
use std::sync::Mutex;
use tenon_codex::{Journal, RunnerStatus, ThreadKey, TurnKey};
use tenon_effects::{Effect, Idempotency, Operation, SealedEffect};
use tenon_store::{Store, codex::DelegationJournal, plugin_effects::Step};
fn setup() -> (tempfile::TempDir, Mutex<Store>, SealedEffect, ThreadKey) {
    let tmp = tempfile::tempdir().unwrap();
    let mut db = Store::open(&tmp.path().join("home")).unwrap();
    let root = tmp.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let ws = db.register_workspace(&root, "fixture").unwrap();
    let revision = db.put_artifact("application/json", b"{}").unwrap().digest;
    let input = db.put_artifact("text/plain", b"hello").unwrap().digest;
    let effect = Effect {
        version: 1,
        principal: db.owner_id().unwrap(),
        workspace_id: ws.id,
        workspace_revision: ws.revision,
        run_id: "run_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        effect_id: "fx_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        generation: "1".to_string().try_into().unwrap(),
        operation: Operation::DelegatedTurn {
            backend_profile: "review".into(),
            input_ref: input,
            thread_id: None,
        },
        adapter_id: "review".into(),
        adapter_revision: revision.clone(),
        policy_revision: revision,
        capabilities: vec!["delegated_turn".into()],
        expires_at: "2099-01-01T00:00:00Z".into(),
        idempotency: Idempotency::Opaque,
    };
    let seal = SealedEffect::prepare(&effect, 8192).unwrap();
    db.prepare_delegation(&seal).unwrap();
    let db = Mutex::new(db);
    assert!(DelegationJournal::new(&db, &seal).is_err());
    db.lock().unwrap().plugin_step(&seal, Step::Grant).unwrap();
    let key = ThreadKey {
        run: effect.run_id,
        effect: effect.effect_id,
        generation: effect.generation,
        process_instance: "instance-a".into(),
        thread: "thread-1".into(),
    };
    (tmp, db, seal, key)
}
#[test]
fn ack_and_receipt_require_the_original_process_and_exact_turn() {
    let (_tmp, db, seal, key) = setup();
    let mut journal = DelegationJournal::new(&db, &seal).unwrap();
    journal.record_thread(&key).unwrap();
    journal.claim(&key).unwrap();
    assert!(journal.claim(&key).is_err());
    let turn = TurnKey {
        owner: key.clone(),
        turn: "turn-1".into(),
    };
    let mut wrong = turn.clone();
    wrong.owner.process_instance = "instance-b".into();
    assert!(journal.acknowledge(&wrong).is_err());
    journal.acknowledge(&turn).unwrap();
    wrong = turn.clone();
    wrong.turn = "turn-2".into();
    assert!(journal.finish(&wrong, RunnerStatus::Completed).is_err());
    journal
        .finish_with_transcript(&turn, RunnerStatus::Completed, &json!({"m":"answer"}))
        .unwrap();
    let db = db.lock().unwrap();
    let mapping = db.delegation_mapping(seal.digest()).unwrap();
    let receipt: Value = serde_json::from_slice(
        &db.read_artifact(mapping["receipt_ref"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    let transcript: Value = serde_json::from_slice(
        &db.read_artifact(receipt["transcript_ref"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["turn"], "turn-1");
    assert_eq!(transcript, json!({"m":"answer"}));
    assert_eq!(receipt["runner_status"], "completed");
}
#[test]
fn restart_and_restore_close_preclaim_and_quarantine_postclaim_without_replay() {
    for claimed in [false, true] {
        let (tmp, db, seal, key) = setup();
        let mut j = DelegationJournal::new(&db, &seal).unwrap();
        j.record_thread(&key).unwrap();
        if claimed {
            j.claim(&key).unwrap();
        }
        let backup = tmp.path().join("snap");
        db.lock().unwrap().backup(&backup).unwrap();
        drop(db);
        let restored = tmp.path().join("restored");
        Store::restore(&backup, &restored).unwrap();
        for home in [tmp.path().join("home"), restored] {
            let mut db = Store::open(&home).unwrap();
            db.recover_now().unwrap();
            let mapping = db.delegation_mapping(seal.digest()).unwrap();
            assert_eq!(mapping["phase"], if claimed { "unknown" } else { "unsent" });
            assert_eq!(mapping["thread"], key.thread);
            assert!(mapping["receipt_ref"].is_string());
            assert!(DelegationJournal::new(&Mutex::new(db), &seal).is_err());
        }
    }
}

#[test]
fn thread_continuation_rechecks_authenticated_identity_and_the_sealed_parent() {
    let (_tmp, db, seal, first) = setup();
    let mut j = DelegationJournal::new(&db, &seal).unwrap();
    j.authenticated(Some("identity-a")).unwrap();
    j.record_thread(&first).unwrap();
    j.claim(&first).unwrap();
    let turn = TurnKey {
        owner: first.clone(),
        turn: "first".into(),
    };
    j.acknowledge(&turn).unwrap();
    j.finish(&turn, RunnerStatus::Completed).unwrap();

    let mut e = seal.effect().clone();
    e.run_id = "run_01ARZ3NDEKTSV4RRFFQ69G5FAW".parse().unwrap();
    e.effect_id = "fx_01ARZ3NDEKTSV4RRFFQ69G5FAW".parse().unwrap();
    if let Operation::DelegatedTurn { thread_id, .. } = &mut e.operation {
        *thread_id = Some(first.thread.clone());
    }
    let second = SealedEffect::prepare(&e, 8192).unwrap();
    db.lock().unwrap().prepare_delegation(&second).unwrap();
    db.lock()
        .unwrap()
        .plugin_step(&second, Step::Grant)
        .unwrap();
    let mut j = DelegationJournal::new(&db, &second).unwrap();
    let new = ThreadKey {
        run: e.run_id.clone(),
        effect: e.effect_id.clone(),
        generation: e.generation,
        thread: first.thread.clone(),
        process_instance: "next-process".into(),
    };
    assert!(j.record_thread(&new).is_err());
    j.authenticated(Some("identity-b")).unwrap();
    assert!(
        j.authorize_resume(&new.run, new.generation, &new.thread)
            .is_err()
    );
    assert!(j.record_thread(&new).is_err());
    j.authenticated(Some("identity-a")).unwrap();
    j.authorize_resume(&new.run, new.generation, &new.thread)
        .unwrap();
    j.record_thread(&new).unwrap();
    j.claim(&new).unwrap();
    assert!(j.claim(&new).is_err());
}
