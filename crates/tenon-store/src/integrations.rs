//! Owner mutations can select only a locally validated component or an explicitly approved MCP profile.
use crate::{
    Error, Store, mcp, plugins,
    resources::ResourceError,
    runs::{self, Authority, RunError},
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Registry {
    Plugins,
    Mcp,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct IntegrationSnapshot {
    pub revision: String,
    pub body: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileSelection {
    pub revision: String,
    pub enabled: bool,
}

#[derive(Clone, Serialize)]
pub enum Change {
    PluginRevision(String),
    PluginActivation(bool),
    McpProfile(ProfileSelection),
}
impl Change {
    /// The canonical manifest digest must match the revision recorded by the trusted installer.
    pub fn plugin_manifest(manifest: &Value) -> Result<Self, RunError> {
        Ok(Self::PluginRevision(runs::fingerprint(manifest)?))
    }
    pub fn registry(&self) -> Registry {
        match self {
            Self::McpProfile(_) => Registry::Mcp,
            _ => Registry::Plugins,
        }
    }
}

impl Store {
    pub fn integration_snapshot(
        &self,
        kind: Registry,
        id: &str,
    ) -> Result<IntegrationSnapshot, ResourceError> {
        if !mcp::name_ok(id) {
            return Err(RunError::Invalid("invalid integration name").into());
        }
        let (revision, body) = match kind {
            Registry::Plugins => {
                let status = self.plugin_status(id).map_err(|e| match e {
                    Error::UnknownPlugin => ResourceError::Run(RunError::NotFound),
                    other => other.into(),
                })?;
                (
                    runs::fingerprint(&(
                        id,
                        status.epoch,
                        &status.staged.revision,
                        status.active.map(|p| p.revision),
                    ))?,
                    self.public_plugin(id)?,
                )
            }
            Registry::Mcp => {
                let status = self
                    .mcp_connection(id)
                    .map_err(|e| match e {
                        Error::Invalid => ResourceError::Run(RunError::NotFound),
                        other => other.into(),
                    })?
                    .info;
                (
                    runs::fingerprint(&(
                        id,
                        &status.revision,
                        &status.epoch,
                        status.enabled,
                        &status.catalog_ref,
                    ))?,
                    self.public_mcp(id)?,
                )
            }
        };
        Ok(IntegrationSnapshot { revision, body })
    }

    pub fn mutate_integration(
        &mut self,
        id: &str,
        change: &Change,
        expected: Option<&str>,
        key: &str,
    ) -> Result<IntegrationSnapshot, ResourceError> {
        if !mcp::name_ok(id) {
            return Err(RunError::Invalid("invalid integration name").into());
        }
        let registry = change.registry();
        let path = match change {
            Change::PluginRevision(_) => format!("/v1/plugins/{id}"),
            Change::PluginActivation(_) => format!("/v1/plugins/{id}/activation"),
            Change::McpProfile(_) => format!("/v1/mcp/{id}"),
        };
        let auth = Authority::local(self)?;
        let hash = runs::fingerprint(&(&path, expected, change))?;
        let tx = Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        if let Some(saved) = runs::cached(&tx, &auth, &path, key, &hash)? {
            return Ok(saved);
        }
        let prior = match self.integration_snapshot(registry, id) {
            Ok(item) => Some(item.revision),
            Err(ResourceError::Run(RunError::NotFound)) => None,
            Err(other) => return Err(other),
        };
        if prior.as_deref() != expected {
            return Err(ResourceError::Precondition);
        }
        match change {
            Change::PluginRevision(revision) => {
                let validated: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM plugin_versions WHERE id=?1 AND revision=?2)",
                    params![id, revision],
                    |row| row.get(0),
                )?;
                if !validated {
                    return Err(RunError::Denied.into());
                }
                plugins::set_staged(&tx, id, revision)?;
            }
            Change::PluginActivation(enabled) => {
                if expected.is_none() {
                    return Err(ResourceError::Precondition);
                }
                let status = self.plugin_status(id)?;
                if *enabled && !status.staged.active {
                    plugins::activate(&tx, id, &status.staged.revision, true, Some(status.epoch))?;
                } else if !enabled && let Some(active) = status.active {
                    plugins::activate(&tx, id, &active.revision, false, Some(status.epoch))?;
                }
            }
            Change::McpProfile(profile) => {
                let canonical: String=tx.query_row("SELECT definition FROM mcp_approved_profiles WHERE name=?1 AND revision=?2",params![id,profile.revision],|r|r.get(0)).optional()?.ok_or(RunError::Denied)?;
                let unchanged:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM mcp_connections WHERE name=?1 AND revision=?2 AND enabled=?3)",params![id,profile.revision,profile.enabled],|r|r.get(0))?;
                if !unchanged {
                    mcp::set_connection(&tx, id, &canonical, &profile.revision, profile.enabled)?;
                }
            }
        }
        let reply = self.integration_snapshot(registry, id)?;
        runs::remember(&tx, &auth, &path, key, &hash, &reply)?;
        tx.commit()?;
        Ok(reply)
    }
}
