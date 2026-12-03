use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Command, Stdio},
};
use tenon_core::{Counter, RunId};
use tenon_protocol::{Event, RunState};
use tenon_store::{Error, Store};

const RUN: &str = "run_00000000000000000000000000";
const AT: &str = "2026-12-03T00:00:00Z";

fn append(store: &mut Store, kind: &str, data: Value, claim: bool) {
    let id: RunId = RUN.parse().unwrap();
    let state = store.run_projection(&id).unwrap();
    let event: Event = serde_json::from_value(json!({
        "version":1,"run_id":RUN,"kind":kind,"at":AT,"seq":state.last_seq.next().unwrap(),
        "generation":if claim {state.generation.next().unwrap()} else {state.generation},"data":data,
    })).unwrap();
    store.append(&event, state.generation).unwrap();
}

fn seed_running(store: &mut Store) {
    append(
        store,
        "run.transition",
        json!({"from":null,"to":"queued","reason":"admitted","pinned_revisions":{"profile":"0".repeat(64)}}),
        false,
    );
    append(
        store,
        "run.transition",
        json!({"from":"queued","to":"running","reason":"claim"}),
        true,
    );
}

fn effect(store: &mut Store, n: u8, from: Option<&str>, to: &str) {
    append(
        store,
        "effect.transition",
        json!({"from":from,"to":to,"reason":"fixture","seal":"0".repeat(64),"effect_id":format!("fx_{n:026}")}),
        false,
    );
}

// Invoked in an isolated test process so the OS drops the lock on process death.
#[test]
fn crash_writer() {
    let Some(home) = std::env::var_os("TENON_TEST_CRASH_HOME") else {
        return;
    };
    let mut store = Store::open(Path::new(&home)).unwrap();
    seed_running(&mut store);
    for n in [1, 2] {
        effect(&mut store, n, None, "prepared");
        effect(&mut store, n, Some("prepared"), "authorized");
        effect(&mut store, n, Some("authorized"), "intent_recorded");
    }
    effect(&mut store, 2, Some("intent_recorded"), "dispatching");
    println!("TENON_TEST_READY");
    std::io::stdout().flush().unwrap();
    std::io::stdin().read_exact(&mut [0; 1]).unwrap();
}

#[test]
fn process_death_closes_preclaim_and_quarantines_postclaim_atomically() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_writer", "--nocapture"])
        .env("TENON_TEST_CRASH_HOME", home.path())
        .stdout(Stdio::piped())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(
        lines
            .map_while(Result::ok)
            .any(|line| line.contains("TENON_TEST_READY"))
    );
    child.kill().unwrap();
    child.wait().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id: RunId = RUN.parse().unwrap();
    let before = store.run_projection(&id).unwrap();
    assert!(before.attempt_active);

    // A journal failure on the final run transition must also roll back the two effect events.
    let db = rusqlite::Connection::open(home.path().join("tenon.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER simulate_full BEFORE INSERT ON events WHEN json_extract(NEW.envelope,'$.kind')='run.transition' BEGIN SELECT RAISE(ABORT,'fixture disk full'); END;").unwrap();
    assert!(store.recover(AT).is_err());
    assert_eq!(store.run_projection(&id).unwrap(), before);
    db.execute_batch("DROP TRIGGER simulate_full").unwrap();
    let report = store.recover(AT).unwrap();
    assert_eq!(
        (
            report.unsent_effects,
            report.unknown_effects,
            report.quarantined
        ),
        (1, 1, 1)
    );
    let events = store.events_after(&id, before.last_seq, 10).unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].data["to"], "unsent");
    assert_eq!(events[1].data["to"], "unknown");
    assert_eq!(events[2].data["to"], "blocked_unknown");
    let state = store.run_projection(&id).unwrap();
    assert!(!state.attempt_active);
    assert!(matches!(
        store.append_runner(&events[1], before.generation),
        Err(Error::Stale)
    ));
    drop(store);
    let mut reopened = Store::open(home.path()).unwrap();
    let repeated = reopened.recover(AT).unwrap();
    assert_eq!(
        (
            repeated.unsent_effects,
            repeated.unknown_effects,
            repeated.quarantined
        ),
        (0, 0, 1)
    );
    assert_eq!(reopened.run_projection(&id).unwrap(), state);
}

#[test]
fn pending_approval_stops_unsent_and_interrupts_run() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    seed_running(&mut store);
    effect(&mut store, 1, None, "prepared");
    effect(&mut store, 1, Some("prepared"), "awaiting_approval");
    append(
        &mut store,
        "run.transition",
        json!({"from":"running","to":"awaiting_approval","reason":"gate"}),
        false,
    );
    drop(store);
    let mut reopened = Store::open(home.path()).unwrap();
    let report = reopened.recover(AT).unwrap();
    assert_eq!(
        (
            report.unsent_effects,
            report.interrupted,
            report.quarantined
        ),
        (1, 1, 0)
    );
    let state = reopened.run_projection(&RUN.parse().unwrap()).unwrap();
    assert_eq!(state.state, Some(RunState::Interrupted));
    assert_eq!(state.generation, Counter::default().next().unwrap());
    assert_eq!(reopened.recover(AT).unwrap().interrupted, 0);
}

