//! Embedded and HTTP clients for Tenon's durable run service. Dropping a handle or subscription
//! only releases the client's resources. Run control is always an explicit mutation.
#![forbid(unsafe_code)]

mod remote;
use remote::Remote;
use serde_json::json;
use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
pub use tenon_core::{Counter, RunId, SessionId, WorkspaceId};
pub use tenon_protocol::{Event, RunState};
pub use tenon_runtime::plugin_tools::{ApprovalChoice, ApproveRequest};
pub use tenon_runtime::runs::{
    Inspection, RunView, SessionView, StartRun, StartSession, request_key,
};
use tenon_runtime::{
    config::ConfigRevision,
    runs::{Authority, RunError, RunService},
};
use tenon_store::Store;
pub use tenon_store::adjudication::{Adjudication, Disposition, Evidence};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("Tenon returned HTTP {status}: {code}")]
    Service { status: u16, code: String },
    #[error("invalid endpoint, credential or server response")]
    Protocol,
    #[error("Tenon connection unavailable")]
    Unavailable,
    #[error("deadline expired")]
    Timeout,
}
pub type Result<T> = std::result::Result<T, Error>;

impl From<RunError> for Error {
    fn from(value: RunError) -> Self {
        Self::Service {
            status: value.http_status(),
            code: value.code().into(),
        }
    }
}

struct Embedded {
    pagination_key: String,
    store: Arc<Mutex<Store>>,
    worker: std::sync::OnceLock<Workers>,
    config: Arc<std::sync::RwLock<Arc<ConfigRevision>>>,
    path: std::path::PathBuf,
    authority: Authority,
    slots: Arc<tokio::sync::Semaphore>,
    drive: bool,
}
struct Workers {
    text: tokio::task::JoinHandle<()>,
    workflows: tokio::task::JoinHandle<()>,
    _stop: tokio::sync::watch::Sender<bool>,
}
impl Drop for Workers {
    fn drop(&mut self) {
        self.text.abort();
        self.workflows.abort();
    }
}
impl Embedded {
    fn config(&self) -> Arc<ConfigRevision> {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn start_worker(&self) {
        if self.drive && tokio::runtime::Handle::try_current().is_ok() {
            self.worker.get_or_init(|| {
                let (stop, stopped) = tokio::sync::watch::channel(false);
                let profiles = self.config.clone();
                Workers {
                    text: tenon_runtime::worker::spawn_worker(
                        self.store.clone(),
                        self.path.clone(),
                    ),
                    workflows: tenon_runtime::workflow_driver::spawn(
                        self.store.clone(),
                        move || Some(profiles.read().unwrap_or_else(|e| e.into_inner()).clone()),
                        stopped,
                    ),
                    _stop: stop,
                }
            });
        }
    }
    async fn query<T: Send + 'static>(
        self: &Arc<Self>,
        op: impl FnOnce(&mut RunService<'_>) -> std::result::Result<T, RunError> + Send + 'static,
    ) -> Result<T> {
        self.owner(move |db, inner| {
            op(&mut RunService::new(
                db,
                &inner.authority,
                Some(&inner.config()),
            ))
            .map_err(Into::into)
        })
        .await
    }
    async fn owner<T: Send + 'static>(
        self: &Arc<Self>,
        op: impl FnOnce(&mut Store, &Embedded) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.start_worker();
        let inner = self.clone();
        let slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Unavailable)?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let mut db = inner.store.lock().map_err(|_| Error::Unavailable)?;
            op(&mut db, &inner)
        })
        .await
        .map_err(|_| Error::Unavailable)?
    }
}

#[derive(Clone)]
enum Backend {
    Embedded(Arc<Embedded>),
    Remote(Arc<Remote>),
}

