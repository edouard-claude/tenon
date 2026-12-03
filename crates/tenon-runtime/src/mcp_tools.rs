//! Explicit single-use owner grants for one registered upstream tool and exact arguments.
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, SystemTime},
};
use tenon_core::{Counter, WorkspaceId};
use tenon_effects::{Effect, Idempotency, Operation, SealedEffect};
use tenon_mcp::{
    Connection, Limits, Peer, RemoteTool,
    http::{HttpConnection, HttpPeer},
};
use tenon_protocol::json;
use tenon_store::{Store, mcp::Definition, plugin_effects::Step};
use thiserror::Error;

use tenon_store::mcp::MAX_SEAL_BYTES;
#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid MCP proposal, descriptor or tool arguments")]
    Invalid,
    #[error("MCP operation requires a current owner grant")]
    Denied,
    #[error("MCP call was not sent")]
    Unsent,
    #[error("MCP call returned an error result")]
    Failed,
    #[error("MCP dispatch outcome unknown")]
    Unknown,
    #[error("MCP peer unavailable")]
    Transport,
    #[error("MCP effect store unavailable")]
    Store(#[from] tenon_store::Error),
    #[error("invalid MCP proposal encoding")]
    Json(#[from] serde_json::Error),
}
impl Error {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Invalid | Self::Json(_) => 2,
            Self::Denied | Self::Unsent | Self::Store(tenon_store::Error::Stale) => 3,
            Self::Unknown => 5,
            _ => 4,
        }
    }
}
enum Upstream {
    Stdio {
        peer: Peer,
        _working_directory: tempfile::TempDir,
    },
    Http(HttpPeer),
}
impl Upstream {
    async fn connect(name: &str, definition: Definition) -> Result<Self, Error> {
        let limits = Limits::default();
        match definition {
            Definition::Stdio { command, args } => {
                let cwd = tempfile::tempdir().map_err(|_| Error::Transport)?;
                let peer = Peer::connect(Connection {
                    name: name.into(),
                    executable: command.into(),
                    cwd: cwd.path().into(),
                    args: args.into_iter().map(Into::into).collect(),
                    environment: BTreeMap::new(),
                    limits,
                })
                .await
                .map_err(|_| Error::Transport)?;
                Ok(Self::Stdio {
                    peer,
                    _working_directory: cwd,
                })
            }
            Definition::StreamableHttp { url, secret_ref } => {
                let bearer = match secret_ref {
                    Some(r) => std::env::var(format!("TENON_SECRET_{}", r.to_ascii_uppercase()))
                        .ok()
                        .filter(|s| !s.is_empty())
                        .ok_or(Error::Denied)?,
                    None => String::new(),
                };
                let peer = HttpPeer::connect(HttpConnection {
                    name: name.into(),
                    endpoint: url.parse().map_err(|_| Error::Invalid)?,
                    bearer,
                    limits,
                })
                .await
                .map_err(|_| Error::Transport)?;
                Ok(Self::Http(peer))
            }
        }
    }
    async fn discover(&mut self) -> Result<&BTreeMap<String, RemoteTool>, tenon_mcp::Error> {
        match self {
            Self::Stdio { peer, .. } => peer.discover().await,
            Self::Http(p) => p.discover().await,
        }
    }
    async fn shutdown(&mut self) -> Result<(), tenon_mcp::Error> {
        match self {
            Self::Stdio { peer, .. } => peer.shutdown().await,
            Self::Http(p) => p.shutdown().await,
        }
    }
}
fn catalog(entries: &BTreeMap<String, RemoteTool>) -> Value {
    let tools = entries
        .values()
        .map(|tool| {
            json!({
                "name": tool.qualified_name,
                "revision": tool.revision,
                "descriptor": tool.descriptor
            })
        })
        .collect();
    Value::Array(tools)
}
pub async fn discover(name: &str, definition: Definition) -> Result<Value, Error> {
    let mut peer = Upstream::connect(name, definition).await?;
    let result = peer.discover().await.map(catalog);
    let closed = peer.shutdown().await;
    let tools = result.map_err(|_| Error::Transport)?;
    closed.map_err(|_| Error::Transport)?;
    Ok(tools)
}
pub fn prepare(
    db: &mut Store,
    workspace: &WorkspaceId,
    connection: &str,
    tool: &str,
    bytes: &[u8],
    ttl: u32,
) -> Result<Value, Error> {
    if bytes.len() > 64 * 1024 || !(1..=3600).contains(&ttl) {
        return Err(Error::Invalid);
    }
    let input = json::parse_strict(bytes)?;
    let Value::Object(args) = &input else {
        return Err(Error::Invalid);
    };
    let registered = db.mcp_connection(connection)?.info;
    let cat = db.mcp_catalog(connection)?;
    let qualified = format!("{connection}:{tool}");
    let descriptor = cat["tools"]
        .as_array()
        .and_then(|a| {
            a.iter()
                .find(|v| v["name"] == qualified && v["descriptor"]["name"] == tool)
        })
        .ok_or(Error::Invalid)?;
    if !jsonschema::validator_for(&descriptor["descriptor"]["inputSchema"])
        .map_err(|_| Error::Invalid)?
        .is_valid(&input)
    {
        return Err(Error::Invalid);
    }
    let root = db.open_workspace_root(workspace)?.0;
    let effect = Effect {
        version: 1,
        principal: db.owner_id()?,
        workspace_id: root.id,
        workspace_revision: root.revision,
        run_id: format!("run_{}", ulid::Ulid::new())
            .parse()
            .map_err(|_| Error::Invalid)?,
        effect_id: format!("fx_{}", ulid::Ulid::new())
            .parse()
            .map_err(|_| Error::Invalid)?,
        generation: Counter::default().next().ok_or(Error::Invalid)?,
        operation: Operation::Mcp {
            connection_id: connection.into(),
            tool_name: tool.into(),
            descriptor_digest: descriptor["revision"]
                .as_str()
                .ok_or(Error::Invalid)?
                .into(),
            input: args.clone(),
        },
        adapter_id: connection.into(),
        adapter_revision: registered.revision,
        policy_revision: registered.catalog_ref.ok_or(Error::Denied)?,
        capabilities: vec!["mcp_invoke".into()],
        expires_at: timestamp(SystemTime::now() + Duration::from_secs(ttl.into())),
        idempotency: Idempotency::Opaque,
    };
    let seal = SealedEffect::prepare(&effect, MAX_SEAL_BYTES).map_err(|_| Error::Invalid)?;
    db.put_artifact("application/json", seal.canonical())?;
    db.plugin_step(&seal, Step::Prepare)?;
    Ok(json!({"seal":seal.digest(),"effect":effect,"state":"awaiting_approval"}))
}
fn timestamp(time: SystemTime) -> String {
    DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Millis, true)
}
pub(crate) fn read_seal(db: &Store, digest: &str) -> Result<SealedEffect, Error> {
    let seal = SealedEffect::verify_json(&db.read_artifact(digest)?, digest, MAX_SEAL_BYTES)
        .map_err(|_| Error::Invalid)?;
    if seal.effect().idempotency != Idempotency::Opaque
        || seal.effect().principal != db.owner_id()?
        || !matches!(seal.effect().operation, Operation::Mcp { .. })
    {
        return Err(Error::Denied);
    }
    Ok(seal)
}
pub fn decide(
    db: &mut Store,
    digest: &str,
    decision: super::plugin_tools::Decision,
) -> Result<Value, Error> {
    use super::plugin_tools::Decision::*;
    let seal = read_seal(db, digest)?;
    db.plugin_step(
        &seal,
        match decision {
            Grant => Step::Grant,
            Deny => Step::Deny,
            Revoke => Step::Revoke,
        },
    )?;
    Ok(db.plugin_effect_state(&seal)?)
}
pub fn status(db: &Store, digest: &str) -> Result<Value, Error> {
    let seal = read_seal(db, digest)?;
    let transition = db.plugin_effect_state(&seal)?;
    let receipt = transition["receipt_ref"]
        .as_str()
        .map(|r| -> Result<Value, Error> { Ok(json::parse_strict(&db.read_artifact(r)?)?) })
        .transpose()?;
    Ok(json!({"effect":seal.effect(),"transition":transition,"receipt":receipt}))
}
#[derive(Clone, Copy)]
enum Disposition {
    Succeeded,
    Failed,
    Unknown,
    Unsent,
}
fn settle(
    db: &mut Store,
    seal: &SealedEffect,
    outcome: Disposition,
    output: Option<Value>,
) -> Result<Value, Error> {
    let disposition = match outcome {
        Disposition::Succeeded => "succeeded",
        Disposition::Failed => "failed",
        Disposition::Unknown => "unknown",
        Disposition::Unsent => "unsent",
    };
    let output_ref = output
        .as_ref()
        .map(|v| -> Result<String, Error> {
            Ok(db
                .put_artifact("application/json", &json::canonical(v)?)?
                .digest)
        })
        .transpose()?;
    let mut receipt = tenon_store::mcp::receipt(
        seal,
        disposition,
        output_ref.as_deref(),
        &timestamp(SystemTime::now()),
    );
    db.link_native_tool_receipt(seal, &mut receipt)?;
    let receipt_ref = db
        .put_artifact("application/json", &json::canonical(&receipt)?)?
        .digest;
    db.plugin_step(
        seal,
        match outcome {
            Disposition::Succeeded => Step::Succeeded(&receipt_ref),
            Disposition::Failed => Step::Failed(&receipt_ref),
            Disposition::Unknown => Step::Unknown(&receipt_ref),
            Disposition::Unsent => Step::Unsent(&receipt_ref),
        },
    )?;
    Ok(json!({"receipt_ref":receipt_ref,"receipt":receipt,"output":output}))
}
/// Call only when the supervisor has opened the exclusive home and has no live dispatches.
pub fn recover_abandoned_dispatch(db: &mut Store, digest: &str) -> Result<(), Error> {
    let seal = read_seal(db, digest)?;
    if db.plugin_effect_state(&seal)?["to"] == "dispatching" {
        settle(db, &seal, Disposition::Unknown, None)?;
    }
    Ok(())
}
pub async fn dispatch(store: &Mutex<Store>, digest: &str) -> Result<Value, Error> {
    dispatch_inner(store, digest, false).await
}
pub(crate) async fn dispatch_native(store: &Mutex<Store>, digest: &str) -> Result<Value, Error> {
    dispatch_inner(store, digest, true).await
}
fn check_native(store: &Store, seal: &SealedEffect, native: bool) -> Result<(), Error> {
    if native && !crate::chat::write::installed_authorized(store, seal) {
        return Err(Error::Denied);
    }
    Ok(())
}
async fn dispatch_inner(store: &Mutex<Store>, digest: &str, native: bool) -> Result<Value, Error> {
    let db = || store.lock().map_err(|_| Error::Denied);
    let (seal, registered) = {
        let db = db()?;
        let seal = read_seal(&db, digest)?;
        if native != db.native_tool_context(&seal)?.is_some() {
            return Err(Error::Denied);
        }
        match db.plugin_effect_state(&seal)?["to"].as_str() {
            Some("authorized") if !native => {}
            Some("intent_recorded") if native => {}
            Some("unknown" | "dispatching") => return Err(Error::Unknown),
            _ => return Err(Error::Denied),
        }
        let registered = db.mcp_connection(&seal.effect().adapter_id)?;
        (seal, registered)
    };
    let e = seal.effect();
    let Operation::Mcp {
        connection_id,
        tool_name,
        descriptor_digest,
        input,
    } = &e.operation
    else {
        return Err(Error::Denied);
    };
    let mut claimed = false;
    let mut active_peer = None;
    let attempt = async {
        check_native(&*db()?, &seal, native)?;
        if !registered.info.enabled
            || registered.info.catalog_ref.as_deref() != Some(&e.policy_revision)
            || registered.info.revision != e.adapter_revision
            || e.expires_at <= timestamp(SystemTime::now())
        {
            return Err(Error::Denied);
        }
        let peer =
            active_peer.insert(Upstream::connect(connection_id, registered.definition).await?);
        let qualified = format!("{connection_id}:{tool_name}");
        let observe = |entries: &BTreeMap<String, RemoteTool>| {
            let updated = db()
                .and_then(|mut db| Ok(db.mcp_publish(&registered.info, &catalog(entries))?))
                .map_err(|_| tenon_mcp::Error::StaleDescriptor)?;
            if updated.catalog_ref.as_ref() != Some(&e.policy_revision) {
                return Err(tenon_mcp::Error::StaleDescriptor);
            }
            Ok(())
        };
        let claim = || {
            db().and_then(|mut db| {
                check_native(&db, &seal, native)?;
                Ok(db.plugin_step(
                    &seal,
                    if native {
                        Step::NativeClaim
                    } else {
                        Step::Claim
                    },
                )?)
            })
            .map_err(|_| tenon_mcp::Error::StaleDescriptor)?;
            claimed = true;
            Ok(())
        };
        let (cancel, signal) = tokio::sync::oneshot::channel();
        let call = async {
            match peer {
                Upstream::Http(p) => {
                    p.call_with_claim(
                        &qualified,
                        descriptor_digest,
                        input.clone(),
                        Some(signal),
                        observe,
                        claim,
                    )
                    .await
                }
                Upstream::Stdio { peer: p, .. } => {
                    p.call_with_claim(
                        &qualified,
                        descriptor_digest,
                        input.clone(),
                        Some(signal),
                        observe,
                        claim,
                    )
                    .await
                }
            }
        };
        tokio::pin!(call);
        let cancelled = async {
            loop {
                let current = db().and_then(|db| {
                    check_native(&db, &seal, native)?;
                    Ok(db.run_projection(&e.run_id)?)
                });
                if !current.is_ok_and(|p| {
                    p.attempt_active && !p.cancel_requested && p.generation == e.generation
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        let result = tokio::select! {
            r=&mut call=>r,
            _=cancelled=>{let _=cancel.send(());call.await}
        };
        result.map_err(|err| match err {
            tenon_mcp::Error::StaleDescriptor
            | tenon_mcp::Error::Arguments
            | tenon_mcp::Error::Cancelled => Error::Denied,
            _ => Error::Transport,
        })
    }
    .await;
    let transport_failure = matches!(&attempt, Err(Error::Transport));
    let (outcome, output) = match attempt {
        Ok(output) if output["isError"] == true => (Disposition::Failed, Some(output)),
        Ok(output) => (Disposition::Succeeded, Some(output)),
        Err(_) if claimed => (Disposition::Unknown, None),
        Err(_) => (Disposition::Unsent, None),
    };
    let receipt = settle(&mut *db()?, &seal, outcome, output)
        .map_err(|err| if claimed { Error::Unknown } else { err });
    if let Some(mut peer) = active_peer {
        let _ = peer.shutdown().await;
    }
    let receipt = receipt?;
    match outcome {
        Disposition::Succeeded => Ok(receipt),
        Disposition::Failed => Err(Error::Failed),
        Disposition::Unknown => Err(Error::Unknown),
        Disposition::Unsent if transport_failure => Err(Error::Transport),
        Disposition::Unsent => Err(Error::Unsent),
    }
}
