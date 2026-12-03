//! Explicit local checkpoint and restore of selected regular files in a registered workspace.
//! The caller owns the home and workspace for the duration of a filesystem operation.
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, SystemTime},
};
use tenon_core::{Counter, PrincipalId, RunId, WorkspaceId};
use tenon_effects::{Effect, Idempotency, Operation, SealedEffect};
use tenon_protocol::{Event, RunState};
use tenon_store::{MAX_ARTIFACT_BYTES, Store};
use tenon_workspace::Workspace;
pub use tenon_workspace::WorkspaceError;
use thiserror::Error;
use ulid::Ulid;

const FILES: usize = 128;
const TOTAL: usize = 64 << 20;
const JSON: &str = "application/json";
const PROFILE: &[u8] = b"tenon.workspace.conditional_file_restore.v1";

#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("workspace or restore precondition changed; create a fresh preview")]
    Conflict,
    #[error("restore {0} stopped; inspect its journal for per-file receipts")]
    Partial(String),
    #[error("restore {0} has an unknown filesystem disposition; inspect before reconciliation")]
    Unknown(String),
    #[error(transparent)]
    Store(#[from] tenon_store::Error),
    #[error(transparent)]
    File(#[from] WorkspaceError),
    #[error(transparent)]
    Seal(#[from] tenon_effects::SealError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
type Result<T> = std::result::Result<T, Error>;
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn time(value: SystemTime) -> String {
    DateTime::<Utc>::from(value).to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn new_run() -> RunId {
    format!("run_{}", Ulid::new())
        .parse()
        .expect("generated run id")
}
fn root(store: &Store, id: &WorkspaceId) -> Result<(Workspace, String)> {
    root_with_limit(store, id, MAX_ARTIFACT_BYTES as u32)
}
fn root_with_limit(store: &Store, id: &WorkspaceId, max_bytes: u32) -> Result<(Workspace, String)> {
    let (row, directory) = store.open_workspace_root(id)?;
    store.require_settled_workspace(&row.revision)?;
    Ok((
        Workspace::from_directory(id.clone(), row.revision.clone(), directory, max_bytes)?,
        row.revision,
    ))
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    workspace: WorkspaceId,
    revision: String,
    files: BTreeMap<String, String>,
}

#[derive(Serialize)]
pub struct Checkpoint {
    pub run: RunId,
    pub checkpoint: String,
    pub files: usize,
}

struct Journal {
    run: RunId,
    seq: Counter,
    generation: Counter,
}
impl Journal {
    fn event(&mut self, kind: &str, data: Value) -> Result<Event> {
        self.seq = self.seq.next().ok_or(Error::Conflict)?;
        Ok(Event {
            version: 1,
            run_id: self.run.clone(),
            seq: self.seq,
            generation: self.generation,
            kind: kind.into(),
            at: time(SystemTime::now()),
            effect_id: data
                .get("effect_id")
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()?,
            caused_by: None,
            projection_delta_ref: None,
            data: serde_json::from_value(data)?,
        })
    }
    fn transition(&mut self, from: &str, to: &str, reason: &str) -> Result<Event> {
        self.event(
            "run.transition",
            json!({"from":from,"to":to,"reason":reason}),
        )
    }
    fn start(run: RunId, reason: &str, pins: Value) -> Result<(Self, Vec<Event>)> {
        let mut journal = Self {
            run,
            seq: Counter::default(),
            generation: Counter::default(),
        };
        let admitted = journal.event(
            "run.transition",
            json!({"from":null,"to":"queued","reason":reason,"pinned_revisions":pins}),
        )?;
        journal.generation = journal.generation.next().ok_or(Error::Conflict)?;
        let claimed = journal.transition("queued", "running", reason)?;
        Ok((journal, vec![admitted, claimed]))
    }
    fn effect(
        &mut self,
        seal: &SealedEffect,
        from: Option<&str>,
        to: &str,
        receipt: Option<&str>,
    ) -> Result<Event> {
        let mut data = json!({"effect_id":seal.effect().effect_id,"seal":seal.digest(),"from":from,"to":to,"reason":"workspace_restore"});
        if let Some(r) = receipt {
            data["receipt_ref"] = json!(r);
        }
        self.event("effect.transition", data)
    }
}
pub fn checkpoint(store: &mut Store, id: &WorkspaceId, paths: &[String]) -> Result<Checkpoint> {
    checkpoint_at(store, id, paths, new_run(), false)
}

/// Replay a browser submission against its original manifest, including after the files change.
pub fn checkpoint_keyed(
    store: &mut Store,
    id: &WorkspaceId,
    paths: &[String],
    key: &str,
) -> Result<Checkpoint> {
    if !(22..=128).contains(&key.len())
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(Error::Invalid("invalid checkpoint request key"));
    }
    let hash = Sha256::digest(serde_jcs::to_vec(&(
        "tenon.workspace.checkpoint.v1",
        store.owner_id()?,
        id,
        key,
    ))?);
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash[..16]);
    let run: RunId = format!("run_{}", Ulid::from_bytes(bytes))
        .parse()
        .map_err(|_| Error::Invalid("invalid checkpoint identity"))?;
    let projection = store.run_projection(&run)?;
    if projection.state.is_some() {
        let checkpoint = store
            .last_run_checkpoint(&run, projection.last_seq)?
            .ok_or(Error::Conflict)?;
        let manifest: Manifest = serde_json::from_slice(&store.read_artifact(&checkpoint)?)?;
        if manifest.workspace != *id
            || paths.iter().collect::<BTreeSet<_>>() != manifest.files.keys().collect()
        {
            return Err(Error::Conflict);
        }
        return Ok(Checkpoint {
            run,
            checkpoint,
            files: manifest.files.len(),
        });
    }
    checkpoint_at(store, id, paths, run, false)
}
fn checkpoint_at(
    store: &mut Store,
    id: &WorkspaceId,
    paths: &[String],
    run: RunId,
    allow_empty: bool,
) -> Result<Checkpoint> {
    let paths: BTreeSet<_> = paths.iter().collect();
    if (paths.is_empty() && !allow_empty) || paths.len() > FILES {
        return Err(Error::Invalid("select between 1 and 128 regular files"));
    }
    let (ws, revision) = root(store, id)?;
    let mut files = BTreeMap::new();
    let mut total = 0;
    for path in paths {
        if path.len() > 4096 {
            return Err(Error::Invalid("path too long"));
        }
        let bytes = ws
            .checkpoint_file(path)?
            .ok_or(Error::Invalid("selected file is missing"))?;
        total += bytes.len();
        if total > TOTAL {
            return Err(Error::Invalid("checkpoint exceeds 64 MiB"));
        }
        files.insert(
            path.clone(),
            store
                .put_artifact("application/octet-stream", &bytes)?
                .digest,
        );
    }
    let manifest = Manifest {
        version: 1,
        workspace: id.clone(),
        revision: revision.clone(),
        files,
    };
    let checkpoint = store
        .put_artifact(JSON, &serde_jcs::to_vec(&manifest)?)?
        .digest;
    let (mut journal, mut events) = Journal::start(
        run.clone(),
        "workspace_snapshot",
        json!({"workspace":revision}),
    )?;
    events.push(journal.event(
        "workspace.checkpoint",
        json!({"workspace_id":id,"revision":revision,"checkpoint":checkpoint}),
    )?);
    events.push(journal.transition("running", "succeeded", "workspace_snapshot")?);
    store.append_run_batch(&events, Counter::default())?;
    Ok(Checkpoint {
        run,
        checkpoint,
        files: manifest.files.len(),
    })
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub path: String,
    pub observed: Option<String>,
    pub target: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preview {
    pub run: RunId,
    pub plan: String,
    pub changes: Vec<Change>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    version: u8,
    principal: PrincipalId,
    workspace: WorkspaceId,
    revision: String,
    checkpoint: String,
    expires: String,
    changes: Vec<Change>,
    seals: Vec<String>,
}

fn manifest(
    store: &Store,
    id: &WorkspaceId,
    source: &RunId,
    revision: &str,
) -> Result<(Manifest, String)> {
    let projection = store.run_projection(source)?;
    let checkpoint = store
        .last_run_checkpoint(source, projection.last_seq)?
        .ok_or(Error::Invalid("source run has no checkpoint"))?;
    let manifest: Manifest = serde_json::from_slice(&store.read_artifact(&checkpoint)?)?;
    if manifest.version != 1
        || manifest.workspace != *id
        || manifest.revision != revision
        || manifest.files.len() > FILES
    {
        return Err(Error::Conflict);
    }
    Ok((manifest, checkpoint))
}

fn changes(ws: &Workspace, manifest: &Manifest) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    let mut total = 0;
    for (path, target) in &manifest.files {
        let content = ws.checkpoint_file(path)?;
        total += content.as_ref().map_or(0, Vec::len);
        if total > TOTAL {
            return Err(Error::Invalid("workspace comparison exceeds 64 MiB"));
        }
        let observed = content.as_deref().map(digest);
        if observed.as_ref() != Some(target) {
            changes.push(Change {
                path: path.clone(),
                observed,
                target: target.clone(),
            });
        }
    }
    Ok(changes)
}
pub fn diff(store: &Store, id: &WorkspaceId, source: &RunId) -> Result<Vec<Change>> {
    let (ws, revision) = root(store, id)?;
    changes(&ws, &manifest(store, id, source, &revision)?.0)
}
/// A single text preview is scoped to a file in the source manifest.
pub fn text_diff(store: &Store, id: &WorkspaceId, source: &RunId, path: &str) -> Result<String> {
    const LIMIT: u32 = 32 << 10;
    let (ws, revision) = root_with_limit(store, id, LIMIT)?;
    let (manifest, _) = manifest(store, id, source, &revision)?;
    let target = manifest
        .files
        .get(path)
        .ok_or(Error::Invalid("file is outside this checkpoint"))?;
    let summary = "Text preview is available for UTF-8 files up to 32 KiB.".to_owned();
    let Some(before) = store.read_artifact_with_limit(target, LIMIT)? else {
        return Ok(summary);
    };
    let current = match ws.checkpoint_file(path) {
        Ok(content) => content.unwrap_or_default(),
        Err(WorkspaceError::TooLarge) => return Ok(summary),
        Err(e) => return Err(e.into()),
    };
    let (Ok(before), Ok(after)) = (std::str::from_utf8(&before), std::str::from_utf8(&current))
    else {
        return Ok(summary);
    };
    if before
        .chars()
        .chain(after.chars())
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Ok(summary);
    }
    Ok(line_diff(before, after))
}
fn line_diff(before: &str, after: &str) -> String {
    let old: Vec<_> = before.split_inclusive('\n').collect();
    let new: Vec<_> = after.split_inclusive('\n').collect();
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let (old, new) = (&old[prefix..], &new[prefix..]);
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (old, new) = (&old[..old.len() - suffix], &new[..new.len() - suffix]);
    if old.is_empty() && new.is_empty() {
        return "No text changes.".into();
    }
    let mut output = format!(
        "@@ -{},{} +{},{} @@\n",
        prefix + usize::from(!old.is_empty()),
        old.len(),
        prefix + usize::from(!new.is_empty()),
        new.len()
    );
    for (marker, lines) in [('-', old), ('+', new)] {
        for line in lines {
            output.push(marker);
            output.push_str(line);
            if !line.ends_with('\n') {
                output.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    output
}

/// Compare only the path and content identified by the current native write review.
/// A replaced root, changed file or unavailable preimage prevents issuing a diff.
pub fn pending_write_diff(store: &Store, run: &RunId, seal_ref: &str) -> Result<String> {
    if store.pending_native_write(run)?.as_deref() != Some(seal_ref) {
        return Err(Error::Conflict);
    }
    let seal = crate::chat::write::read_seal(store, seal_ref).map_err(|_| Error::Conflict)?;
    let effect = seal.effect();
    let Operation::Write {
        path,
        expected_digest,
        content_ref,
    } = &effect.operation
    else {
        return Err(Error::Conflict);
    };
    if &effect.run_id != run {
        return Err(Error::Conflict);
    }
    const LIMIT: u32 = 16384;
    let (ws, revision) = root_with_limit(store, &effect.workspace_id, LIMIT)?;
    if revision != effect.workspace_revision {
        return Err(Error::Conflict);
    }
    let current = ws.checkpoint_file(path)?;
    if current.as_deref().map(digest) != *expected_digest {
        return Err(Error::Conflict);
    }
    let next = store
        .read_artifact_with_limit(content_ref, LIMIT)?
        .ok_or(Error::Conflict)?;
    let prev = current.as_deref().unwrap_or_default();
    let (Ok(old), Ok(new)) = (std::str::from_utf8(prev), std::str::from_utf8(&next)) else {
        return Err(Error::Invalid("binary content"));
    };
    if old
        .chars()
        .chain(new.chars())
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(Error::Invalid("binary content"));
    }
    Ok(line_diff(old, new))
}
/// The caller provides a previously reserved, durable request identity.
pub fn checkpoint_registered(
    store: &mut Store,
    id: &WorkspaceId,
    run: RunId,
) -> Result<Checkpoint> {
    let projection = store.run_projection(&run)?;
    if projection.state == Some(RunState::Succeeded) {
        let checkpoint = store
            .last_run_checkpoint(&run, projection.last_seq)?
            .ok_or(Error::Conflict)?;
        let snap: Manifest = serde_json::from_slice(&store.read_artifact(&checkpoint)?)?;
        if snap.workspace != *id {
            return Err(Error::Conflict);
        }
        return Ok(Checkpoint {
            run,
            checkpoint,
            files: snap.files.len(),
        });
    }
    if projection.state.is_some() {
        return Err(Error::Conflict);
    }
    let (ws, _) = root(store, id)?;
    checkpoint_at(store, id, &ws.checkpoint_paths(FILES)?, run, true)
}

pub fn preview(store: &mut Store, id: &WorkspaceId, source: &RunId) -> Result<Preview> {
    preview_at(store, id, source, new_run())
}
fn preview_at(store: &mut Store, id: &WorkspaceId, source: &RunId, run: RunId) -> Result<Preview> {
    let (ws, revision) = root(store, id)?;
    let (manifest, checkpoint) = manifest(store, id, source, &revision)?;
    let changes = changes(&ws, &manifest)?;
    let principal = store.owner_id()?;
    let expires = time(SystemTime::now() + Duration::from_secs(300));
    let mut seals = Vec::new();
    for change in &changes {
        let effect = Effect {
            version: 1,
            principal: principal.clone(),
            workspace_id: id.clone(),
            workspace_revision: revision.clone(),
            run_id: run.clone(),
            generation: Counter::default().next().ok_or(Error::Conflict)?,
            effect_id: format!("fx_{}", Ulid::new())
                .parse()
                .expect("generated effect id"),
            operation: Operation::Write {
                path: change.path.clone(),
                content_ref: change.target.clone(),
                expected_digest: change.observed.clone(),
            },
            adapter_id: "workspace".into(),
            adapter_revision: digest(PROFILE),
            policy_revision: digest(PROFILE),
            capabilities: vec!["workspace_write".into()],
            expires_at: expires.clone(),
            idempotency: Idempotency::Opaque,
        };
        let seal = SealedEffect::prepare(&effect, 16384)?;
        seals.push(store.put_artifact(JSON, seal.canonical())?.digest);
    }
    let plan = Plan {
        version: 1,
        principal,
        workspace: id.clone(),
        revision: revision.clone(),
        checkpoint,
        expires,
        changes,
        seals,
    };
    let plan_ref = store.put_artifact(JSON, &serde_jcs::to_vec(&plan)?)?.digest;
    let (mut journal, mut events) = Journal::start(
        run.clone(),
        "restore_preview",
        json!({"workspace":revision,"restore_plan":plan_ref}),
    )?;
    events.push(journal.transition("running", "awaiting_approval", "review_restore_plan")?);
    store.append_run_batch(&events, Counter::default())?;
    Ok(Preview {
        run,
        plan: plan_ref,
        changes: plan.changes,
    })
}

/// The operator explicitly authorizes the exact reviewed plan. Any previously consumed plan,
/// stale observation or fenced generation is ineligible. The journal records each file separately.
pub fn apply(store: &mut Store, id: &WorkspaceId, run: &RunId, plan_ref: &str) -> Result<Preview> {
    apply_with_grant(store, id, run, plan_ref, "explicit_restore_grant")
}
fn apply_with_grant(
    store: &mut Store,
    id: &WorkspaceId,
    run: &RunId,
    plan_ref: &str,
    grant: &str,
) -> Result<Preview> {
    let state = store.run_projection(run)?;
    if state.state != Some(RunState::AwaitingApproval) || state.cancel_requested {
        return Err(Error::Conflict);
    }
    let admission = store.events_after(run, Counter::default(), 1)?;
    if admission
        .first()
        .and_then(|e| e.data.get("pinned_revisions"))
        .and_then(|p| p["restore_plan"].as_str())
        != Some(plan_ref)
    {
        return Err(Error::Conflict);
    }
    let plan: Plan = serde_json::from_slice(&store.read_artifact(plan_ref)?)?;
    let (mut ws, revision) = root(store, id)?;
    if plan.version != 1
        || plan.workspace != *id
        || plan.revision != revision
        || plan.principal != store.owner_id()?
        || plan.expires <= time(SystemTime::now())
        || plan.seals.len() != plan.changes.len()
    {
        return Err(Error::Conflict);
    }
    let mut sealed = Vec::new();
    for (change, seal_ref) in plan.changes.iter().zip(&plan.seals) {
        let current = ws.checkpoint_file(&change.path)?.as_deref().map(digest);
        if current != change.observed {
            return Err(Error::Conflict);
        }
        let seal = SealedEffect::verify_json(&store.read_artifact(seal_ref)?, seal_ref, 16384)?;
        let e = seal.effect();
        if e.run_id != *run
            || e.generation != state.generation
            || e.workspace_id != *id
            || e.workspace_revision != revision
            || e.principal != plan.principal
            || e.expires_at != plan.expires
            || !matches!(&e.operation,Operation::Write{path,content_ref,expected_digest} if path==&change.path && content_ref==&change.target && expected_digest==&change.observed)
        {
            return Err(Error::Conflict);
        }
        sealed.push(seal);
    }
    let mut journal = Journal {
        run: run.clone(),
        generation: state.generation,
        seq: state.last_seq,
    };
    let approved = journal.transition("awaiting_approval", "running", grant)?;
    store.append(&approved, state.generation)?;
    for (seal, change) in sealed.iter().zip(&plan.changes) {
        let e = seal.effect();
        let bytes = store.read_artifact(&change.target)?;
        if time(SystemTime::now()) >= plan.expires {
            let event = journal.transition("running", "failed", "restore_grant_expired")?;
            store.append(&event, state.generation)?;
            return Err(Error::Partial(run.as_str().into()));
        }
        let claim=[
            journal.effect(seal,None,"prepared",None)?,
            journal.effect(seal,Some("prepared"),"awaiting_approval",None)?,
            journal.event("approval.decision",json!({"approval_id":format!("ap_{}",Ulid::new()),"effect_id":e.effect_id,"decision":"grant","seal":seal.digest(),"principal":plan.principal,"expires_at":plan.expires}))?,
            journal.effect(seal,Some("awaiting_approval"),"authorized",None)?,
            journal.effect(seal,Some("authorized"),"intent_recorded",None)?,
            journal.effect(seal,Some("intent_recorded"),"dispatching",None)?,
        ];
        store.append_run_batch(&claim, state.generation)?;
        let outcome = ws.execute(seal, Some(&bytes));
        let disposition = match &outcome {
            Ok(_) => "succeeded",
            Err(WorkspaceError::PublicationUnknown(_)) => "unknown",
            Err(_) => "failed",
        };
        let receipt=store.put_artifact(JSON,&serde_json::to_vec(&json!({"seal":seal.digest(),"disposition":disposition,"path":change.path,"generation":state.generation,"content_ref":change.target,"observed_at":time(SystemTime::now())}))?)?;
        let mut events = vec![journal.effect(
            seal,
            Some("dispatching"),
            disposition,
            Some(&receipt.digest),
        )?];
        if outcome.is_err() {
            events.push(journal.transition(
                "running",
                if disposition == "unknown" {
                    "blocked_unknown"
                } else {
                    "failed"
                },
                "restore_incomplete",
            )?);
        }
        store.append_run_batch(&events, state.generation)?;
        if outcome.is_err() {
            return Err(if disposition == "unknown" {
                Error::Unknown(run.as_str().into())
            } else {
                Error::Partial(run.as_str().into())
            });
        }
    }
    let done = journal.transition("running", "succeeded", "restore_complete")?;
    store.append(&done, state.generation)?;
    Ok(Preview {
        run: run.clone(),
        plan: plan_ref.into(),
        changes: plan.changes,
    })
}

/// Preview pins the workspace revision. Execute pins the approved preview digest.
pub fn restore_registered(
    store: &mut Store,
    id: &WorkspaceId,
    checkpoint: &str,
    expected: &str,
    execute: bool,
    request: RunId,
) -> Result<Preview> {
    if !execute {
        let events = store.events_after(&request, Counter::default(), 1)?;
        if let Some(admission) = events.first() {
            let digest = admission
                .data
                .get("pinned_revisions")
                .and_then(|v| v["restore_plan"].as_str())
                .ok_or(Error::Conflict)?;
            let plan: Plan = serde_json::from_slice(&store.read_artifact(digest)?)?;
            if plan.workspace != *id || plan.revision != expected || plan.checkpoint != checkpoint {
                return Err(Error::Conflict);
            }
            return Ok(Preview {
                run: request,
                plan: digest.to_owned(),
                changes: plan.changes,
            });
        }
        if store.open_workspace_root(id)?.0.revision != expected {
            return Err(Error::Conflict);
        }
        let source = store
            .checkpoint_source(id, Some(checkpoint))?
            .ok_or(Error::Invalid("checkpoint not found in workspace"))?;
        if store
            .last_run_checkpoint(&source, store.run_projection(&source)?.last_seq)?
            .as_deref()
            != Some(checkpoint)
        {
            return Err(Error::Conflict);
        }
        return preview_at(store, id, &source, request);
    }
    let run = store.restore_plan_run(expected)?.ok_or(Error::Conflict)?;
    let plan: Plan = serde_json::from_slice(&store.read_artifact(expected)?)?;
    if plan.workspace != *id
        || plan.checkpoint != checkpoint
        || plan.principal != store.owner_id()?
    {
        return Err(Error::Conflict);
    }
    let state = store.run_projection(&run)?;
    let grant = format!("restore_grant_{}", request.as_str().to_ascii_lowercase());
    if state.state == Some(RunState::Succeeded) {
        let events = store.events_after(&run, Counter::default(), 4)?;
        if events
            .get(3)
            .and_then(|e| e.data.get("reason"))
            .and_then(Value::as_str)
            != Some(grant.as_str())
        {
            return Err(Error::Conflict);
        }
        return Ok(Preview {
            run,
            plan: expected.to_owned(),
            changes: plan.changes,
        });
    }
    if state.state == Some(RunState::BlockedUnknown) {
        return Err(Error::Unknown(run.as_str().into()));
    }
    apply_with_grant(store, id, &run, expected, &grant)
}
