use super::*;
use crate::runs::{Admission, StartSession};
use tenon_core::Counter;
use tenon_effects::Effect;

const CONFIG: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
fn setup(root: &std::path::Path) -> (Store, Authority, SealedEffect) {
    let mut db = Store::open(&root.join("home")).unwrap();
    let owner = Authority::local(&db).unwrap();
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let ws = db.register_workspace(&project, "fixture").unwrap();
    let session = db
        .create_managed_session(
            &owner,
            StartSession {
                workspace_id: ws.id.clone(),
                title: None,
            },
            "session-key-01234567890123456789",
        )
        .unwrap();
    let effect_id: tenon_core::EffectId = format!("fx_{}", ulid::Ulid::new()).parse().unwrap();
    let input=json!({"session_id":session.id,"agent":"sample","input":"hello","idempotency_key":format!("tenon-keyed-{}",effect_id.as_str())}).as_object().unwrap().clone();
    let e = Effect {
        version: 1,
        principal: owner.principal.clone(),
        workspace_id: ws.id,
        workspace_revision: ws.revision,
        run_id: format!("run_{}", ulid::Ulid::new()).parse().unwrap(),
        effect_id,
        generation: Counter::default().next().unwrap(),
        operation: Operation::Mcp {
            connection_id: ADAPTER.into(),
            tool_name: TOOL.into(),
            descriptor_digest: revision(),
            input,
        },
        adapter_id: ADAPTER.into(),
        adapter_revision: revision(),
        policy_revision: CONFIG.into(),
        capabilities: vec!["mcp_invoke".into()],
        expires_at: "2099-01-01T00:00:00.000Z".into(),
        idempotency: Idempotency::IdempotentKey,
    };
    let seal = SealedEffect::prepare(&e, crate::mcp::MAX_SEAL_BYTES).unwrap();
    db.prepare_keyed(&seal).unwrap();
    db.plugin_step(&seal, Step::Grant).unwrap();
    (db, owner, seal)
}
fn admit(db: &mut Store, owner: &Authority, seal: &SealedEffect) -> RunView {
    let (key, body) = request(seal).unwrap();
    db.admit_run(
        owner,
        body,
        &key,
        Admission {
            config_revision: CONFIG,
            agent_profile: b"{}",
            model_profile: b"{}",
            max_queued: 10,
            max_input_bytes: 4096,
        },
    )
    .unwrap()
}
fn target_count(db: &Store) -> u32 {
    db.connection
        .query_row("SELECT count(*) FROM run_requests", [], |r| r.get(0))
        .unwrap()
}
#[test]
fn process_loss_before_intent_after_intent_after_claim_after_acceptance_and_after_projection() {
    const POINT: &str = "TENON_TEST_KEYED_CRASH_POINT";
    const ROOT: &str = "TENON_TEST_KEYED_CRASH_ROOT";
    if let Ok(point) = std::env::var(POINT) {
        let root = std::path::PathBuf::from(std::env::var_os(ROOT).unwrap());
        let (mut db, owner, seal) = setup(&root);
        std::fs::write(root.join("seal"), seal.digest()).unwrap();
        if point == "before_intent" {
            std::process::exit(71);
        }
        if point == "after_intent" {
            db.connection
                .update_hook(Some(
                    |_: rusqlite::hooks::Action, _: &str, t: &str, _: i64| {
                        if t == "events" {
                            std::process::exit(71);
                        }
                    },
                ))
                .unwrap();
        }
        db.plugin_step(&seal, Step::Claim).unwrap();
        if point == "after_claim" {
            std::process::exit(71);
        }
        admit(&mut db, &owner, &seal);
        if point == "after_acceptance" {
            std::process::exit(71);
        }
        if point == "receipt_before_projection_commit" {
            db.connection
                .commit_hook(Some(|| -> bool { std::process::exit(71) }))
                .unwrap();
        }
        db.settle_keyed(&owner, &seal, CONFIG, None).unwrap();
        assert_eq!(point, "after_projection");
        std::process::exit(71);
    }
    for point in [
        "before_intent",
        "after_intent",
        "after_claim",
        "after_acceptance",
        "receipt_before_projection_commit",
        "after_projection",
    ] {
        let root = tempfile::tempdir().unwrap();
        let status=std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact","keyed::tests::process_loss_before_intent_after_intent_after_claim_after_acceptance_and_after_projection"])
            .env(POINT,point).env(ROOT,root.path()).status().unwrap();
        assert_eq!(status.code(), Some(71), "{point}");
        let mut db = Store::open(&root.path().join("home")).unwrap();
        let digest = std::fs::read_to_string(root.path().join("seal")).unwrap();
        let seal = SealedEffect::verify_json(
            &db.read_artifact(&digest).unwrap(),
            &digest,
            crate::mcp::MAX_SEAL_BYTES,
        )
        .unwrap();
        let owner = Authority::local(&db).unwrap();
        db.recover_now().unwrap();
        let state = db.sealed_effect_state(&seal).unwrap();
        match point {
            "before_intent" | "after_intent" => {
                assert_eq!(state["to"], "unsent");
                assert_eq!(target_count(&db), 0);
            }
            "after_claim" => {
                assert_eq!(state["to"], "unknown");
                assert!(matches!(
                    db.settle_keyed(&owner, &seal, CONFIG, None),
                    Err(RunError::Unknown)
                ));
                assert_eq!(target_count(&db), 0);
            }
            _ => {
                assert_eq!(
                    state["to"],
                    if point == "after_projection" {
                        "succeeded"
                    } else {
                        "unknown"
                    }
                );
                let receipt = db.settle_keyed(&owner, &seal, CONFIG, None).unwrap();
                let seq = db.run_projection(&seal.effect().run_id).unwrap().last_seq;
                let duplicate = db
                    .settle_keyed(&owner, &seal, CONFIG, receipt["receipt_ref"].as_str())
                    .unwrap();
                assert_eq!(receipt, duplicate);
                assert_eq!(
                    db.run_projection(&seal.effect().run_id).unwrap().last_seq,
                    seq
                );
                assert_eq!(target_count(&db), 1);
            }
        }
        db.verify_projections().unwrap();
    }
}
#[test]
fn exact_probe_at_23_hours_expiry_and_mismatch_retain_quarantine() {
    for scenario in ["23h", "expired", "mismatch", "cache_conflict"] {
        let root = tempfile::tempdir().unwrap();
        let (mut db, auth, seal) = setup(root.path());
        db.plugin_step(&seal, Step::Claim).unwrap();
        let admission = admit(&mut db, &auth, &seal);
        let duplicate = admit(&mut db, &auth, &seal);
        assert_eq!(
            serde_json::to_value(&admission).unwrap(),
            serde_json::to_value(duplicate).unwrap()
        );
        db.recover_now().unwrap();
        let expires: i64 = db
            .connection
            .query_row(
                "SELECT expires_at FROM idempotency WHERE operation=?1",
                [DESTINATION],
                |r| r.get(0),
            )
            .unwrap();
        let now = if scenario == "expired" {
            expires + 1
        } else {
            expires - 3600
        };
        let wrong = "0".repeat(64);
        if scenario == "cache_conflict" {
            db.connection.execute("UPDATE idempotency SET reply=json_set(reply,'$.last_seq','11') WHERE operation=?1",[DESTINATION]).unwrap();
        }
        let mut viewer = auth.clone();
        viewer.role = Role::Viewer;
        assert!(matches!(
            db.settle_keyed_at(&viewer, &seal, CONFIG, None, Some(now)),
            Err(RunError::Denied)
        ));
        assert!(matches!(
            db.settle_keyed_at(&auth, &seal, &wrong, None, Some(now)),
            Err(RunError::Denied)
        ));
        let result = db.settle_keyed_at(
            &auth,
            &seal,
            CONFIG,
            (scenario == "mismatch").then_some(&wrong),
            Some(now),
        );
        if scenario == "23h" {
            assert_eq!(result.unwrap()["admission"]["id"], admission.id.as_str());
            assert_eq!(
                db.run_projection(&seal.effect().run_id).unwrap().state,
                Some(RunState::Interrupted)
            );
        } else {
            assert!(matches!(result, Err(RunError::Unknown)), "{scenario}");
            if scenario != "expired" {
                drop(db);
                db = Store::open(&root.path().join("home")).unwrap();
                assert!(matches!(
                    db.settle_keyed(&auth, &seal, CONFIG, None),
                    Err(RunError::Unknown)
                ));
            }
            assert_eq!(
                db.run_projection(&seal.effect().run_id).unwrap().state,
                Some(RunState::BlockedUnknown)
            );
        }
        assert_eq!(target_count(&db), 1);
        db.verify_projections().unwrap();
    }
}

#[test]
fn restored_accepted_request_cannot_execute_from_backup() {
    let root = tempfile::tempdir().unwrap();
    let (mut db, auth, seal) = setup(root.path());
    db.plugin_step(&seal, Step::Claim).unwrap();
    let target = admit(&mut db, &auth, &seal).id;
    let archive = root.path().join("backup");
    db.backup(&archive).unwrap();
    drop(db);
    let restored = root.path().join("restored");
    Store::restore(&archive, &restored).unwrap();
    let mut db = Store::open(&restored).unwrap();
    assert_eq!(
        db.run_projection(&target).unwrap().state,
        Some(RunState::Cancelled)
    );
    assert_eq!(
        db.run_projection(&seal.effect().run_id).unwrap().state,
        Some(RunState::BlockedUnknown)
    );
    assert_eq!(
        db.settle_keyed(&auth, &seal, CONFIG, None).unwrap()["admission"]["id"],
        target.as_str()
    );
    assert_eq!(target_count(&db), 1);
}