#[derive(Clone)]
pub struct Client(Backend);
impl Client {
    pub fn embedded(home: &Path, config: Option<ConfigRevision>) -> Result<Self> {
        Self::open_embedded(home, config, true)
    }
    /// Local administration without starting background run or workflow workers.
    pub fn embedded_operator(home: &Path, config: Option<ConfigRevision>) -> Result<Self> {
        Self::open_embedded(home, config, false)
    }
    fn open_embedded(home: &Path, config: Option<ConfigRevision>, drive: bool) -> Result<Self> {
        let mut db = Store::open(home).map_err(|_| Error::Unavailable)?;
        let path = if let Some(config) = config {
            config.path().to_owned()
        } else {
            tenon_runtime::settings::ensure_default(home).map_err(|_| Error::Unavailable)?
        };
        tenon_runtime::settings::recover(&mut db, &path).map_err(|_| Error::Unavailable)?;
        let config = ConfigRevision::load(&path).map_err(|_| Error::Unavailable)?;
        if drive {
            db.recover_now().map_err(|_| Error::Unavailable)?;
        }
        let authority = Authority::local(&db)?;
        let inner = Arc::new(Embedded {
            pagination_key: request_key(),
            store: Arc::new(Mutex::new(db)),
            config: Arc::new(std::sync::RwLock::new(Arc::new(config))),
            path,
            authority,
            worker: std::sync::OnceLock::new(),
            drive,
            slots: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        inner.start_worker();
        Ok(Self(Backend::Embedded(inner)))
    }
    pub async fn remote(origin: &str, token: &str) -> Result<Self> {
        Ok(Self(Backend::Remote(Arc::new(
            Remote::new(origin, token).await?,
        ))))
    }
    pub async fn create_session(&self, req: StartSession, key: &str) -> Result<SessionView> {
        match &self.0 {
            Backend::Embedded(db) => {
                let key = key.to_owned();
                db.query(move |s| s.start_session(req, &key)).await
            }
            Backend::Remote(http) => http.post("sessions", &req, key).await,
        }
    }
    /// Return the exact admission receipt, including on idempotent replay after progress.
    pub async fn admit_run(&self, req: StartRun, key: &str) -> Result<RunView> {
        match &self.0 {
            Backend::Embedded(db) => {
                let key = key.to_owned();
                db.query(move |s| s.start_run(req, &key)).await
            }
            Backend::Remote(http) => http.post("runs", &req, key).await,
        }
    }
    pub async fn start(&self, req: StartRun, key: &str) -> Result<RunHandle> {
        Ok(self.run(self.admit_run(req, key).await?.id))
    }
    pub fn run(&self, id: RunId) -> RunHandle {
        RunHandle {
            client: self.clone(),
            id,
        }
    }
}

#[derive(Clone)]
pub struct RunHandle {
    client: Client,
    pub id: RunId,
}
impl RunHandle {
    pub async fn status(&self) -> Result<RunView> {
        let id = self.id.clone();
        match &self.client.0 {
            Backend::Embedded(db) => db.query(move |s| s.status(&id)).await,
            Backend::Remote(http) => http.get(&format!("runs/{}", id.as_str())).await,
        }
    }
    /// Read the admitted revisions, timestamp and current durable run view as a home operator.
    pub async fn inspect(&self) -> Result<Inspection> {
        let id = self.id.clone();
        match &self.client.0 {
            Backend::Remote(h) => h.get(&format!("runs/{}/inspect", id.as_str())).await,
            Backend::Embedded(e) => e.query(move |s| s.inspect(&id)).await,
        }
    }
    pub async fn pending_approval(&self) -> Result<Option<serde_json::Value>> {
        let id = self.id.clone();
        match &self.client.0 {
            Backend::Embedded(db) => {
                db.owner(move |store, _| {
                    Ok(tenon_runtime::plugin_tools::pending_approval(store, &id)?)
                })
                .await
            }
            Backend::Remote(http) => {
                #[derive(serde::Deserialize)]
                struct Snapshot {
                    pending: Option<serde_json::Value>,
                }
                Ok(http
                    .get::<Snapshot>(&format!("runs/{}/approval", id.as_str()))
                    .await?
                    .pending)
            }
        }
    }
    pub async fn decide(&self, request: ApproveRequest, key: &str) -> Result<RunView> {
        let id = self.id.clone();
        match &self.client.0 {
            Backend::Embedded(db) => {
                let key = key.to_owned();
                db.owner(move |store, _| {
                    Ok(tenon_runtime::plugin_tools::decide_run(
                        store, &id, &request, &key,
                    )?)
                })
                .await
            }
            Backend::Remote(http) => {
                http.post(&format!("runs/{}/approve", id.as_str()), &request, key)
                    .await
            }
        }
    }
    /// Record an observed external disposition. This operation never dispatches the effect.
    pub async fn reconcile(&self, request: Adjudication, key: &str) -> Result<RunView> {
        let id = self.id.clone();
        match &self.client.0 {
            Backend::Embedded(db) => {
                let key = key.to_owned();
                db.owner(move |store, inner| {
                    Ok(store.adjudicate(&inner.authority, &id, &request, &key)?)
                })
                .await
            }
            Backend::Remote(http) => {
                http.post(&format!("runs/{}/reconcile", id.as_str()), &request, key)
                    .await
            }
        }
    }
    pub async fn cancel(&self, expected: Counter, key: &str) -> Result<RunView> {
        self.control(expected, key, true).await
    }
    pub async fn resume(&self, expected: Counter, key: &str) -> Result<RunView> {
        self.control(expected, key, false).await
    }
    async fn control(&self, expected: Counter, key: &str, cancel: bool) -> Result<RunView> {
        let id = self.id.clone();
        match &self.client.0 {
            Backend::Embedded(db) => {
                let key = key.to_owned();
                db.query(move |s| {
                    if cancel {
                        s.cancel(&id, expected, &key)
                    } else {
                        s.resume(&id, expected, &key)
                    }
                })
                .await
            }
            Backend::Remote(http) => {
                http.post(
                    &format!(
                        "runs/{}/{}",
                        id.as_str(),
                        if cancel { "cancel" } else { "resume" }
                    ),
                    &json!({"expected_seq":expected}),
                    key,
                )
                .await
            }
        }
    }
    pub fn stream(&self, after: Counter) -> Events {
        Events {
            run: self.clone(),
            cursor: after,
            pending: VecDeque::new(),
            ended: false,
            connection: None,
        }
    }
    pub async fn wait(&self, timeout: Duration) -> Result<RunView> {
        tokio::time::timeout(timeout, async {
            let view = self.status().await?;
            if terminal(view.state) {
                return Ok(view);
            }
            let mut stream = self.stream(view.last_seq);
            while stream.next().await?.is_some() {}
            self.status().await
        })
        .await
        .map_err(|_| Error::Timeout)?
    }
}

fn terminal(s: RunState) -> bool {
    matches!(
        s,
        RunState::Cancelled | RunState::Failed | RunState::Succeeded
    )
}

pub struct Events {
    run: RunHandle,
    cursor: Counter,
    pending: VecDeque<Event>,
    ended: bool,
    connection: Option<remote::Frames>,
}
impl Events {
    /// Exclusive cursor of the last delivered durable frame, suitable for reconnection.
    pub fn cursor(&self) -> Counter {
        self.cursor
    }
    pub async fn next(&mut self) -> Result<Option<Event>> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                if event.run_id != self.run.id || Some(event.seq) != self.cursor.next() {
                    return Err(Error::Protocol);
                }
                self.cursor = event.seq;
                return Ok(Some(event));
            }
            if self.ended {
                return Ok(None);
            }
            let id = self.run.id.clone();
            let after = self.cursor;
            match &self.run.client.0 {
                Backend::Embedded(db) => {
                    let (page, view) = db
                        .query(move |s| Ok((s.events(&id, after, 16)?, s.status(&id)?)))
                        .await?;
                    self.ended = terminal(view.state)
                        && page.last().map_or(after, |e| e.seq) == view.last_seq;
                    self.pending = page.into();
                    if !self.ended && self.pending.is_empty() {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
                Backend::Remote(http) => {
                    if self.connection.is_none() {
                        self.connection = Some(http.events(&id, after).await?);
                    }
                    let frames = self.connection.as_mut().ok_or(Error::Protocol)?;
                    match frames.next().await {
                        Ok(Some(event)) => self.pending.push_back(event),
                        Ok(None) => {
                            self.connection = None;
                            let view = self.run.status().await?;
                            self.ended = terminal(view.state) && view.last_seq == after;
                            if !self.ended {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                            }
                        }
                        Err(error) => {
                            self.connection = None;
                            return Err(error);
                        }
                    }
                }
            }
        }
    }
}
pub mod operator;

pub mod integrations;
pub mod management;

pub mod workspaces;
