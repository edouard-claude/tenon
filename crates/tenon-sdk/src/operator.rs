//! Native client for an independently owned Tenon server. Dropping the client detaches the terminal.
use super::{Backend, Client, Counter, Remote, Result, RunId, RunView, SessionId};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;
use tenon_runtime::plugin_tools::ApproveRequest;

#[derive(Debug, Deserialize, serde::Serialize)]
pub struct Page {
    pub items: Vec<Value>,
    pub next_cursor: Option<String>,
}
#[derive(Clone, Copy)]
pub enum Catalog {
    Sessions,
    Models,
    Agents,
    Contracts,
    Workflows,
}
impl Catalog {
    pub(super) fn path(self) -> &'static str {
        match self {
            Self::Sessions => "sessions",
            Self::Models => "models",
            Self::Agents => "agents",
            Self::Contracts => "contracts",
            Self::Workflows => "workflows",
        }
    }
}
#[derive(Clone)]
pub struct Operator {
    pub runs: Client,
    http: Arc<Remote>,
}
impl Operator {
    pub async fn connect(origin: &str, token: &str) -> Result<Self> {
        let http = Arc::new(Remote::new(origin, token).await?);
        Ok(Self {
            runs: Client(Backend::Remote(http.clone())),
            http,
        })
    }
    pub async fn list(&self, kind: Catalog, cursor: Option<&str>) -> Result<Page> {
        self.runs.list_resources(kind, cursor, 20).await
    }
    pub async fn agent(&self, name: &str) -> Result<Value> {
        Ok(self
            .runs
            .resource(super::management::Resource::Agent(name.into()))
            .await?
            .body)
    }
    pub async fn session(&self, id: &SessionId) -> Result<Value> {
        self.http.get(&format!("sessions/{}", id.as_str())).await
    }
    pub async fn fork(
        &self,
        session: &SessionId,
        run: &RunId,
        seq: Counter,
        key: &str,
    ) -> Result<Value> {
        self.runs.fork_session(session, run, seq, key).await
    }
    pub async fn preview(&self, run: &RunId) -> Result<Option<tenon_runtime::worker::Preview>> {
        #[derive(Deserialize)]
        struct Snapshot {
            preview: Option<tenon_runtime::worker::Preview>,
        }
        Ok(self
            .http
            .get::<Snapshot>(&format!("runs/{}/preview", run.as_str()))
            .await?
            .preview)
    }
    pub async fn approval(&self, run: &RunId) -> Result<Option<Value>> {
        #[derive(Deserialize)]
        struct Snapshot {
            pending: Option<Value>,
        }
        Ok(self
            .http
            .get::<Snapshot>(&format!("runs/{}/approval", run.as_str()))
            .await?
            .pending)
    }
    pub async fn decide(&self, id: &RunId, req: &ApproveRequest, key: &str) -> Result<RunView> {
        self.http
            .post(&format!("runs/{}/approve", id.as_str()), req, key)
            .await
    }
}
