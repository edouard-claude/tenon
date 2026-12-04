use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::LazyLock,
};
use thiserror::Error;

static SCHEMA: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema = serde_json::from_str(include_str!(
        "../../../specification/schemas/config.schema.json"
    ))
    .expect("embedded configuration schema is JSON");
    jsonschema::options()
        .should_validate_formats(true)
        .build(&schema)
        .expect("embedded configuration schema compiles")
});

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("configuration exceeds 4 MiB")]
    Size,
    #[error("invalid TOML at byte {0}")]
    Syntax(usize),
    #[error("configuration violates schema at {0} ({1})")]
    Schema(String, String),
    #[error("endpoint and origin URLs cannot contain credentials, query strings or fragments")]
    SensitiveUrl,
    #[error("agent {0} references an unknown model profile")]
    Model(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Agent {
    pub model: String,
    pub instructions: String,
    pub limits: AgentLimits,
    #[serde(default)]
    pub tools: BTreeSet<String>,
    #[serde(default)]
    pub capabilities: BTreeSet<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct AgentLimits {
    pub max_turns: u32,
    pub max_tokens: u32,
    pub wall_seconds: u32,
    pub max_children: Option<u32>,
    pub max_effects: Option<u32>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Model {
    pub kind: Provider,
    pub model: String,
    pub endpoint: Option<String>,
    pub secret_ref: Option<String>,
    #[serde(default)]
    pub tools: bool,
    pub codex_executable: Option<PathBuf>,
    pub sandbox_profile: Option<String>,
}

impl Model {
    /// Resolve only the operator-selected process secret. The conventional OpenRouter
    /// variable is available exclusively to its official HTTPS origin and API prefix.
    pub fn inference_credential(&self) -> Option<String> {
        if !matches!(self.kind, Provider::Openrouter) {
            return None;
        }
        let key = self.secret_ref.as_deref()?;
        std::env::var(format!("TENON_SECRET_{}", key.to_ascii_uppercase()))
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                if key == "openrouter_api_key"
                    && self.endpoint.as_deref().map(|v| v.trim_end_matches('/'))
                        == Some("https://openrouter.ai/api/v1")
                {
                    std::env::var("OPENROUTER_API_KEY")
                        .ok()
                        .filter(|v| !v.is_empty())
                } else {
                    None
                }
            })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Mlx,
    Openrouter,
    Codex,
}

#[derive(Deserialize)]
pub struct Config {
    pub data_dir: Option<PathBuf>,
    pub agents: BTreeMap<String, Agent>,
    pub models: BTreeMap<String, Model>,
    #[serde(default)]
    pub server: Server,
    #[serde(default)]
    pub limits: Limits,
}

#[derive(Default, Deserialize)]
pub struct Server {
    pub bind: Option<String>,
    pub public_origin: Option<String>,
    pub mode: Option<String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key_ref: Option<String>,
}

#[derive(Default, Deserialize)]
pub struct Limits {
    pub max_runs: Option<u32>,
    pub max_queued: Option<u32>,
    pub max_input_bytes: Option<u32>,
    pub max_streams: Option<u32>,
}

pub struct ConfigRevision {
    raw: Value,
    path: PathBuf,
    config: Config,
    revision: String,
}

impl ConfigRevision {
    pub fn load(path: &Path) -> Result<Self, Error> {
        const MAX: usize = 4 * 1024 * 1024;
        let mut content = String::new();
        File::open(path)?
            .take(MAX as u64 + 1)
            .read_to_string(&mut content)?;
        if content.len() > MAX {
            return Err(Error::Size);
        }
        let raw: Value =
            toml::from_str(&content).map_err(|e| Error::Syntax(e.span().map_or(0, |s| s.start)))?;
        Self::from_document(path, raw)
    }
    pub(crate) fn from_document(path: &Path, raw: Value) -> Result<Self, Error> {
        if let Err(e) = SCHEMA.validate(&raw) {
            return Err(Error::Schema(
                e.instance_path().to_string(),
                e.schema_path().to_string(),
            ));
        }
        let revision = format!("{:x}", Sha256::digest(serde_jcs::to_vec(&raw)?));
        let mut config: Config = serde_json::from_value(raw.clone())?;
        for endpoint in config
            .models
            .values()
            .filter_map(|m| m.endpoint.as_deref())
            .chain(config.server.public_origin.as_deref())
        {
            if url::Url::parse(endpoint).is_ok_and(|url| {
                !url.username().is_empty()
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
            }) {
                return Err(Error::SensitiveUrl);
            }
        }
        for (id, agent) in &config.agents {
            if !config.models.contains_key(&agent.model) {
                return Err(Error::Model(id.clone()));
            }
        }
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        if let Some(dir) = &mut config.data_dir {
            *dir = base.join(&*dir);
        }
        if let Some(cert) = &mut config.server.tls_cert {
            *cert = base.join(&*cert);
        }
        for model in config.models.values_mut() {
            if let Some(binary) = &mut model.codex_executable
                && binary.components().count() > 1
            {
                *binary = base.join(&*binary);
            }
        }
        Ok(Self {
            raw,
            path: std::path::absolute(path)?,
            config,
            revision,
        })
    }

    pub fn document(&self) -> &Value {
        &self.raw
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn config(&self) -> &Config {
        &self.config
    }
    pub fn revision(&self) -> &str {
        &self.revision
    }
}
