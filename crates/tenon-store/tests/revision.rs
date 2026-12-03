use rusqlite::Connection;
use serde_json::{Value, json};
use tenon_core::Counter;
use tenon_protocol::Event;
use tenon_store::{Error, Store};

fn counter(n: u64) -> Counter {
    n.to_string().try_into().unwrap()
}

fn event(seq: u64, generation: u64, kind: &str, data: Value) -> Event {
    serde_json::from_value(json!({"version":1,"run_id":"run_00000000000000000000000000","seq":seq.to_string(),"generation":generation.to_string(),"at":"2026-12-03T00:00:00Z","kind":kind,"data":data})).unwrap()
}

fn transition(seq: u64, generation: u64, from: &str, to: &str) -> Event {
    let mut data = json!({"from":from,"to":to,"reason":"test"});
    if from.is_empty() {
        data["from"] = Value::Null;
        data["pinned_revisions"] = json!({"profile":"0".repeat(64)});
    }
    event(seq, generation, "run.transition", data)
}

#[test]
fn claim_fences_each_runner_before_and_after_replacement() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    assert!(matches!(Store::open(home.path()), Err(Error::Busy)));
    for (seq, generation, from, to, expected) in [
        (1, 0, "", "queued", 0),
        (2, 1, "queued", "running", 0),
        (3, 1, "running", "interrupted", 1),
    ] {
        store
            .append(&transition(seq, generation, from, to), counter(expected))
            .unwrap();
    }
    let callback = transition(4, 1, "interrupted", "queued");
    assert!(matches!(
        store.append_runner(&callback, counter(1)),
        Err(Error::Stale)
    ));
    store.append(&callback, counter(1)).unwrap();
    let claim = transition(5, 2, "queued", "running");
    store.append(&claim, counter(1)).unwrap();
    assert!(matches!(
        store.append_runner(&transition(6, 1, "running", "succeeded"), counter(1)),
        Err(Error::Stale)
    ));
    assert!(matches!(
        store.append(&claim, counter(1)),
        Err(Error::Stale)
    ));
    store.verify_projections().unwrap();
}

#[test]
fn cancellation_in_quarantine_survives_restart() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    for (seq, g, from, to, expected) in [
        (1, 0, "", "queued", 0),
        (2, 1, "queued", "running", 0),
        (3, 1, "running", "awaiting_approval", 1),
        (4, 1, "awaiting_approval", "blocked_unknown", 1),
    ] {
        store
            .append(&transition(seq, g, from, to), counter(expected))
            .unwrap();
    }
    let mut cancel = transition(5, 1, "blocked_unknown", "blocked_unknown");
    cancel
        .data
        .insert("reason".into(), json!("cancel_requested"));
    store.append(&cancel, counter(1)).unwrap();
    store.append(&cancel, counter(1)).unwrap();
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    let state = store.run_projection(&cancel.run_id).unwrap();
    assert!(state.cancel_requested && !state.attempt_active);
    assert_eq!(state.last_seq, counter(5));
    let resolved = transition(6, 1, "blocked_unknown", "interrupted");
    assert!(store.append_runner(&resolved, counter(1)).is_err());
    assert!(store.append(&resolved, counter(1)).is_err());
    assert!(
        store
            .resolve_quarantine(&resolved, counter(1), false, "receipt")
            .is_err()
    );
    store
        .resolve_quarantine(&resolved, counter(1), true, "receipt")
        .unwrap();
    assert!(
        store
            .append(&transition(7, 1, "interrupted", "queued"), counter(1))
            .is_err()
    );
    store
        .append(&transition(7, 1, "interrupted", "cancelling"), counter(1))
        .unwrap();
    store
        .append(&transition(8, 1, "cancelling", "cancelled"), counter(1))
        .unwrap();
    store.verify_projections().unwrap();
}

#[test]
fn migrate_old_generations_and_detect_missing_delta() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("tenon.sqlite");
    std::fs::write(&path, include_bytes!("fixtures/pre-r2.sqlite")).unwrap();
    let store = Store::open(home.path()).unwrap();
    let id = transition(1, 0, "", "queued").run_id;
    let records = store.events_after(&id, counter(0), 20).unwrap();
    assert_eq!(
        records
            .iter()
            .map(|e| e.generation.get())
            .collect::<Vec<_>>(),
        [0, 1, 1, 1, 2]
    );
    store.verify_projections().unwrap();
    drop(store);
    let store = Store::open(home.path()).unwrap();
    store.verify_projections().unwrap();
    let hash = records[0].projection_delta_ref.as_deref().unwrap();
    let db = Connection::open(path).unwrap();
    db.execute("DELETE FROM deltas WHERE digest=?1", [hash])
        .unwrap();
    assert!(matches!(store.verify_projections(),Err(Error::Delta(missing)) if missing==hash));
}