#[test]
fn externally_bound_attempt_requires_reconciliation() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    seed_running(&mut store);
    append(
        &mut store,
        "attempt.transition",
        json!({"from":"created","to":"active","adapter_revision":"0".repeat(64),"reason":"external_ack","runner_ref":"external-runner"}),
        false,
    );
    drop(store);
    let mut reopened = Store::open(home.path()).unwrap();
    let report = reopened.recover(AT).unwrap();
    assert_eq!((report.unknown_effects, report.quarantined), (0, 1));
    assert_eq!(
        reopened
            .run_projection(&RUN.parse().unwrap())
            .unwrap()
            .state,
        Some(RunState::BlockedUnknown)
    );
}

// The external ledger lives outside SQLite. Its bytes model acceptance by an
// opaque adapter and remain observable even when Tenon never saw a receipt.
#[test]
fn opaque_adapter_loss_matrix_preserves_acceptance_and_never_redispatches() {
    const POINT: &str = "TENON_TEST_OPAQUE_LOSS";
    const DOMAIN: &str = "TENON_TEST_OPAQUE_DIRECTORY";
    const FX: &str = "fx_00000000000000000000000001";
    if let Ok(point) = std::env::var(POINT) {
        let root = std::path::PathBuf::from(std::env::var_os(DOMAIN).unwrap());
        let mut store = Store::open(&root.join("home")).unwrap();
        let stop = |boundary| {
            if point == boundary {
                std::process::exit(84)
            }
        };
        seed_running(&mut store);
        effect(&mut store, 1, None, "prepared");
        effect(&mut store, 1, Some("prepared"), "authorized");
        stop("before_intent");
        effect(&mut store, 1, Some("authorized"), "intent_recorded");
        stop("before_claim");
        effect(&mut store, 1, Some("intent_recorded"), "dispatching");
        stop("before_bytes");
        let mut peer = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(root.join("ledger"))
            .unwrap();
        peer.write_all(FX.as_bytes()).unwrap();
        peer.sync_all().unwrap();
        stop("accepted");
        let receipt = store
            .put_artifact(
                "application/json",
                &serde_json::to_vec(&json!({"effect_id":FX,"result":"accepted"})).unwrap(),
            )
            .unwrap();
        stop("receipt_blob");
        append(
            &mut store,
            "effect.transition",
            json!({"from":"dispatching","to":"succeeded","reason":"fixture_receipt","seal":"0".repeat(64),"effect_id":FX,"receipt_ref":receipt.digest}),
            false,
        );
        stop("committed");
        panic!("unknown loss boundary");
    }
    for (point, accepted, disposition) in [
        ("before_intent", false, "unsent"),
        ("before_claim", false, "unsent"),
        ("before_bytes", false, "unknown"),
        ("accepted", true, "unknown"),
        ("receipt_blob", true, "unknown"),
        ("committed", true, "succeeded"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "opaque_adapter_loss_matrix_preserves_acceptance_and_never_redispatches",
            ])
            .env(POINT, point)
            .env(DOMAIN, dir.path())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(84), "{point}");
        let id = RUN.parse().unwrap();
        let mut last = None;
        for _ in 0..2 {
            let mut db = Store::open(&dir.path().join("home")).unwrap();
            db.recover(AT).unwrap();
            db.verify_projections().unwrap();
            let history = db.events_after(&id, Counter::default(), 32).unwrap();
            let events = history
                .iter()
                .filter(|e| e.kind == "effect.transition")
                .collect::<Vec<_>>();
            let final_effect = events.last().unwrap();
            assert_eq!(final_effect.data["to"], disposition, "{point}");
            assert_eq!(final_effect.data["effect_id"], FX);
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e.data["to"] == "dispatching")
                    .count(),
                usize::from(disposition != "unsent")
            );
            if disposition == "succeeded" {
                let bytes = db
                    .read_artifact(final_effect.data["receipt_ref"].as_str().unwrap())
                    .unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&bytes).unwrap()["effect_id"],
                    FX
                );
            }
            let view = db.run_projection(&id).unwrap();
            assert_eq!(
                view.state,
                Some(if disposition == "unknown" {
                    RunState::BlockedUnknown
                } else {
                    RunState::Interrupted
                }),
                "{point}"
            );
            if let Some(previous) = last {
                assert_eq!(previous, view.last_seq);
            }
            last = Some(view.last_seq);
            let ledger = dir.path().join("ledger");
            assert_eq!(ledger.exists(), accepted, "{point}");
            if accepted {
                assert_eq!(std::fs::read_to_string(ledger).unwrap(), FX);
            }
        }
    }
}
