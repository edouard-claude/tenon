//! Immutable effect payloads shared by planning, approval and dispatch.
#![forbid(unsafe_code)]

use tenon_protocol::json;

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tenon_core::{Counter, EffectId, PrincipalId, RunId, WorkspaceId};
use thiserror::Error;

static EFFECT_SCHEMA: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema = serde_json::from_str(include_str!(
        "../../../specification/schemas/effect.schema.json"
    ))
    .expect("embedded effect schema is valid JSON");
    jsonschema::options()
        .should_validate_formats(true)
        .build(&schema)
        .expect("embedded effect schema compiles")
});

#[derive(Debug, Error)]
pub enum SealError {
    #[error("effect exceeds the payload byte limit")]
    TooLarge,
    #[error("invalid effect JSON or typed identity")]
    Json(#[from] serde_json::Error),
    #[error("invalid effect at {0}")]
    Schema(String),
    #[error("unsafe workspace-relative path")]
    Path,
    #[error("process argument contains NUL")]
    Argument,
    #[error("effect expiry must be UTC")]
    Expiry,
    #[error("effect seal does not match")]
    Mismatch,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Idempotency {
    ReadOnly,
    IdempotentKey,
    Opaque,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Effect {
    pub version: u32,
    pub principal: PrincipalId,
    pub workspace_id: WorkspaceId,
    pub workspace_revision: String,
    pub run_id: RunId,
    pub generation: Counter,
    pub effect_id: EffectId,
    #[serde(flatten)]
    pub operation: Operation,
    pub adapter_id: String,
    pub adapter_revision: String,
    pub policy_revision: String,
    pub capabilities: Vec<String>,
    pub expires_at: String,
    pub idempotency: Idempotency,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "operation", content = "args", deny_unknown_fields)]
pub enum Operation {
    #[serde(rename = "inference.request")]
    Inference {
        model_profile: String,
        context_ref: String,
        toolset_revision: String,
        max_output_tokens: u32,
    },
    #[serde(rename = "workspace.read")]
    Read { path: String, max_bytes: u32 },
    #[serde(rename = "workspace.write")]
    Write {
        path: String,
        content_ref: String,
        expected_digest: Option<String>,
    },
    #[serde(rename = "process.run")]
    Process {
        command_id: String,
        argv: Vec<String>,
        cwd: String,
        timeout_ms: u32,
    },
    #[serde(rename = "mcp.invoke")]
    Mcp {
        connection_id: String,
        tool_name: String,
        descriptor_digest: String,
        input: Map<String, Value>,
    },
    #[serde(rename = "delegated.turn")]
    DelegatedTurn {
        backend_profile: String,
        input_ref: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },
    #[serde(rename = "plugin.invoke")]
    Plugin {
        component_digest: String,
        operation_id: String,
        input_ref: String,
    },
    #[serde(rename = "verifier.invoke")]
    Verifier {
        contract_revision: String,
        verifier_revision: String,
        candidate_ref: String,
        evidence_refs: Vec<String>,
    },
}

fn relative_path(path: &str, directory: bool) -> Result<String, SealError> {
    if path.starts_with('/') || path.contains('\0') || path.split('/').any(|part| part == "..") {
        return Err(SealError::Path);
    }
    let parts: Vec<_> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    match (parts.is_empty(), directory) {
        (true, true) => Ok(".".into()),
        (true, false) => Err(SealError::Path),
        (false, false) if path.ends_with('/') || path.ends_with("/.") => Err(SealError::Path),
        _ => Ok(parts.join("/")),
    }
}

#[derive(Debug)]
pub struct SealedEffect {
    effect: Effect,
    canonical: Vec<u8>,
    digest: String,
}

impl SealedEffect {
    /// Validates a host proposal using the same contract as an incoming JSON proposal.
    pub fn prepare(effect: &Effect, max_bytes: usize) -> Result<Self, SealError> {
        Self::prepare_json(&serde_json::to_vec(effect)?, max_bytes)
    }

    /// Checks shape, typed identities and path components before sealing normalized arguments.
    pub fn prepare_json(bytes: &[u8], max_bytes: usize) -> Result<Self, SealError> {
        if bytes.len() > max_bytes {
            return Err(SealError::TooLarge);
        }
        let value = json::parse_strict(bytes)?;
        if let Err(error) = EFFECT_SCHEMA.validate(&value) {
            return Err(SealError::Schema(error.instance_path().to_string()));
        }
        let mut effect: Effect = serde_json::from_value(value)?;
        if !effect.expires_at.ends_with(['Z', 'z']) && !effect.expires_at.ends_with("+00:00") {
            return Err(SealError::Expiry);
        }
        effect.capabilities.sort_unstable();
        match &mut effect.operation {
            Operation::Read { path, .. } | Operation::Write { path, .. } => {
                *path = relative_path(path, false)?
            }
            Operation::Process { cwd, argv, .. } => {
                *cwd = relative_path(cwd, true)?;
                if argv.iter().any(|argument| argument.contains('\0')) {
                    return Err(SealError::Argument);
                }
            }
            _ => {}
        }
        let canonical = json::canonical(&serde_json::to_value(&effect)?)?;
        if canonical.len() > max_bytes {
            return Err(SealError::TooLarge);
        }
        let digest = format!("{:x}", Sha256::digest(&canonical));
        Ok(Self {
            effect,
            canonical,
            digest,
        })
    }

    /// Reconstructs and checks payload identity. Dispatch must also check current authority.
    pub fn verify_json(
        bytes: &[u8],
        expected_digest: &str,
        max_bytes: usize,
    ) -> Result<Self, SealError> {
        let sealed = Self::prepare_json(bytes, max_bytes)?;
        if sealed.digest != expected_digest {
            return Err(SealError::Mismatch);
        }
        Ok(sealed)
    }

    pub fn effect(&self) -> &Effect {
        &self.effect
    }
    pub fn canonical(&self) -> &[u8] {
        &self.canonical
    }
    pub fn digest(&self) -> &str {
        &self.digest
    }
}
