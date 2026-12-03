//! Sealed read-only delegation with explicit selection of workspace content and a local model.
use crate::config::{ConfigRevision, Model, Provider};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path},
    sync::Mutex,
    time::{Duration, SystemTime},
};
pub use tenon_codex::container::Companion;
use tenon_codex::{
    TurnRequest,
    container::{Container, LINUX_BINARY, ROOT_IMAGE},
};
use tenon_core::{Counter, WorkspaceId};
use tenon_effects::{Effect, Idempotency, Operation, SealedEffect};
use tenon_store::{Store, codex::DelegationJournal, plugin_effects::Step};
use thiserror::Error;
#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid Codex profile or delegated turn")]
    Invalid,
    #[error("delegation requires a current explicit owner grant and verified confinement")]
    Denied,
    #[error("delegated turn outcome is unknown")]
    Unknown,
    #[error(transparent)]
    Adapter(tenon_codex::Error),
    #[error(transparent)]
    Confinement(tenon_codex::Error),
    #[error("delegated runner failed or was interrupted")]
    Failed,
    #[error("delegation store unavailable")]
    Store(#[from] tenon_store::Error),
}
impl Error {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Invalid => 2,
            Self::Denied | Self::Confinement(_) | Self::Store(tenon_store::Error::Stale) => 3,
            Self::Unknown => 5,
            _ => 4,
        }
    }
}
fn model<'a>(cfg: &'a ConfigRevision, name: &str) -> Result<&'a Model, Error> {
    cfg.config()
        .models
        .get(name)
        .filter(|m| {
            matches!(m.kind, Provider::Codex)
                && m.sandbox_profile.as_deref() == Some("review_isolation")
                && m.codex_executable.as_ref().is_some_and(|p| p.is_absolute())
        })
        .ok_or(Error::Invalid)
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    container: String,
    binary: String,
    companion: Companion,
    wall_seconds: u32,
    files: BTreeMap<String, String>,
}
fn safe(path: &str) -> bool {
    let path = Path::new(path);
    !path.as_os_str().is_empty() && path.components().all(|c|matches!(c,Component::Normal(n) if n.to_str().is_some_and(|v|!v.starts_with('.') && !v.chars().any(char::is_control))))
}
pub struct Proposal<'a> {
    pub workspace: &'a WorkspaceId,
    pub profile: &'a str,
    pub input: &'a str,
    pub files: &'a [String],
    pub companion_id: &'a str,
    pub port: u16,
    pub wall_seconds: u32,
}
pub fn prepare(db: &mut Store, cfg: &ConfigRevision, p: Proposal<'_>) -> Result<Value, Error> {
    let model = model(cfg, p.profile)?;
    let companion = Companion {
        id: p.companion_id.into(),
        port: p.port,
        model: model.model.clone(),
    };
    if !companion.valid()
        || p.input.is_empty()
        || p.input.len() > 32 * 1024
        || !(1..=600).contains(&p.wall_seconds)
        || p.files.len() > 32
    {
        return Err(Error::Invalid);
    }
    let (ws, fd) = db.open_workspace_root(p.workspace)?;
    db.require_settled_workspace(&ws.revision)?;
    let source = tenon_workspace::Workspace::from_directory(
        ws.id.clone(),
        ws.revision.clone(),
        fd,
        2 * 1024 * 1024,
    )
    .map_err(|_| Error::Denied)?;
    let mut files = BTreeMap::new();
    let mut total = 0;
    for path in p.files {
        if !safe(path) || files.contains_key(path) {
            return Err(Error::Invalid);
        }
        let bytes = source
            .checkpoint_file(path)
            .map_err(|_| Error::Denied)?
            .ok_or(Error::Invalid)?;
        total += bytes.len();
        if total > 8 * 1024 * 1024 {
            return Err(Error::Invalid);
        }
        files.insert(
            path.clone(),
            db.put_artifact("application/octet-stream", &bytes)?.digest,
        );
    }
    let policy = Policy {
        container: ROOT_IMAGE.into(),
        binary: LINUX_BINARY.into(),
        companion,
        wall_seconds: p.wall_seconds,
        files,
    };
    let policy_revision = db
        .put_artifact(
            "application/json",
            &serde_jcs::to_vec(&policy).map_err(|_| Error::Invalid)?,
        )?
        .digest;
    let adapter_revision = db
        .put_artifact(
            "application/json",
            &serde_jcs::to_vec(model).map_err(|_| Error::Invalid)?,
        )?
        .digest;
    let input_ref = db.put_artifact("text/plain", p.input.as_bytes())?.digest;
    let e = Effect {
        version: 1,
        principal: db.owner_id()?,
        workspace_id: ws.id,
        workspace_revision: ws.revision,
        run_id: format!("run_{}", ulid::Ulid::new())
            .parse()
            .map_err(|_| Error::Invalid)?,
        effect_id: format!("fx_{}", ulid::Ulid::new())
            .parse()
            .map_err(|_| Error::Invalid)?,
        generation: Counter::default().next().ok_or(Error::Invalid)?,
        operation: Operation::DelegatedTurn {
            backend_profile: p.profile.into(),
            input_ref,
            thread_id: None,
        },
        adapter_id: p.profile.into(),
        adapter_revision,
        policy_revision,
        capabilities: vec!["delegated_turn".into()],
        expires_at: DateTime::<Utc>::from(SystemTime::now() + Duration::from_secs(600))
            .to_rfc3339_opts(SecondsFormat::Millis, true),
        idempotency: Idempotency::Opaque,
    };
    let seal = SealedEffect::prepare(&e, 8192).map_err(|_| Error::Invalid)?;
    db.prepare_delegation(&seal)?;
    Ok(
        json!({"seal":seal.digest(),"effect":e,"scope":policy,"input":p.input,"state":"awaiting_approval"}),
    )
}
pub(crate) fn read(db: &Store, digest: &str) -> Result<SealedEffect, Error> {
    let seal = SealedEffect::verify_json(&db.read_artifact(digest)?, digest, 8192)
        .map_err(|_| Error::Invalid)?;
    if !matches!(seal.effect().operation, Operation::DelegatedTurn { .. })
        || seal.effect().principal != db.owner_id()?
    {
        return Err(Error::Denied);
    }
    Ok(seal)
}
pub fn decide(
    db: &mut Store,
    digest: &str,
    decision: crate::plugin_tools::Decision,
) -> Result<Value, Error> {
    use crate::plugin_tools::Decision::*;
    let seal = read(db, digest)?;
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
    let seal = read(db, digest)?;
    let mapping = db.delegation_mapping(digest)?;
    let value = |key: &Value| -> Result<Option<Value>, Error> {
        key.as_str()
            .map(|r| serde_json::from_slice(&db.read_artifact(r)?).map_err(|_| Error::Invalid))
            .transpose()
    };
    let receipt = value(&mapping["receipt_ref"])?;
    let transcript = match &receipt {
        Some(r) => value(&r["transcript_ref"])?,
        None => None,
    };
    Ok(
        json!({"effect":seal.effect(),"transition":db.plugin_effect_state(&seal)?,"mapping":mapping,"receipt":receipt,"transcript":transcript}),
    )
}
pub async fn dispatch(
    db: &Mutex<Store>,
    cfg: &ConfigRevision,
    digest: &str,
) -> Result<Value, Error> {
    use std::os::unix::fs::PermissionsExt;
    let staging = tempfile::tempdir().map_err(|_| Error::Failed)?;
    let workspace = staging.path().join("workspace");
    let runtime = staging.path().join("runtime");
    fs::create_dir(&workspace)
        .and_then(|_| fs::create_dir(&runtime))
        .map_err(|_| Error::Failed)?;
    fs::set_permissions(&workspace, fs::Permissions::from_mode(0o755))
        .map_err(|_| Error::Failed)?;
    let (seal, policy, binary, prompt) = {
        let db = db.lock().map_err(|_| Error::Failed)?;
        let seal = read(&db, digest)?;
        let e = seal.effect();
        match db.plugin_effect_state(&seal)?["to"].as_str() {
            Some("authorized") => {}
            Some("unknown" | "dispatching") => return Err(Error::Unknown),
            _ => return Err(Error::Denied),
        }
        let model = model(cfg, &e.adapter_id)?;
        if db.read_artifact(&e.adapter_revision)?
            != serde_jcs::to_vec(model).map_err(|_| Error::Invalid)?
        {
            return Err(Error::Denied);
        }
        db.open_workspace_root(&e.workspace_id)?;
        let policy: Policy = serde_json::from_slice(&db.read_artifact(&e.policy_revision)?)
            .map_err(|_| Error::Invalid)?;
        if policy.container != ROOT_IMAGE
            || policy.binary != LINUX_BINARY
            || !policy.companion.valid()
            || policy.companion.model != model.model
        {
            return Err(Error::Denied);
        }
        for (path, artifact) in &policy.files {
            if !safe(path) {
                return Err(Error::Denied);
            }
            let file = workspace.join(path);
            fs::create_dir_all(file.parent().ok_or(Error::Invalid)?).map_err(|_| Error::Failed)?;
            for parent in file
                .parent()
                .ok_or(Error::Invalid)?
                .ancestors()
                .take_while(|p| p.starts_with(&workspace))
            {
                fs::set_permissions(parent, fs::Permissions::from_mode(0o755))
                    .map_err(|_| Error::Failed)?;
            }
            fs::write(&file, db.read_artifact(artifact)?).map_err(|_| Error::Failed)?;
            fs::set_permissions(file, fs::Permissions::from_mode(0o444))
                .map_err(|_| Error::Failed)?;
        }
        let Operation::DelegatedTurn {
            input_ref,
            thread_id: None,
            ..
        } = &e.operation
        else {
            return Err(Error::Denied);
        };
        let prompt = String::from_utf8(db.read_artifact(input_ref)?).map_err(|_| Error::Invalid)?;
        (
            seal,
            policy,
            model.codex_executable.clone().ok_or(Error::Invalid)?,
            prompt,
        )
    };
    let backend = match Container::new(&binary, policy.companion, policy.wall_seconds) {
        Ok(backend) => backend,
        Err(e) => {
            db.lock()
                .map_err(|_| Error::Failed)?
                .close_unclaimed_delegation(&seal)?;
            return Err(Error::Confinement(e));
        }
    };
    let mut journal = DelegationJournal::new(db, &seal)?;
    let e = seal.effect();
    let (signal, rx) = tokio::sync::watch::channel(None);
    let turn = tenon_codex::delegate(
        Some(&backend),
        TurnRequest {
            run: e.run_id.clone(),
            effect: e.effect_id.clone(),
            generation: e.generation,
            resume_thread: None,
            prompt: &prompt,
            workspace: &workspace,
            runtime: &runtime,
            deadline: Duration::from_secs(policy.wall_seconds.into()),
        },
        &mut journal,
        rx,
    );
    tokio::pin!(turn);
    let result = loop {
        tokio::select! {
            result=&mut turn=>break result,
            _=tokio::time::sleep(Duration::from_millis(250))=>{
                let db=db.lock().map_err(|_|Error::Failed)?;
                if db.run_projection(&e.run_id)?.cancel_requested {
                    let row=db.delegation_mapping(digest)?;
                    if let (Some(instance),Some(thread),Some(turn))=(row["process_instance"].as_str(),row["thread"].as_str(),row["turn"].as_str()) {
                        let key=tenon_codex::TurnKey{owner:tenon_codex::ThreadKey{run:e.run_id.clone(),effect:e.effect_id.clone(),generation:e.generation,process_instance:instance.into(),thread:thread.into()},turn:turn.into()};
                        if signal.borrow().as_ref()!=Some(&key) {signal.send_replace(Some(key));}
                    }
                }
            }
        }
    };
    match result {
        Ok(tenon_codex::RunnerStatus::Completed) => {
            status(&*db.lock().map_err(|_| Error::Failed)?, digest)
        }
        Err(tenon_codex::Error::Unknown) => Err(Error::Unknown),
        Err(e) => {
            if db
                .lock()
                .map_err(|_| Error::Failed)?
                .plugin_effect_state(&seal)?["to"]
                == "authorized"
            {
                db.lock()
                    .map_err(|_| Error::Failed)?
                    .close_unclaimed_delegation(&seal)?;
            }
            Err(Error::Adapter(e))
        }
        Ok(_) => Err(Error::Failed),
    }
}
