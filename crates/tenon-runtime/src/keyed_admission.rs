//! Sealed calls to the first-party idempotent admission service in this Tenon home.
use crate::config::ConfigRevision;
use crate::runs::{Authority, RunError, RunService, StartRun};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime};
use tenon_core::{Counter, WorkspaceId};
use tenon_effects::{Effect, Idempotency, Operation, SealedEffect};
use tenon_store::{Store, keyed, plugin_effects::Step};

pub fn read(db: &Store, digest: &str) -> Result<SealedEffect, RunError> {
    let seal = SealedEffect::verify_json(
        &db.read_artifact_with_limit(digest, tenon_store::mcp::MAX_SEAL_BYTES as u32)?
            .ok_or(RunError::TooLarge)?,
        digest,
        tenon_store::mcp::MAX_SEAL_BYTES,
    )
    .map_err(|_| RunError::Invalid("invalid keyed admission seal"))?;
    if !keyed::is_local(&seal) || seal.effect().principal != db.owner_id()? {
        return Err(RunError::Denied);
    }
    Ok(seal)
}

pub fn prepare(
    db: &mut Store,
    cfg: &ConfigRevision,
    workspace: &WorkspaceId,
    body: StartRun,
    ttl: u32,
) -> Result<Value, RunError> {
    if !(1..=3600).contains(&ttl)
        || !cfg.config().agents.contains_key(&body.agent)
        || body.contract_revision.is_some()
        || body.input.is_empty()
        || body.input.len() > cfg.config().limits.max_input_bytes.unwrap_or(1 << 20) as usize
    {
        return Err(RunError::Invalid("invalid admission or grant expiry"));
    }
    let ws = db.open_workspace_root(workspace)?.0;
    let mut input = serde_json::to_value(&body)?
        .as_object()
        .cloned()
        .ok_or(RunError::Invalid("invalid admission"))?;
    let effect_id: tenon_core::EffectId = format!("fx_{}", ulid::Ulid::new())
        .parse()
        .map_err(|_| RunError::Invalid("invalid effect id"))?;
    input.insert(
        "idempotency_key".into(),
        json!(format!("tenon-keyed-{}", effect_id.as_str())),
    );
    let e = Effect {
        version: 1,
        principal: db.owner_id()?,
        workspace_id: ws.id,
        workspace_revision: ws.revision,
        run_id: format!("run_{}", ulid::Ulid::new())
            .parse()
            .map_err(|_| RunError::Invalid("invalid run id"))?,
        effect_id,
        generation: Counter::default().next().ok_or(RunError::Unavailable)?,
        operation: Operation::Mcp {
            connection_id: keyed::ADAPTER.into(),
            tool_name: keyed::TOOL.into(),
            descriptor_digest: keyed::revision(),
            input,
        },
        adapter_id: keyed::ADAPTER.into(),
        adapter_revision: keyed::revision(),
        policy_revision: cfg.revision().into(),
        capabilities: vec!["mcp_invoke".into()],
        idempotency: Idempotency::IdempotentKey,
        expires_at: DateTime::<Utc>::from(SystemTime::now() + Duration::from_secs(ttl.into()))
            .to_rfc3339_opts(SecondsFormat::Millis, true),
    };
    let seal = SealedEffect::prepare(&e, tenon_store::mcp::MAX_SEAL_BYTES)
        .map_err(|_| RunError::Invalid("invalid admission seal"))?;
    db.prepare_keyed(&seal)?;
    Ok(json!({"seal":seal.digest(),"effect":e,"state":"awaiting_approval"}))
}
fn check_config(seal: &SealedEffect, cfg: &ConfigRevision) -> Result<(), RunError> {
    let (_, body) = keyed::request(seal)?;
    if cfg.revision() != seal.effect().policy_revision
        || !cfg.config().agents.contains_key(&body.agent)
    {
        return Err(RunError::Denied);
    }
    Ok(())
}
pub fn decide(
    db: &mut Store,
    cfg: &ConfigRevision,
    digest: &str,
    decision: crate::plugin_tools::Decision,
) -> Result<Value, RunError> {
    use crate::plugin_tools::Decision::*;
    let seal = read(db, digest)?;
    let step = match decision {
        Grant => {
            check_config(&seal, cfg)?;
            Step::Grant
        }
        Deny => Step::Deny,
        Revoke => Step::Revoke,
    };
    db.plugin_step(&seal, step)?;
    Ok(db.sealed_effect_state(&seal)?)
}
pub fn dispatch(db: &mut Store, cfg: &ConfigRevision, digest: &str) -> Result<Value, RunError> {
    let seal = read(db, digest)?;
    check_config(&seal, cfg)?;
    let (key, body) = keyed::request(&seal)?;
    let owner = Authority::local(db)?;
    let mut auth = owner.clone();
    auth.workspace = Some(seal.effect().workspace_id.clone());
    db.plugin_step(&seal, Step::Claim)?;
    let admission = RunService::new(db, &auth, Some(cfg)).start_run(body, &key);
    if admission.is_err() {
        // An absent response never authorizes a second admission under this seal.
        db.recover_abandoned_claim(&seal)?;
        return Err(RunError::Unknown);
    }
    db.settle_keyed(&owner, &seal, cfg.revision(), None)
}
pub fn probe(
    db: &mut Store,
    cfg: &ConfigRevision,
    digest: &str,
    observed: Option<&str>,
) -> Result<Value, RunError> {
    let seal = read(db, digest)?;
    check_config(&seal, cfg)?;
    let auth = Authority::local(db)?;
    // CLI obtains exclusive ownership before probing. A read-only lookup can resolve the original claim.
    db.recover_abandoned_claim(&seal)?;
    db.settle_keyed(&auth, &seal, cfg.revision(), observed)
}
