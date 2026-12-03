//! Explicit local-owner approval for installed, capability-free WIT tools.
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant, SystemTime},
};
use tenon_core::{Counter, WorkspaceId};
use tenon_effects::{Effect, Idempotency, Operation, SealError, SealedEffect};
use tenon_plugin::{Denied, Gate, Limits, Plugin};
use tenon_protocol::json;
use tenon_store::{Store, plugin_effects::Step};
use thiserror::Error;

pub const CEILING: Limits = Limits {
    fuel: 50_000_000,
    memory_bytes: 64 << 20,
    timeout_ms: 10_000,
    max_output_bytes: 1 << 20,
};
const MAX_INPUT: usize = 1 << 20;
const MAX_SEAL: usize = 8192;

#[derive(Debug, Error)]
pub enum Error {
    #[error("local tool proposal or lifetime is invalid")]
    Proposal,
    #[error("tool execution requires a current explicit owner grant")]
    Denied,
    #[error("previous tool dispatch has an unknown outcome")]
    Unknown,
    #[error("guest execution failed; receipt {0}")]
    Guest(String),
    #[error(transparent)]
    Store(#[from] tenon_store::Error),
    #[error(transparent)]
    Plugin(#[from] tenon_plugin::Error),
    #[error(transparent)]
    Seal(#[from] SealError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
struct NoServices;
impl Gate for NoServices {
    fn invoke(&mut self, _: &str, _: Value, _: Instant) -> Result<Value, Denied> {
        Err(Denied)
    }
}
fn load(store: &Store, id: &str, revision: &str) -> Result<Plugin, Error> {
    let installed = store.plugin_revision(id, Some(revision))?;
    if !installed.active {
        return Err(Error::Denied);
    }
    let manifest = store.read_artifact(revision)?;
    let bytes = store.read_artifact(&installed.component_digest)?;
    let plugin = Plugin::stage(&manifest, &bytes, CEILING)?;
    if plugin.id() != id
        || plugin.digest() != installed.component_digest
        || plugin.version() != installed.version
    {
        return Err(Error::Denied);
    }
    Ok(plugin)
}

pub struct Proposal<'a> {
    pub workspace: &'a WorkspaceId,
    pub plugin: &'a str,
    pub revision: &'a str,
    pub operation: &'a str,
    pub input: &'a [u8],
    pub ttl_seconds: u32,
}
pub fn prepare(store: &mut Store, p: Proposal<'_>) -> Result<Value, Error> {
    prepare_for(store, p, None)
}
pub(crate) struct NodeOwner<'a> {
    pub run: &'a tenon_core::RunId,
    pub generation: Counter,
    pub revision: &'a str,
    pub node: &'a str,
    pub ordinal: u8,
}
pub(crate) fn prepare_for(
    store: &mut Store,
    p: Proposal<'_>,
    parent: Option<NodeOwner<'_>>,
) -> Result<Value, Error> {
    if p.input.len() > MAX_INPUT || !(1..=3600).contains(&p.ttl_seconds) {
        return Err(Error::Proposal);
    }
    let input = json::parse_strict(p.input)?;
    let plugin = load(store, p.plugin, p.revision)?;
    let limits = plugin.check_local_tool(p.operation, &input)?;
    let principal = store.owner_id()?;
    let workspace = store.open_workspace_root(p.workspace)?.0;
    let input_ref = store
        .put_artifact("application/json", &json::canonical(&input)?)?
        .digest;
    let expires = SystemTime::now()
        .checked_add(Duration::from_secs(p.ttl_seconds.into()))
        .ok_or(Error::Proposal)?;
    let effect = Effect {
        version: 1,
        principal,
        workspace_id: workspace.id,
        workspace_revision: workspace.revision,
        run_id: match &parent {
            Some(node) => node.run.clone(),
            None => format!("run_{}", ulid::Ulid::new())
                .parse()
                .map_err(|_| Error::Proposal)?,
        },
        generation: match &parent {
            Some(node) => node.generation,
            None => Counter::default().next().ok_or(Error::Proposal)?,
        },
        effect_id: format!("fx_{}", ulid::Ulid::new())
            .parse()
            .map_err(|_| Error::Proposal)?,
        operation: Operation::Plugin {
            component_digest: plugin.digest().into(),
            operation_id: p.operation.into(),
            input_ref,
        },
        adapter_id: p.plugin.into(),
        adapter_revision: p.revision.into(),
        policy_revision: store.plugin_policy_revision(p.plugin, p.revision)?,
        capabilities: vec![],
        expires_at: DateTime::<Utc>::from(expires).to_rfc3339_opts(SecondsFormat::Millis, true),
        idempotency: Idempotency::Opaque,
    };
    let seal = SealedEffect::prepare(&effect, MAX_SEAL)?;
    store.put_artifact("application/json", seal.canonical())?;
    let step = match parent {
        Some(n) => Step::PrepareNode {
            node: n.node,
            ordinal: n.ordinal,
            workflow_revision: n.revision,
        },
        None => Step::Prepare,
    };
    store.plugin_step(&seal, step)?;
    Ok(
        json!({"seal":seal.digest(),"effect":effect,"input":input,"limits":limits,"state":"awaiting_approval"}),
    )
}
fn read_seal(store: &Store, digest: &str) -> Result<SealedEffect, Error> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(Error::Proposal);
    }
    let seal = SealedEffect::verify_json(&store.read_artifact(digest)?, digest, MAX_SEAL)?;
    if seal.effect().principal != store.owner_id()?
        || !matches!(seal.effect().operation, Operation::Plugin { .. })
    {
        return Err(Error::Denied);
    }
    Ok(seal)
}
pub enum Decision {
    Grant,
    Deny,
    Revoke,
}
pub fn decide(store: &mut Store, digest: &str, decision: Decision) -> Result<Value, Error> {
    let seal = read_seal(store, digest)?;
    let step = match decision {
        Decision::Grant => Step::Grant,
        Decision::Deny => Step::Deny,
        Decision::Revoke => Step::Revoke,
    };
    store.plugin_step(&seal, step)?;
    Ok(store.plugin_effect_state(&seal)?)
}
pub fn status(store: &mut Store, digest: &str) -> Result<Value, Error> {
    let seal = read_seal(store, digest)?;
    store.recover_plugin_claim(&seal)?;
    let state = store.plugin_effect_state(&seal)?;
    let receipt = state["receipt_ref"]
        .as_str()
        .map(|r| -> Result<Value, Error> { Ok(json::parse_strict(&store.read_artifact(r)?)?) })
        .transpose()?;
    let e = seal.effect();
    let Operation::Plugin { input_ref, .. } = &e.operation else {
        return Err(Error::Denied);
    };
    let input = json::parse_strict(&store.read_artifact(input_ref)?)?;
    let manifest = json::parse_strict(&store.read_artifact(&e.adapter_revision)?)?;
    Ok(
        json!({"effect":e, "input":input, "limits":manifest["limits"], "transition":state, "receipt":receipt}),
    )
}
pub fn dispatch(store: &mut Store, digest: &str) -> Result<Value, Error> {
    dispatch_for(store, digest, None)
}
pub(crate) fn close_pending(store: &mut Store, digest: &str) -> Result<(), Error> {
    let seal = read_seal(store, digest)?;
    Ok(store.plugin_step(&seal, Step::CloseNode)?)
}
pub(crate) fn dispatch_for(
    store: &mut Store,
    digest: &str,
    node: Option<(&str, u8, std::time::Instant)>,
) -> Result<Value, Error> {
    dispatch_inner(store, digest, node, false)
}
pub(crate) fn dispatch_native(store: &mut Store, digest: &str) -> Result<Value, Error> {
    dispatch_inner(store, digest, None, true)
}
fn dispatch_inner(
    store: &mut Store,
    digest: &str,
    node: Option<(&str, u8, Instant)>,
    native: bool,
) -> Result<Value, Error> {
    let seal = read_seal(store, digest)?;
    if native != store.native_tool_context(&seal)?.is_some() {
        return Err(Error::Denied);
    }
    if !native {
        store.recover_plugin_claim(&seal)?;
    }
    let state = store.plugin_effect_state(&seal)?;
    match state["to"].as_str() {
        Some("unknown") => return Err(Error::Unknown),
        Some("authorized") if !native => {}
        Some("intent_recorded") if native => {}
        _ => return Err(Error::Denied),
    }
    let e = seal.effect();
    let Operation::Plugin {
        input_ref,
        operation_id,
        component_digest,
    } = &e.operation
    else {
        return Err(Error::Denied);
    };
    let mut plugin = load(store, &e.adapter_id, &e.adapter_revision)?;
    if plugin.digest() != component_digest {
        return Err(Error::Denied);
    }
    let input = json::parse_strict(&store.read_artifact(input_ref)?)?;
    let limits = plugin.check_local_tool(operation_id, &input)?;
    if let Some((_, _, deadline)) = node
        && deadline.saturating_duration_since(Instant::now())
            < Duration::from_millis(limits.timeout_ms)
    {
        return Err(Error::Denied);
    }
    if native {
        let expires = DateTime::parse_from_rfc3339(&e.expires_at).map_err(|_| Error::Denied)?;
        let left = (expires.with_timezone(&Utc) - DateTime::<Utc>::from(SystemTime::now()))
            .to_std()
            .unwrap_or_default();
        if !crate::chat::write::installed_authorized(store, &seal)
            || left < Duration::from_millis(limits.timeout_ms)
        {
            return Err(Error::Denied);
        }
    }
    let claim = match node {
        Some((node, ordinal, _)) => Step::ClaimNode { node, ordinal },
        None if native => Step::NativeClaim,
        None => Step::Claim,
    };
    store.plugin_step(&seal, claim)?;
    plugin.activate();
    let result = plugin.invoke(operation_id, &input, &BTreeSet::new(), Box::new(NoServices));
    persist_result(store, &seal, result).map_err(|err| match err {
        Error::Guest(_) => err,
        // The execution took place, but durable evidence of its outcome is incomplete.
        _ => Error::Unknown,
    })
}

