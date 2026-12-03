//! Native client for an independently owned Tenon server. Dropping the client detaches the terminal.
use super::{Backend, Client, Counter, Error, Remote, Result, RunId, RunView, SessionId};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tenon_runtime::plugin_tools::ApproveRequest;

#[derive(Debug, Deserialize)]
pub struct Page {
    pub items: Vec<Value>,
    pub next_cursor: Option<String>,
}
#[derive(Clone, Copy)]
pub enum Catalog {
    Sessions,
    Models,
    Agents,
}
impl Catalog {
    fn path(self) -> &'static str {
        match self {
            Self::Sessions => "sessions",
            Self::Models => "models",
            Self::Agents => "agents",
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
        let mut path = format!("{}?limit=20", kind.path());
        if let Some(c) = cursor {
            if c.len() > 512
                || !c
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return Err(Error::Protocol);
            }
            path.push_str("&cursor=");
            path.push_str(c);
        }
        self.http.get(&path).await
    }
    pub async fn agent(&self, name: &str) -> Result<Value> {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        {
            return Err(Error::Protocol);
        }
        self.http.get(&format!("agents/{name}")).await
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
        self.http
            .post(
                &format!("sessions/{}/fork", session.as_str()),
                &json!({"source_run":run,"source_seq":seq}),
                key,
            )
            .await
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