#[test]
fn every_journal_kind_replays_after_restart_and_rejects_malformed_payloads() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    store
        .append(&transition(1, 0, "", "queued"), counter(0))
        .unwrap();
    store
        .append(&transition(2, 1, "queued", "running"), counter(0))
        .unwrap();
    let revision = "0".repeat(64);
    let id = "fx_00000000000000000000000000";
    let records = [
        (
            "attempt.transition",
            json!({"from":"created","to":"active","adapter_revision":revision,"reason":"claim"}),
        ),
        (
            "node.transition",
            json!({"from":null,"to":"pending","reason":"admitted","workflow_revision":revision,"node_id":"review","ordinal":"0"}),
        ),
        (
            "effect.transition",
            json!({"from":null,"to":"prepared","reason":"plan","effect_id":id,"seal":revision}),
        ),
        (
            "approval.decision",
            json!({"effect_id":id,"approval_id":"ap_00000000000000000000000000","seal":revision,"decision":"grant","principal":"actor_00000000000000000000000000","expires_at":"2026-12-04T00:00:00Z"}),
        ),
        (
            "workspace.checkpoint",
            json!({"workspace_id":"ws_00000000000000000000000000","revision":revision,"checkpoint":revision}),
        ),
        (
            "verification.result",
            json!({"contract_revision":revision,"verifier_revision":revision,"candidate_ref":revision,"correction_ordinal":"0","criteria":[{"criterion_id":"review","status":"pass","evidence_refs":[revision]}]}),
        ),
        (
            "message.finalized",
            json!({"session_id":"ses_00000000000000000000000000","message_id":"msg_00000000000000000000000000","role":"assistant","content_ref":revision}),
        ),
    ];
    for (i, (kind, data)) in records.into_iter().enumerate() {
        let seq = i as u64 + 3;
        let mut invalid = data.clone();
        invalid
            .as_object_mut()
            .unwrap()
            .insert("unexpected".into(), json!(true));
        assert!(
            store
                .append(&event(seq, 1, kind, invalid), counter(1))
                .is_err()
        );
        store
            .append(&event(seq, 1, kind, data), counter(1))
            .unwrap();
    }
    drop(store);
    let store = Store::open(home.path()).unwrap();
    store.verify_projections().unwrap();
    let records = store
        .events_after(&transition(1, 0, "", "queued").run_id, counter(0), 20)
        .unwrap();
    assert_eq!(records.len(), 9);
    assert!(
        records
            .iter()
            .all(|record| record.projection_delta_ref.as_ref().unwrap().len() == 64)
    );
    let db = Connection::open(home.path().join("tenon.sqlite")).unwrap();
    db.execute("DELETE FROM views WHERE collection='message'", [])
        .unwrap();
    assert!(matches!(
        store.verify_projections(),
        Err(Error::ProjectionMismatch(_))
    ));
}

#[test]
fn opaque_dispatch_stays_quarantined_until_its_receipt_is_resolved() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    store
        .append(&transition(1, 0, "", "queued"), counter(0))
        .unwrap();
    store
        .append(&transition(2, 1, "queued", "running"), counter(0))
        .unwrap();
    let effect = |seq, from: Option<&str>, to: &str| {
        event(
            seq,
            1,
            "effect.transition",
            json!({
                "from":from, "to":to, "reason":"fixture", "effect_id":"fx_00000000000000000000000000",
                "seal":"0".repeat(64)
            }),
        )
    };
    for (i, (from, to)) in [
        (None, "prepared"),
        (Some("prepared"), "authorized"),
        (Some("authorized"), "intent_recorded"),
        (Some("intent_recorded"), "dispatching"),
        (Some("dispatching"), "unknown"),
    ]
    .into_iter()
    .enumerate()
    {
        store
            .append(&effect(3 + i as u64, from, to), counter(1))
            .unwrap();
    }
    store
        .append(&transition(8, 1, "running", "blocked_unknown"), counter(1))
        .unwrap();
    let mut cancel = transition(9, 1, "blocked_unknown", "blocked_unknown");
    cancel
        .data
        .insert("reason".into(), json!("cancel_requested"));
    store.append(&cancel, counter(1)).unwrap();
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    assert!(
        store
            .append(
                &effect(10, Some("intent_recorded"), "dispatching"),
                counter(1)
            )
            .is_err()
    );
    assert!(
        store
            .resolve_quarantine(
                &transition(10, 1, "blocked_unknown", "interrupted"),
                counter(1),
                true,
                "runner exited"
            )
            .is_err()
    );
    let mut receipt = effect(10, Some("unknown"), "succeeded");
    receipt
        .data
        .insert("receipt_ref".into(), json!("1".repeat(64)));
    store.append(&receipt, counter(1)).unwrap();
    store
        .resolve_quarantine(
            &transition(11, 1, "blocked_unknown", "interrupted"),
            counter(1),
            true,
            "audited receipt",
        )
        .unwrap();
    let events = store.events_after(&cancel.run_id, counter(0), 20).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(
                |record| record.kind == "effect.transition" && record.data["to"] == "dispatching"
            )
            .count(),
        1
    );
    store.verify_projections().unwrap();
}

#[test]
fn rejects_changed_seals_skipped_claims_and_premature_success() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    store
        .append(&transition(1, 0, "", "queued"), counter(0))
        .unwrap();
    store
        .append(&transition(2, 1, "queued", "running"), counter(0))
        .unwrap();
    let effect = |seq, from: Option<&str>, to: &str, seal: char| {
        event(
            seq,
            1,
            "effect.transition",
            json!({
        "from":from,"to":to,"effect_id":"fx_00000000000000000000000000",
        "seal":seal.to_string().repeat(64),"reason":"test"}),
        )
    };
    store
        .append(&effect(3, None, "prepared", 'a'), counter(1))
        .unwrap();
    assert!(
        store
            .append(&effect(4, Some("prepared"), "authorized", 'b'), counter(1))
            .is_err()
    );
    assert!(
        store
            .append(&effect(4, Some("prepared"), "dispatching", 'a'), counter(1))
            .is_err()
    );
    assert!(
        store
            .append(
                &effect(4, Some("intent_recorded"), "dispatching", 'a'),
                counter(1)
            )
            .is_err()
    );
    assert!(matches!(
        store.append(&transition(4, 1, "running", "succeeded"), counter(1)),
        Err(Error::UnsettledEffects)
    ));
    store
        .append(&effect(4, Some("prepared"), "unsent", 'a'), counter(1))
        .unwrap();
    store
        .append(&transition(5, 1, "running", "succeeded"), counter(1))
        .unwrap();
    store.verify_projections().unwrap();
}
