mod screen;
use clap::Args;
use serde_json::Value;
use std::{
    collections::VecDeque,
    fmt::Display,
    io::{self, BufRead, Write},
    time::Duration,
};
use tenon_core::{Counter, RunId, SessionId, WorkspaceId};
use tenon_protocol::RunState;
use tenon_runtime::plugin_tools::{ApprovalChoice, ApproveRequest};
use tenon_sdk::{
    RunView, StartRun, StartSession,
    operator::{Catalog, Operator},
    request_key,
};
type Failure = (u8, String);
type Result<T> = std::result::Result<T, Failure>;
const HELP: &str = "/sessions  /models  /agents  /next  /session ID  /new WORKSPACE  /model NAME  /agent NAME\n/inspect [RUN]  /history  /fork [SEQ]  /approval  /grant SEAL  /deny SEAL  /cancel  /wait  /quit\nType a message and press Enter to start a turn.";
#[derive(Args)]
pub(super) struct Options {
    #[arg(long, default_value = "http://127.0.0.1:7337", env = "TENON_ORIGIN")]
    origin: String,
    #[arg(long)]
    session: Option<SessionId>,
    /// Attach to a durable run and show its admitted revisions.
    #[arg(long, conflicts_with = "session")]
    run: Option<RunId>,
    #[arg(long)]
    agent: Option<String>,
    /// Read commands one per line and write results to stdout.
    #[arg(long)]
    batch: bool,
    /// Return after admission in batch mode.
    #[arg(long, requires = "batch")]
    detach: bool,
}
fn fail(s: impl Display) -> Failure {
    (2, s.to_string())
}
fn net(e: tenon_sdk::Error) -> Failure {
    let code = match &e {
        tenon_sdk::Error::Service {
            status: 401 | 403, ..
        } => 3,
        tenon_sdk::Error::Service {
            status: 400 | 404 | 413 | 422,
            ..
        } => 2,
        tenon_sdk::Error::Service { code, .. } if code == "outcome_unknown" => 5,
        _ => 4,
    };
    (code, e.to_string())
}
fn parse<T: std::str::FromStr>(s: &str) -> Result<T> {
    s.parse().map_err(|_| fail("Invalid typed ID"))
}
fn text<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .ok_or_else(|| (4, "Invalid server response".into()))
}
// An authorization review must survive terminal sanitization, including bidi and invisible
// controls. JSON Unicode escapes retain the exact input bytes represented by each string.
fn approval_text(proposal: &Value) -> Result<String> {
    use std::fmt::Write;
    let json = serde_json::to_string_pretty(proposal).map_err(fail)?;
    let mut result = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_ascii() && c != '\u{7f}' {
            result.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                write!(result, r"\u{unit:04x}").map_err(fail)?;
            }
        }
    }
    Ok(result)
}
struct Console {
    api: Operator,
    session: Option<SessionId>,
    agent: Option<String>,
    run: Option<RunView>,
    lines: VecDeque<String>,
    preview: String,
    catalog: Option<(Catalog, String)>,
    pending: Option<Value>,
    watching: bool,
}
impl Console {
    fn log(&mut self, s: impl AsRef<str>) {
        if self.lines.len() >= 80 {
            self.lines.pop_front();
        }
        self.lines
            .push_back(screen::clean(s.as_ref()).chars().take(65536).collect());
    }
    fn status(&self) -> String {
        let session = self
            .session
            .as_ref()
            .map_or("select a session", SessionId::as_str);
        format!(
            "{}   {}   {}",
            self.agent.as_deref().unwrap_or("select an agent"),
            session,
            self.run
                .as_ref()
                .map(|v| format!("{:?}", v.state))
                .unwrap_or_default()
        )
    }
    fn run_id(&self) -> Result<RunId> {
        self.run
            .as_ref()
            .map(|v| v.id.clone())
            .ok_or_else(|| fail("Select a run with /inspect"))
    }
    fn sid(&self) -> Result<SessionId> {
        self.session
            .clone()
            .ok_or_else(|| fail("Use /session ID or /new WORKSPACE"))
    }
    async fn list(&mut self, kind: Catalog, cursor: Option<String>) -> Result<()> {
        let page = self.api.list(kind, cursor.as_deref()).await.map_err(net)?;
        if page.items.is_empty() {
            self.log("No entries.");
        }
        for item in page.items {
            let label = item["definition"]["model"].as_str().unwrap_or("");
            self.log(format!("{}  {label}", text(&item, "id")?));
        }
        self.catalog = page.next_cursor.map(|cursor| (kind, cursor));
        if self.catalog.is_some() {
            self.log("/next for more");
        }
        Ok(())
    }
    async fn model(&mut self, name: &str) -> Result<()> {
        self.agent = None;
        let mut next = None;
        let mut matches = Vec::new();
        loop {
            let page = self
                .api
                .list(Catalog::Agents, next.as_deref())
                .await
                .map_err(net)?;
            for item in page.items {
                if item["definition"]["model"] == name {
                    matches.push(text(&item, "id")?.to_owned());
                }
            }
            next = page.next_cursor;
            if next.is_none() {
                break;
            }
        }
        if matches.len() == 1 {
            self.agent = matches.pop();
            self.log(format!("Model {name} selected."));
            Ok(())
        } else if matches.is_empty() {
            Err(fail("No agent configured for that model"))
        } else {
            self.log(format!(
                "Select an agent with /agent: {}",
                matches.join(", ")
            ));
            Ok(())
        }
    }
    fn set_run(&mut self, v: RunView) {
        self.session = Some(v.session_id.clone());
        self.pending = None;
        self.preview.clear();
        self.watching = matches!(
            v.state,
            RunState::Queued | RunState::Running | RunState::Verifying | RunState::Cancelling
        );
        self.log(format!(
            "{}  {:?}  generation {}  seq {}",
            v.id.as_str(),
            v.state,
            v.generation.get(),
            v.last_seq.get()
        ));
        self.run = Some(v);
    }
    async fn inspect(&mut self, id: RunId) -> Result<()> {
        let handle = self.api.runs.run(id);
        let info = match handle.inspect().await {
            Ok(v) => v,
            Err(tenon_sdk::Error::Service { status: 403, .. }) => {
                self.set_run(handle.status().await.map_err(net)?);
                self.log("Detailed inspection requires the home owner credential.");
                return Ok(());
            }
            Err(e) => return Err(net(e)),
        };
        self.set_run(info.run);
        self.log(format!("Admitted {}", info.admitted_at));
        if let Some(pins) = info.pinned_revisions {
            self.log(format!(
                "Pinned revisions: {}",
                serde_json::to_string_pretty(&pins).map_err(fail)?
            ));
        }
        Ok(())
    }
    async fn history(&mut self) -> Result<()> {
        let data = self.api.session(&self.sid()?).await.map_err(net)?;
        let turns = data["turns"]
            .as_array()
            .ok_or_else(|| fail("Invalid session transcript"))?;
        self.log(format!(
            "Session {} ({} turns)",
            text(&data, "session_id")?,
            turns.len()
        ));
        for turn in turns.iter().rev().take(20).rev() {
            self.log(format!(
                "{}  {}  seq {}",
                text(turn, "run")?,
                text(turn, "state")?,
                text(turn, "through_seq")?
            ));
            self.log(format!("You: {}", text(turn, "user")?));
            if let Some(answer) = turn["assistant"].as_str() {
                self.log(format!("Assistant: {answer}"));
            }
        }
        if let Some(last) = turns.last() {
            self.agent = Some(text(last, "agent")?.into());
        }
        Ok(())
    }
    async fn refresh(&mut self) -> Result<()> {
        if !self.watching {
            return Ok(());
        }
        let id = self.run_id()?;
        let view = self.api.runs.run(id.clone()).status().await.map_err(net)?;
        let changed = self
            .run
            .as_ref()
            .is_none_or(|v| v.last_seq != view.last_seq);
        if changed {
            self.set_run(view);
        }
        if self.watching {
            self.preview = self
                .api
                .preview(&id)
                .await
                .map_err(net)?
                .map(|p| {
                    format!(
                        "Assistant: {}{}",
                        p.text,
                        if p.truncated {
                            " [partial preview]"
                        } else {
                            ""
                        }
                    )
                })
                .unwrap_or_default();
        } else if self
            .run
            .as_ref()
            .is_some_and(|v| v.state == RunState::Succeeded)
        {
            self.preview.clear();
            let data = self.api.session(&self.sid()?).await.map_err(net)?;
            if let Some(turn) = data["turns"]
                .as_array()
                .and_then(|ts| ts.iter().find(|v| v["run"] == id.as_str()))
                && let Some(answer) = turn["assistant"].as_str()
            {
                self.log(format!("Assistant: {answer}"));
            }
        }
        Ok(())
    }
    async fn wait(&mut self) -> Result<()> {
        if !self.watching
            && self
                .run
                .as_ref()
                .is_some_and(|v| v.state == RunState::Succeeded)
        {
            self.history().await?;
        }
        while self.watching {
            self.refresh().await?;
            if self.watching {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        match self.run.as_ref().map(|v| v.state) {
            Some(RunState::AwaitingApproval) => Err((
                3,
                "Approval pending. Inspect /approval interactively.".into(),
            )),
            Some(RunState::BlockedUnknown) => {
                Err((5, "Outcome unknown; reconciliation required".into()))
            }
            Some(RunState::Interrupted | RunState::Failed) => {
                Err((4, "Run did not complete".into()))
            }
            _ => Ok(()),
        }
    }
    async fn command(&mut self, line: &str, batch_wait: bool) -> Result<bool> {
        let line = line.trim();
        if line.is_empty() {
            return Ok(true);
        }
        let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
        let arg = arg.trim();
        match cmd {
            "/quit" | "/detach" => return Ok(false),
            "/help" => self.log(HELP),
            "/sessions" => self.list(Catalog::Sessions, None).await?,
            "/models" => self.list(Catalog::Models, None).await?,
            "/agents" => self.list(Catalog::Agents, None).await?,
            "/next" => {
                let (kind, after) = self.catalog.take().ok_or_else(|| fail("No more entries"))?;
                self.list(kind, Some(after)).await?;
            }
            "/model" => self.model(arg).await?,
            "/agent" => {
                let profile = self.api.agent(arg).await.map_err(net)?;
                self.agent = Some(text(&profile, "id")?.into());
                self.log(format!("Model {}", profile["definition"]["model"]));
            }
            "/new" => {
                let ws: WorkspaceId = parse(arg)?;
                let s = self
                    .api
                    .runs
                    .create_session(
                        StartSession {
                            workspace_id: ws,
                            title: None,
                        },
                        &request_key(),
                    )
                    .await
                    .map_err(net)?;
                self.session = Some(s.id.clone());
                self.run = None;
                self.watching = false;
                self.preview.clear();
                self.log(s.id.as_str());
            }
            "/session" => {
                let id = parse(arg)?;
                let _ = self.api.session(&id).await.map_err(net)?;
                self.session = Some(id);
                self.run = None;
                self.watching = false;
                self.preview.clear();
                self.history().await?;
            }
            "/history" => self.history().await?,
            "/inspect" => {
                let id = if arg.is_empty() {
                    self.run_id()?
                } else {
                    parse(arg)?
                };
                self.inspect(id).await?;
            }
            "/cancel" => {
                let h = self.api.runs.run(self.run_id()?);
                let status = h.status().await.map_err(net)?;
                let v = h
                    .cancel(status.last_seq, &request_key())
                    .await
                    .map_err(net)?;
                self.set_run(v);
            }
            "/fork" => {
                let id = self.run_id()?;
                let h = self.api.runs.run(id.clone()).status().await.map_err(net)?;
                let seq = if arg.is_empty() {
                    h.last_seq
                } else {
                    Counter::try_from(arg.to_string()).map_err(fail)?
                };
                let v = self
                    .api
                    .fork(&h.session_id, &id, seq, &request_key())
                    .await
                    .map_err(net)?;
                self.session = Some(parse(text(&v, "session_id")?)?);
                self.run = None;
                self.watching = false;
                self.preview.clear();
                self.log(format!("Fork {}", text(&v, "session_id")?));
            }
            "/approval" => {
                self.pending = self.api.approval(&self.run_id()?).await.map_err(net)?;
                if let Some(v) = &self.pending {
                    let rendered = approval_text(v)?;
                    let too_large = rendered.len() > 65536;
                    self.log(rendered);
                    if too_large {
                        self.log("Review exceeds 65536 bytes. Open the web inspector to grant this proposal.");
                    }
                } else {
                    self.log("No pending approval.");
                }
            }
            "/grant" | "/deny" => {
                let proposal = self
                    .pending
                    .as_ref()
                    .ok_or_else(|| fail("Review the seal and input with /approval first"))?;
                if text(proposal, "seal")? != arg {
                    return Err(fail("Supply the exact seal shown by /approval"));
                }
                if cmd == "/grant" && approval_text(proposal)?.len() > 65536 {
                    return Err(fail("Proposal exceeds the terminal review limit"));
                }
                let req = ApproveRequest {
                    seal: arg.into(),
                    expected_seq: text(proposal, "expected_seq")?
                        .to_owned()
                        .try_into()
                        .map_err(fail)?,
                    approval_id: text(proposal, "approval_id")?.into(),
                    decision: if cmd == "/grant" {
                        ApprovalChoice::Grant
                    } else {
                        ApprovalChoice::Deny
                    },
                };
                let v = self
                    .api
                    .decide(&self.run_id()?, &req, &request_key())
                    .await
                    .map_err(net)?;
                self.set_run(v);
            }
            "/wait" => self.wait().await?,
            _ if line.starts_with('/') => return Err(fail("Unknown command; use /help")),
            _ => {
                let req = StartRun {
                    session_id: self.sid()?,
                    agent: self
                        .agent
                        .clone()
                        .ok_or_else(|| fail("Select /agent NAME or /model NAME"))?,
                    input: line.into(),
                    contract_revision: None,
                };
                let h = self
                    .api
                    .runs
                    .start(req, &request_key())
                    .await
                    .map_err(net)?;
                self.log(format!("You: {line}"));
                self.set_run(h.status().await.map_err(net)?);
                if batch_wait {
                    self.wait().await?;
                }
            }
        }
        Ok(true)
    }
}

struct Editor {
    input: Vec<u8>,
    esc: Vec<u8>,
    pasting: bool,
    scroll: usize,
}
impl Editor {
    fn key(&mut self, b: u8) -> Option<Option<String>> {
        if !self.esc.is_empty() || b == 27 {
            self.esc.push(b);
            match self.esc.as_slice() {
                b"\x1b[5~" => self.scroll = self.scroll.saturating_add(8),
                b"\x1b[6~" => self.scroll = self.scroll.saturating_sub(8),
                b"\x1b[200~" => self.pasting = true,
                b"\x1b[201~" => self.pasting = false,
                _ if self.esc.len() == 1
                    || self.esc.as_slice() == b"\x1b["
                    || self.esc.len() < 8 && self.esc.last().is_some_and(u8::is_ascii_digit) =>
                {
                    return None;
                }
                _ => {}
            }
            self.esc.clear();
            return None;
        }
        if self.pasting {
            if self.input.len() < 65536 && (b >= 32 || b == 10 || b == 13) {
                self.input.push(if b == 10 || b == 13 { b' ' } else { b });
            }
            return None;
        }
        match b {
            3 | 4 => return Some(None),
            8 | 127 => {
                if !self.input.is_empty() {
                    let mut cut = self.input.len() - 1;
                    while cut > 0 && self.input[cut] & 192 == 128 {
                        cut -= 1;
                    }
                    self.input.truncate(cut);
                }
            }
            13 | 10 => {
                self.scroll = 0;
                return Some(Some(
                    String::from_utf8_lossy(&std::mem::take(&mut self.input)).into_owned(),
                ));
            }
            b if b >= 32 && self.input.len() < 65536 => self.input.push(b),
            _ => {}
        }
        None
    }
}
async fn interactive(c: &mut Console) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).map_err(fail)?;
    let mut term = signal(SignalKind::terminate()).map_err(fail)?;
    let mut quit = signal(SignalKind::quit()).map_err(fail)?;
    let mut hup = signal(SignalKind::hangup()).map_err(fail)?;
    let mut stop = signal(SignalKind::from_raw(tstp_signal())).map_err(fail)?;
    let mut resize = signal(SignalKind::window_change()).map_err(fail)?;
    let terminal = screen::Terminal::enter().map_err(fail)?;
    let work = async {
        let mut editor = Editor {
            input: Vec::new(),
            esc: Vec::new(),
            pasting: false,
            scroll: 0,
        };
        let mut buf = [0u8; 1024];
        let mut tick = tokio::time::interval(Duration::from_millis(240));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            terminal
                .draw(
                    &c.status(),
                    &c.lines,
                    &c.preview,
                    &editor.input,
                    editor.scroll,
                )
                .map_err(fail)?;
            tokio::select! {
                count=terminal.read(&mut buf)=>{
                    let count=count.map_err(fail)?;if count==0{return Ok(())}
                    for &b in &buf[..count]{if let Some(line)=editor.key(b){
                        let Some(line)=line else{return Ok(())};
                        if line=="/wait"{c.watching=c.run.is_some();continue}
                        match c.command(&line,false).await{Ok(false)=>return Ok(()),Ok(true)=>{},Err((4,msg)) if msg=="Tenon connection unavailable"=>return Err((4,msg)),Err((_,msg))=>c.log(format!("Error: {msg}"))}
                    }}
                }
                _=tick.tick(),if c.watching=>{c.refresh().await?;}
                _=resize.recv()=>{}
            }
        }
    };
    tokio::select! {res=work=>res,_=interrupt.recv()=>Ok(()),_=term.recv()=>Ok(()),_=hup.recv()=>Ok(()),_=quit.recv()=>Ok(()),_=stop.recv()=>Ok(())}
}
fn tstp_signal() -> i32 {
    rustix::process::Signal::TSTP.as_raw()
}
pub(super) fn launch(opt: Options) -> Result<()> {
    let token = std::env::var("TENON_API_TOKEN").map_err(|_| {
        (
            3,
            "Set TENON_API_TOKEN to the server owner credential".into(),
        )
    })?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(fail)?;
    rt.block_on(async {
        let api = Operator::connect(&opt.origin, &token).await.map_err(net)?;
        let mut c = Console {
            api,
            session: opt.session,
            agent: opt.agent,
            run: None,
            lines: VecDeque::new(),
            preview: String::new(),
            catalog: None,
            pending: None,
            watching: false,
        };
        if c.session.is_some() {
            c.history().await?;
        }
        if let Some(run) = opt.run {
            c.inspect(run).await?;
        }
        if opt.batch {
            for msg in c.lines.drain(..) {
                writeln!(io::stdout().lock(), "{msg}").map_err(fail)?;
            }
            let mut input = io::stdin().lock();
            loop {
                let mut raw = Vec::new();
                use std::io::Read;
                if (&mut input)
                    .take(65538)
                    .read_until(b'\n', &mut raw)
                    .map_err(fail)?
                    == 0
                {
                    break;
                }
                if raw.len() > 65537 {
                    return Err(fail("Command exceeds 65536 bytes"));
                }
                let command = std::str::from_utf8(&raw).map_err(|_| fail("Input must be UTF-8"))?;
                let result = c.command(command, !opt.detach).await;
                let mut out = io::stdout().lock();
                for msg in c.lines.drain(..) {
                    writeln!(out, "{msg}").map_err(fail)?;
                }
                if !result? {
                    break;
                }
            }
            Ok(())
        } else {
            c.log(HELP);
            interactive(&mut c).await
        }
    })
}
