use serde_json::{Value, json};
use std::{
    io::{BufRead, Write},
    path::Path,
    time::Duration,
};
use tenon_codex::*;
use tenon_core::{Counter, RunId};
use tokio::{process::Command, sync::watch};

fn receive(input: &mut impl BufRead) -> Value {
    let mut line = String::new();
    assert!(input.read_line(&mut line).unwrap() > 0);
    serde_json::from_str(&line).unwrap()
}
fn send(msg: Value) {
    println!("{msg}");
    std::io::stdout().flush().unwrap()
}
fn peer(mode: &str) {
    assert_eq!(
        std::env::args().skip(3).collect::<Vec<_>>(),
        ["app-server", "--listen", "stdio://"]
    );
    assert!(std::env::var_os("PATH").is_none());
    let mut input = std::io::stdin().lock();
    assert_eq!(receive(&mut input)["method"], "initialize");
    eprintln!("synthetic-private-diagnostic");
    if mode == "malformed" {
        println!("{{");
        return;
    }
    send(
        json!({"id":1,"result":{"userAgent":"test","codexHome":std::env::var("CODEX_HOME").unwrap(),"platformFamily":"unix","platformOs":"macos"}}),
    );
    assert_eq!(receive(&mut input)["method"], "initialized");
    let setup = receive(&mut input);
    assert_eq!(
        setup["method"],
        if mode == "resume" {
            "thread/resume"
        } else {
            "thread/start"
        }
    );
    assert_eq!(setup["params"]["sandbox"], "read-only");
    if mode == "resume" {
        assert_eq!(setup["params"]["threadId"], "thread-1")
    }
    let cwd = setup["params"]["cwd"].clone();
    send(
        json!({"id":2,"result":{"cwd":cwd,"approvalPolicy":"never","approvalsReviewer":"user","sandbox":{"type":"readOnly","networkAccess":mode=="wider"},"thread":{"id":"thread-1"}}}),
    );
    if mode == "wider" || mode == "claimed" {
        return;
    }
    assert_eq!(receive(&mut input)["method"], "turn/start");
    if mode == "eof" {
        return;
    }
    send(json!({"id":3,"result":{"turn":{"id":"turn-1","status":"inProgress","items":[]}}}));
    if mode == "size" {
        println!("{}", "x".repeat(300 * 1024));
        return;
    }
    if mode == "timeout" {
        std::thread::sleep(Duration::from_secs(3));
        return;
    }
    if mode == "interrupt" {
        let msg = receive(&mut input);
        assert_eq!(
            msg,
            json!({"id":4,"method":"turn/interrupt","params":{"threadId":"thread-1","turnId":"turn-1"}})
        );
        send(json!({"id":4,"result":{}}))
    }
    for (method, owner, expect) in [
        (
            "item/commandExecution/requestApproval",
            "turn-1",
            json!({"decision":"decline"}),
        ),
        (
            "item/fileChange/requestApproval",
            "turn-1",
            json!({"decision":"decline"}),
        ),
        (
            "item/permissions/requestApproval",
            "turn-1",
            json!({"permissions":{},"scope":"turn"}),
        ),
        ("item/fileChange/requestApproval", "stale", Value::Null),
        ("account/chatgptAuthTokens/refresh", "turn-1", Value::Null),
        ("attestation/generate", "turn-1", Value::Null),
    ] {
        send(
            json!({"id":"req","method":method,"params":{"threadId":"thread-1","turnId":owner,"itemId":"item-1","startedAtMs":123,"permissions":{},"cwd":cwd}}),
        );
        let got = receive(&mut input);
        assert_eq!(got["id"], "req");
        if expect.is_null() {
            assert_eq!(got["error"]["code"], -32601)
        } else {
            assert_eq!(got["result"], expect)
        }
    }
    send(
        json!({"id":5,"method":"item/permissions/requestApproval","params":{"threadId":"thread-1","turnId":"turn-1","itemId":"item-1","permissions":42}}),
    );
    assert_eq!(receive(&mut input)["error"]["code"], -32601);
    for (thread, id, text) in [
        ("other", "stale", "ignored"),
        ("thread-1", "z", "first"),
        ("thread-1", "a", "second"),
    ] {
        send(
            json!({"method":"item/completed","params":{"threadId":thread,"turnId":"turn-1","item":{"type":"agentMessage","id":id,"text":text}}}),
        );
    }
    for (thread, turn, status) in [
        ("other", "turn-1", "failed"),
        ("thread-1", "other", "failed"),
        (
            "thread-1",
            "turn-1",
            if mode == "interrupt" {
                "interrupted"
            } else {
                "completed"
            },
        ),
    ] {
        send(
            json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"id":turn,"items":[{"type":"agentMessage","id":"a","text":"second"}],"status":status}}}),
        )
    }
}

