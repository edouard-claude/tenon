//! Owner-scoped workspace registration, checkpoint and restore.
use super::{Backend, Client, Error, Result, RunId, WorkspaceId};
use serde_json::Value;
use tenon_runtime::workspace_service as workspace;
use tenon_store::workspaces::RemoteWorkspaceRoot;

pub use tenon_runtime::{
    checkpoints::Preview,
    workspace_service::{Mode, Register, Restore, Snapshot},
};

impl From<workspace::Problem> for Error {
    fn from(value: workspace::Problem) -> Self {
        Self::Service {
            status: value.0,
            code: value.1.into(),
        }
    }
}
impl Client {
    pub async fn register_workspace(&self, request: Register, key: &str) -> Result<Value> {
        match &self.0 {
            Backend::Remote(http) => http.post("workspaces", &request, key).await,
            Backend::Embedded(db) => {
                let key = key.to_owned();
                db.owner(move |store, _| {
                    let root = RemoteWorkspaceRoot::pin(&request.root)
                        .map_err(workspace::Problem::from)?;
                    let request = Register {
                        root: root.path().to_owned(),
                        ..request
                    };
                    Ok(workspace::register(store, &request, &key, &[root])?)
                })
                .await
            }
        }
    }
    pub async fn workspace(&self, id: WorkspaceId) -> Result<Value> {
        match &self.0 {
            Backend::Remote(http) => http.get(&format!("workspaces/{}", id.as_str())).await,
            Backend::Embedded(db) => {
                db.owner(move |store, _| Ok(workspace::show(store, &id)?))
                    .await
            }
        }
    }
    pub async fn workspace_diff(&self, id: WorkspaceId, source: Option<RunId>) -> Result<Value> {
        match &self.0 {
            Backend::Remote(http) => {
                let mut path = format!("workspaces/{}/diff", id.as_str());
                if let Some(run) = source {
                    path.push_str("?source_run=");
                    path.push_str(run.as_str());
                }
                http.get(&path).await
            }
            Backend::Embedded(db) => {
                db.owner(move |store, _| Ok(workspace::diff(store, &id, source)?))
                    .await
            }
        }
    }
    pub async fn checkpoint(&self, id: WorkspaceId, request: Snapshot, key: &str) -> Result<Value> {
        match &self.0 {
            Backend::Remote(http) => {
                http.post(
                    &format!("workspaces/{}/checkpoint", id.as_str()),
                    &request,
                    key,
                )
                .await
            }
            Backend::Embedded(db) => {
                let key = key.to_owned();
                db.owner(move |store, _| Ok(workspace::checkpoint(store, &id, &request, &key)?))
                    .await
            }
        }
    }
    pub async fn restore(&self, id: WorkspaceId, request: Restore, key: &str) -> Result<Preview> {
        match &self.0 {
            Backend::Remote(http) => {
                http.post(
                    &format!("workspaces/{}/restore", id.as_str()),
                    &request,
                    key,
                )
                .await
            }
            Backend::Embedded(db) => {
                let key = key.to_owned();
                db.owner(move |store, _| Ok(workspace::restore(store, &id, &request, &key)?))
                    .await
            }
        }
    }
}
