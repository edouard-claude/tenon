use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tenon_core::RunId;
use tenon_protocol::RunState;
use tenon_runtime::{
    config::ConfigRevision,
    runs::{Authority, RunService, StartRun, StartSession, request_key},
    worker::run_one,
};
use tenon_store::Store;
use tokio::{io::AsyncReadExt, net::TcpListener, time::timeout};

struct Fixture {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
    project: PathBuf,
    store: Arc<Mutex<Store>>,
    id: RunId,
    listener: TcpListener,
}
async fn setup() -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("state");
    let config = tmp.path().join("tenon.toml");
    fs::write(
        &config,
        format!(
            r#"version=1
[models.test]
kind="mlx"
model="sample"
endpoint="http://{}/v1"
[agents.writer]
model="test"
instructions="Say hello."
[agents.writer.limits]
wall_seconds=8
max_tokens=2048
max_turns=1
"#,
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let rev = ConfigRevision::load(&config).unwrap();
    let mut db = Store::open(&home).unwrap();
    let project = tmp.path().join("workspace");
    fs::create_dir(&project).unwrap();
    let ws = db.register_workspace(&project, "sample").unwrap();
    let auth = Authority::local(&db).unwrap();
    let mut service = RunService::new(&mut db, &auth, Some(&rev));
    let session = service
        .start_session(
            StartSession {
                workspace_id: ws.id,
                title: None,
            },
            &request_key(),
        )
        .unwrap();
    let view = service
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
    Fixture {
        _tmp: tmp,
        home,
        config,
        project,
        store: Arc::new(Mutex::new(db)),
        id: view.id,
        listener,
    }
}
async fn request_arrived(listener: &TcpListener) -> tokio::net::TcpStream {
    let (mut socket, _) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut buf = [0u8; 1024];
    assert!(
        timeout(Duration::from_secs(3), socket.read(&mut buf))
            .await
            .unwrap()
            .unwrap()
            > 0
    );
    socket
}
#[tokio::test]
async fn cancel_while_streaming_fences_worker_and_preserves_opaque_outcome() {
    let f = setup().await;
    let task = tokio::spawn(run_one(
        f.store.clone(),
        f.config.clone(),
        Some(f.id.clone()),
    ));
    let _socket = request_arrived(&f.listener).await;
    {
        let mut db = f
            .store
            .try_lock()
            .expect("store must be available during provider I/O");
        let auth = Authority::local(&db).unwrap();
        let mut service = RunService::new(&mut db, &auth, None);
        let view = service.status(&f.id).unwrap();
        assert_eq!(view.state, RunState::Running);
        assert_eq!(
            service
                .cancel(&f.id, view.last_seq, &request_key())
                .unwrap()
                .state,
            RunState::Cancelling
        );
    }
    assert_eq!(
        timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .unwrap()
            .state,
        RunState::BlockedUnknown
    );
    assert!(
        f.store
            .lock()
            .unwrap()
            .run_projection(&f.id)
            .unwrap()
            .cancel_requested
    );
    assert!(run_one(f.store, f.config, None).await.unwrap().is_none());
    assert!(
        timeout(Duration::from_millis(150), f.listener.accept())
            .await
            .is_err()
    );
}
#[tokio::test]
async fn killed_worker_recovers_dispatch_as_unknown_without_a_second_write() {
    let f = setup().await;
    drop(f.store);
    let mut child = Command::new(env!("CARGO_BIN_EXE_tenon"))
        .arg("--home")
        .arg(&f.home)
        .arg("--config")
        .arg(&f.config)
        .args(["work", "--run", f.id.as_str()])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let _socket = request_arrived(&f.listener).await;
    child.kill().unwrap();
    child.wait().unwrap();
    let mut db = Store::open(&f.home).unwrap();
    assert_eq!(db.recover_now().unwrap().unknown_effects, 1);
    assert_eq!(
        db.run_projection(&f.id).unwrap().state,
        Some(RunState::BlockedUnknown)
    );
    let db = Arc::new(Mutex::new(db));
    assert!(run_one(db, f.config, None).await.unwrap().is_none());
    assert!(
        timeout(Duration::from_millis(150), f.listener.accept())
            .await
            .is_err()
    );
}
#[tokio::test]
async fn replacing_workspace_or_configuration_denies_work_before_provider_io() {
    for swap_workspace in [true, false] {
        let f = setup().await;
        if swap_workspace {
            fs::rename(&f.project, f.project.with_extension("old")).unwrap();
            fs::create_dir(&f.project).unwrap();
        } else {
            let config = fs::read_to_string(&f.config)
                .unwrap()
                .replace("Say hello.", "Changed.");
            fs::write(&f.config, config).unwrap();
        }
        let view = run_one(f.store.clone(), f.config, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(view.state, RunState::Failed);
        let db = f.store.lock().unwrap();
        let events = db.events_after(&f.id, Default::default(), 20).unwrap();
        assert!(events.iter().all(|e| e.kind != "effect.transition"));
        assert_eq!(
            events.last().unwrap().data["reason"],
            Value::from("authority_denied")
        );
        drop(db);
        assert!(
            timeout(Duration::from_millis(150), f.listener.accept())
                .await
                .is_err()
        );
    }
}