struct Fixture<'a>(&'a str);
impl IsolationBackend for Fixture<'_> {
    fn evidence(&self) -> Result<PinEvidence, Error> {
        Ok(PinEvidence {
            version: if self.0 == "old" {
                "codex-cli 0.46.0"
            } else {
                VERSION
            }
            .into(),
            schema_sha256: SCHEMA_SHA256.into(),
            executable_sha256: BINARY_SHA256.into(),
        })
    }
    fn confined_command(&self, _: &Path, _: &Path) -> Result<Command, Error> {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["fixture", self.0]);
        Ok(command)
    }
}
struct Log<'a> {
    events: Vec<&'static str>,
    owner: Option<ThreadKey>,
    mode: &'a str,
    signal: watch::Sender<Option<TurnKey>>,
}
impl Journal for Log<'_> {
    fn authorize_resume(&mut self, _: &RunId, _: Counter, id: &str) -> Result<(), Error> {
        assert_eq!(id, "thread-1");
        self.events.push("resume");
        Ok(())
    }
    fn record_thread(&mut self, key: &ThreadKey) -> Result<(), Error> {
        self.events.push("thread");
        assert_eq!(key.process_instance.len(), 32);
        self.owner = Some(key.clone());
        Ok(())
    }
    fn claim(&mut self, key: &ThreadKey) -> Result<(), Error> {
        assert_eq!(Some(key), self.owner.as_ref());
        self.events.push("claim");
        if self.mode == "claimed" {
            Err(Error::Journal)
        } else {
            Ok(())
        }
    }
    fn acknowledge(&mut self, key: &TurnKey) -> Result<(), Error> {
        assert_eq!(Some(&key.owner), self.owner.as_ref());
        self.events.push("ack");
        let mut signal = key.clone();
        if self.mode != "interrupt" {
            signal.owner.generation = signal.owner.generation.next().unwrap();
        }
        self.signal.send_replace(Some(signal));
        Ok(())
    }
    fn finish(&mut self, _: &TurnKey, _: RunnerStatus) -> Result<(), Error> {
        self.events.push("finish");
        Ok(())
    }
    fn finish_with_transcript(
        &mut self,
        key: &TurnKey,
        status: RunnerStatus,
        items: &Value,
    ) -> Result<(), Error> {
        assert_eq!(
            items,
            &json!([{"id":"z","text":"first"},{"id":"a","text":"second"}])
        );
        self.finish(key, status)
    }
    fn unknown(&mut self, _: &ThreadKey) -> Result<(), Error> {
        self.events.push("unknown");
        Ok(())
    }
}
async fn checks() {
    assert_eq!(readiness(None), Err(Error::NoIsolation));
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let runtime = root.path().join("state");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&runtime).unwrap();
    let mut nonces = std::collections::HashSet::new();
    for (mode, events, expect) in [
        ("old", vec![], Err(Error::UnsupportedBinary)),
        ("malformed", vec![], Err(Error::Transport)),
        ("wider", vec![], Err(Error::Protocol)),
        ("claimed", vec!["thread", "claim"], Err(Error::Journal)),
        (
            "ok",
            vec!["thread", "claim", "ack", "finish"],
            Ok(RunnerStatus::Completed),
        ),
        (
            "resume",
            vec!["resume", "thread", "claim", "ack", "finish"],
            Ok(RunnerStatus::Completed),
        ),
        (
            "interrupt",
            vec!["thread", "claim", "ack", "finish"],
            Ok(RunnerStatus::Interrupted),
        ),
        (
            "eof",
            vec!["thread", "claim", "unknown"],
            Err(Error::Unknown),
        ),
        (
            "size",
            vec!["thread", "claim", "ack", "unknown"],
            Err(Error::Unknown),
        ),
        (
            "timeout",
            vec!["thread", "claim", "ack", "unknown"],
            Err(Error::Unknown),
        ),
    ] {
        let (signal, rx) = watch::channel(None);
        let mut log = Log {
            events: vec![],
            owner: None,
            signal,
            mode,
        };
        let request = TurnRequest {
            run: "run_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
            effect: "fx_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
            generation: Default::default(),
            resume_thread: (mode == "resume").then_some("thread-1"),
            prompt: "hello",
            workspace: &workspace,
            runtime: &runtime,
            deadline: Duration::from_secs(if mode == "timeout" { 1 } else { 10 }),
        };
        assert_eq!(
            delegate(Some(&Fixture(mode)), request, &mut log, rx).await,
            expect,
            "{mode}"
        );
        assert_eq!(log.events, events, "{mode}");
        if let Some(owner) = log.owner {
            assert!(nonces.insert(owner.process_instance));
        }
    }
}
fn main() {
    if let Some(mode) = std::env::args().nth(2) {
        peer(&mode);
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(checks())
}