fn persist_result(
    store: &mut Store,
    seal: &SealedEffect,
    result: Result<Value, tenon_plugin::Error>,
) -> Result<Value, Error> {
    let e = seal.effect();
    let (output, reason) = match result {
        Ok(value) => (Some(value), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let output_ref = match &output {
        Some(value) => Some(
            store
                .put_artifact("application/json", &json::canonical(value)?)?
                .digest,
        ),
        None => None,
    };
    let disposition = if output.is_some() {
        "succeeded"
    } else {
        "failed"
    };
    let mut receipt = json!({
        "version": 1,
        "run_id": e.run_id,
        "generation": e.generation,
        "effect_id": e.effect_id,
        "principal": e.principal,
        "workspace_id": e.workspace_id,
        "workspace_revision": e.workspace_revision,
        "seal": seal.digest(),
        "operation": e.operation,
        "adapter_revision": e.adapter_revision,
        "policy_revision": e.policy_revision,
        "disposition": disposition,
        "output_ref": output_ref,
        "reason": reason,
        "observed_at": DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true)
    });
    store.link_native_tool_receipt(seal, &mut receipt)?;
    let artifact = store.put_artifact("application/json", &json::canonical(&receipt)?)?;
    match output {
        Some(output) => {
            store.plugin_step(seal, Step::Succeeded(&artifact.digest))?;
            Ok(json!({"receipt_ref":artifact.digest, "receipt":receipt, "output":output}))
        }
        None => {
            store.plugin_step(seal, Step::Failed(&artifact.digest))?;
            Err(Error::Guest(artifact.digest))
        }
    }
}

pub use tenon_store::plugin_effects::{ApprovalChoice, ApproveRequest};

pub fn pending_approval(
    store: &mut Store,
    id: &tenon_core::RunId,
) -> Result<Option<Value>, tenon_store::runs::RunError> {
    use tenon_store::runs::{Authority, RunError};
    let view = store.run_view(&Authority::local(store)?, id)?;
    let (seal, input, limits) = if let Some(digest) = store.pending_plugin_seal(id)? {
        let seal = read_seal(store, &digest).map_err(|_| RunError::Denied)?;
        let details = status(store, &digest).map_err(|_| RunError::Unavailable)?;
        (seal, details["input"].clone(), details["limits"].clone())
    } else if let Some(digest) = store.pending_command_seal(id)? {
        let seal = crate::process::read(store, &digest).map_err(|_| RunError::Denied)?;
        let input =
            serde_json::to_value(&seal.effect().operation).map_err(|_| RunError::Unavailable)?;
        let profile: Value =
            serde_json::from_slice(&store.read_artifact(&seal.effect().adapter_revision)?)
                .map_err(|_| RunError::Unavailable)?;
        let scope: Value =
            serde_json::from_slice(&store.read_artifact(&seal.effect().policy_revision)?)
                .map_err(|_| RunError::Unavailable)?;
        (seal, input, json!({"profile":profile,"scope":scope}))
    } else if let Some(digest) = store.pending_delegation_seal(id)? {
        let seal = crate::delegation::read(store, &digest).map_err(|_| RunError::Denied)?;
        let Operation::DelegatedTurn { input_ref, .. } = &seal.effect().operation else {
            return Err(RunError::Denied);
        };
        let prompt = String::from_utf8(store.read_artifact(input_ref)?)
            .map_err(|_| RunError::Unavailable)?;
        let policy: Value =
            serde_json::from_slice(&store.read_artifact(&seal.effect().policy_revision)?)
                .map_err(|_| RunError::Unavailable)?;
        (seal, Value::String(prompt), policy)
    } else if let Some(digest) = store.pending_keyed_seal(id)? {
        let seal = crate::keyed_admission::read(store, &digest)?;
        let (key, body) = tenon_store::keyed::request(&seal)?;
        (
            seal,
            serde_json::to_value(body)?,
            json!({"destination":"local /v1/runs","retention_seconds":86400,"idempotency_key":key}),
        )
    } else if let Some(digest) = store.pending_mcp_seal(id)? {
        let seal = crate::mcp_tools::read_seal(store, &digest).map_err(|_| RunError::Denied)?;
        let Operation::Mcp { input, .. } = &seal.effect().operation else {
            return Err(RunError::Denied);
        };
        let input = Value::Object(input.clone());
        let limits = tenon_mcp::Limits::default();
        (
            seal,
            input,
            json!({"frame_bytes":limits.frame_bytes,"request_timeout_ms":limits.timeout.as_millis() as u64}),
        )
    } else if let Some(digest) = store.pending_native_write(id)? {
        let seal = crate::chat::write::read_review(store, &digest).map_err(|_| RunError::Denied)?;
        let (input, limits) = match &seal.effect().operation {
            Operation::Write {
                path,
                content_ref,
                expected_digest,
            } => {
                let content = String::from_utf8(store.read_artifact(content_ref)?)
                    .map_err(|_| RunError::Unavailable)?;
                (
                    json!({"path":path,"expected_digest":expected_digest,"content":content,"content_ref":content_ref}),
                    json!({"max_bytes":16384}),
                )
            }
            Operation::Plugin { input_ref, .. } => {
                let manifest: Value =
                    serde_json::from_slice(&store.read_artifact(&seal.effect().adapter_revision)?)?;
                (
                    serde_json::from_slice(&store.read_artifact(input_ref)?)?,
                    manifest["limits"].clone(),
                )
            }
            Operation::Mcp { input, .. } => {
                let l = tenon_mcp::Limits::default();
                (
                    Value::Object(input.clone()),
                    json!({"frame_bytes":l.frame_bytes,"request_timeout_ms":l.timeout.as_millis() as u64}),
                )
            }
            _ => return Err(RunError::Denied),
        };
        (seal, input, limits)
    } else {
        return Ok(None);
    };
    if &seal.effect().run_id != id {
        return Err(RunError::Denied);
    }
    Ok(Some(
        json!({"approval_id":tenon_store::plugin_effects::approval_id(&seal),"expected_seq":view.last_seq,"seal":seal.digest(),"effect":seal.effect(),"input":input,"limits":limits}),
    ))
}
pub fn decide_run(
    store: &mut Store,
    id: &tenon_core::RunId,
    request: &ApproveRequest,
    key: &str,
) -> Result<tenon_store::runs::RunView, tenon_store::runs::RunError> {
    if let Ok(seal) = crate::chat::write::read_review(store, &request.seal) {
        return store.decide_native_write(id, &seal, request, key);
    }
    let seal = read_seal(store, &request.seal)
        .or_else(|_| crate::keyed_admission::read(store, &request.seal).map_err(|_| Error::Denied))
        .or_else(|_| crate::mcp_tools::read_seal(store, &request.seal).map_err(|_| Error::Denied))
        .or_else(|_| crate::process::read(store, &request.seal).map_err(|_| Error::Denied))
        .or_else(|_| crate::delegation::read(store, &request.seal).map_err(|_| Error::Denied))
        .map_err(|_| tenon_store::runs::RunError::Denied)?;
    store.approve_plugin_run(id, &seal, request, key)
}
