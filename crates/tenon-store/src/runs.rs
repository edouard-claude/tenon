use crate::{Error, Store, artifact, journal};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tenon_core::{Counter, PrincipalId, RunId, SessionId, WorkspaceId};
use tenon_kernel::Projection;
use tenon_protocol::{Event, RunState};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StartSession {
    pub workspace_id: WorkspaceId,
    pub title: Option<String>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StartRun {
    pub session_id: SessionId,
    pub agent: String,
    pub input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_revision: Option<String>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionView {
    pub id: SessionId,
    pub workspace_id: WorkspaceId,
    pub title: Option<String>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RunView {
    pub id: RunId,
    pub session_id: SessionId,
    pub generation: Counter,
    pub last_seq: Counter,
    pub state: RunState,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Viewer,
    Operator,
}
#[derive(Clone)]
pub struct Authority {
    pub principal: PrincipalId,
    pub workspace: Option<WorkspaceId>,
    pub role: Role,
}

/// The local owner may delegate a narrower role and a single workspace to a transport.
impl Authority {
    pub fn local(store: &Store) -> Result<Self, RunError> {
        Ok(Self {
            principal: store.owner_id()?,
            workspace: None,
            role: Role::Operator,
        })
    }
    pub fn authorize_write(&self, store: &Store) -> Result<(), RunError> {
        self.check(store, true)
    }
    fn check(&self, store: &Store, write: bool) -> Result<(), RunError> {
        if self.principal != store.owner_id()? || (write && self.role != Role::Operator) {
            return Err(RunError::Denied);
        }
        Ok(())
    }
    fn in_scope(&self, workspace: Option<&str>) -> Result<(), RunError> {
        if let Some(scope) = &self.workspace
            && Some(scope.as_str()) != workspace
        {
            return Err(RunError::NotFound);
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("not authorized")]
    Denied,
    #[error("resource not found")]
    NotFound,
    #[error("{0}")]
    Invalid(&'static str),
    #[error("run queue is full")]
    Capacity,
    #[error("request exceeds size limit")]
    TooLarge,
    #[error("run has unresolved external work")]
    Unknown,
    #[error("{0}")]
    Conflict(&'static str),
    #[error("runtime configuration is unavailable")]
    Unavailable,
    #[error(transparent)]
    Store(#[from] Error),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
impl RunError {
    pub fn http_status(&self) -> u16 {
        match self {
            Self::Denied => 403,
            Self::NotFound => 404,
            Self::Invalid(_) => 422,
            Self::Capacity => 429,
            Self::TooLarge => 413,
            Self::Conflict(_) | Self::Unknown => 409,
            Self::Unavailable => 503,
            _ => 500,
        }
    }
    pub fn code(&self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::NotFound => "not_found",
            Self::Invalid(_) => "invalid_request",
            Self::Capacity => "queue_full",
            Self::TooLarge => "too_large",
            Self::Conflict(_) => "conflict",
            Self::Unknown => "outcome_unknown",
            Self::Unavailable => "unavailable",
            _ => "internal",
        }
    }
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Unknown => 5,
            Self::Denied => 3,
            Self::Invalid(_) | Self::NotFound | Self::TooLarge => 2,
            Self::Sql(_) | Self::Json(_) => 1,
            _ => 4,
        }
    }
}
#[derive(Clone, Copy)]
pub enum Control {
    Cancel,
    Resume,
}

pub struct ControlRequest<'a> {
    pub action: Control,
    pub expected: Counter,
    pub key: &'a str,
    pub config: Option<&'a str>,
    pub queue_limit: u32,
}

pub struct Admission<'a> {
    pub config_revision: &'a str,
    pub agent_profile: &'a [u8],
    pub model_profile: &'a [u8],
    pub max_queued: u32,
    pub max_input_bytes: u32,
}
fn parse_id<T: std::str::FromStr>(id: String) -> Result<T, RunError> {
    id.parse().map_err(|_| Error::Invalid.into())
}

fn checkpoint_workspace(store: &Store, id: &WorkspaceId) -> Result<String, RunError> {
    match store.open_workspace_root(id) {
        Ok((view, _)) => Ok(view.revision),
        Err(Error::Workspace("unknown workspace")) => Err(RunError::NotFound),
        Err(Error::Workspace(_)) => Err(RunError::Denied),
        Err(e) => Err(e.into()),
    }
}

struct Identity {
    session: SessionId,
    workspace: Option<String>,
    config_revision: Option<String>,
}
fn identity(db: &Connection, id: &RunId) -> Result<Identity, RunError> {
    let binding=db.query_row("SELECT r.session_id,s.workspace,r.config_revision FROM run_requests r JOIN managed_sessions s ON s.id=r.session_id WHERE r.run_id=?1",
        [id.as_str()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).optional()?;
    if let Some((session, workspace, config_revision)) = binding {
        return Ok(Identity {
            session: parse_id(session)?,
            workspace: Some(workspace),
            config_revision: Some(config_revision),
        });
    }
    let workflow:Option<(String,String)>=db.query_row(
        "SELECT l.session_id,s.workspace FROM workflow_sessions l JOIN managed_sessions s ON s.id=l.session_id WHERE l.run_id=?1",
        [id.as_str()],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    if let Some((session, workspace)) = workflow {
        return Ok(Identity {
            session: parse_id(session)?,
            workspace: Some(workspace),
            config_revision: None,
        });
    }
    // Older journals have session links only on messages. Isolate non-conversational runs in a deterministic session.
    let message:Option<String>=db.query_row("SELECT json_extract(value,'$.session_id') FROM views WHERE run_id=?1 AND collection='message' ORDER BY key LIMIT 1",
        [id.as_str()],|r|r.get(0)).optional()?;
    let workspace=db.query_row("SELECT json_extract(s.definition,'$.workspace_id') FROM fires f JOIN schedule_revisions s ON s.id=f.schedule_id AND s.revision=f.schedule_revision WHERE f.run_id=?1",
        [id.as_str()],|r|r.get(0)).optional()?;
    let config_revision = db.query_row("SELECT json_extract(value,'$.pinned_revisions.config') FROM views WHERE run_id=?1 AND collection='run' AND key='admission'",[id.as_str()], |r| r.get(0)).optional()?.flatten();
    let session = message.unwrap_or_else(|| id.as_str().replacen("run_", "ses_", 1));
    Ok(Identity {
        session: parse_id(session)?,
        workspace,
        config_revision,
    })
}
pub(crate) fn view(db: &Connection, id: &RunId, auth: &Authority) -> Result<RunView, RunError> {
    let p = journal::projection(db, id.as_str())?;
    let state = p.state.ok_or(RunError::NotFound)?;
    let ident = identity(db, id)?;
    auth.in_scope(ident.workspace.as_deref())?;
    Ok(RunView {
        id: id.clone(),
        state,
        generation: p.generation,
        last_seq: p.last_seq,
        session_id: ident.session,
    })
}

impl Store {
    /// Return a bounded keyset page in the caller's workspace. Unbound legacy runs are owner-only.
    pub fn list_runs(
        &self,
        auth: &Authority,
        after: Option<&RunId>,
        limit: usize,
    ) -> Result<Vec<RunView>, RunError> {
        auth.check(self, false)?;
        if !(1..=101).contains(&limit) {
            return Err(RunError::Invalid("invalid page limit"));
        }
        let mut stmt = self.connection.prepare(
            "SELECT p.run_id,p.value,coalesce(q.session_id,w.session_id,
                    (SELECT json_extract(m.value,'$.session_id') FROM views m
                     WHERE m.run_id=p.run_id AND m.collection='message' ORDER BY m.key LIMIT 1))
             FROM views p
             LEFT JOIN run_requests q ON q.run_id=p.run_id
             LEFT JOIN workflow_sessions w ON w.run_id=p.run_id
             LEFT JOIN managed_sessions s ON s.id=coalesce(q.session_id,w.session_id)
             LEFT JOIN fires f ON f.run_id=p.run_id
             LEFT JOIN schedule_revisions rev ON rev.id=f.schedule_id AND rev.revision=f.schedule_revision
             WHERE p.collection='run' AND p.key=p.run_id AND p.run_id>?1
               AND (?2 IS NULL OR coalesce(s.workspace,json_extract(rev.definition,'$.workspace_id'))=?2)
             ORDER BY p.run_id LIMIT ?3"
        )?;
        let rows = stmt.query_map(
            params![
                after.map_or("", RunId::as_str),
                auth.workspace.as_ref().map(WorkspaceId::as_str),
                limit as i64
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )?;
        rows.map(|row| {
            let (id, value, session) = row?;
            let p: Projection = serde_json::from_str(&value)?;
            let session = session.unwrap_or_else(|| id.replacen("run_", "ses_", 1));
            Ok(RunView {
                id: parse_id(id)?,
                session_id: parse_id(session)?,
                generation: p.generation,
                last_seq: p.last_seq,
                state: p.state.ok_or(Error::Invalid)?,
            })
        })
        .collect()
    }
}

fn key_valid(key: &str) -> bool {
    (22..=128).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_graphic())
}
pub(crate) fn fingerprint(body: &impl Serialize) -> Result<String, RunError> {
    Ok(format!("{:x}", Sha256::digest(serde_jcs::to_vec(body)?)))
}
pub(crate) fn cached<T: DeserializeOwned>(
    db: &Connection,
    auth: &Authority,
    operation: &str,
    key: &str,
    hash: &str,
) -> Result<Option<T>, RunError> {
    if !key_valid(key) {
        return Err(RunError::Invalid("invalid idempotency key"));
    }
    db.execute("DELETE FROM idempotency WHERE expires_at<=unixepoch()", [])?;
    let saved = db
        .query_row(
            "SELECT fingerprint,reply FROM idempotency WHERE actor=?1 AND operation=?2 AND key=?3",
            params![auth.principal.as_str(), operation, key],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    match saved {
        Some((prior, _)) if prior != hash => Err(RunError::Conflict(
            "idempotency key already used for another request",
        )),
        Some((_, reply)) => Ok(Some(serde_json::from_str(&reply)?)),
        None => Ok(None),
    }
}
pub(crate) fn remember(
    db: &Connection,
    auth: &Authority,
    operation: &str,
    key: &str,
    hash: &str,
    reply: &impl Serialize,
) -> Result<(), RunError> {
    db.execute(
        "INSERT INTO idempotency VALUES(?1,?2,?3,?4,?5,unixepoch()+86400)",
        params![
            auth.principal.as_str(),
            operation,
            key,
            hash,
            serde_json::to_string(reply)?
        ],
    )?;
    Ok(())
}
fn now(db: &Connection) -> Result<String, RunError> {
    Ok(
        db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| {
            r.get(0)
        })?,
    )
}

fn transition(
    db: &Connection,
    id: &RunId,
    to: RunState,
    reason: &str,
    pins: Option<Value>,
) -> Result<(), RunError> {
    let p = journal::projection(db, id.as_str())?;
    let mut data = json!({"from":p.state,"to":to,"reason":reason});
    if let Some(pins) = pins {
        data["pinned_revisions"] = pins;
    }
    let event = Event {
        version: 1,
        run_id: id.clone(),
        seq: p.last_seq.next().ok_or(Error::Invalid)?,
        generation: p.generation,
        kind: "run.transition".into(),
        at: now(db)?,
        data: serde_json::from_value(data)?,
        caused_by: None,
        effect_id: None,
        projection_delta_ref: None,
    };
    journal::append(db, p, &event)?;
    Ok(())
}
pub(crate) fn queue_available(db: &Connection, max: u32) -> Result<(), RunError> {
    let queued:i64=db.query_row("SELECT count(*) FROM views WHERE collection='run' AND key=run_id AND json_extract(value,'$.state')='queued'",[],|r|r.get(0))?;
    if queued >= i64::from(max) {
        return Err(RunError::Capacity);
    }
    Ok(())
}

impl Store {
    pub fn create_managed_session(
        &mut self,
        auth: &Authority,
        request: StartSession,
        key: &str,
    ) -> Result<SessionView, RunError> {
        self.create_session_with_profile(auth, request, key, None)
    }
    pub fn session_profile(&self, id: &SessionId) -> Result<Option<(String, String)>, RunError> {
        Ok(self
            .connection
            .query_row(
                "SELECT agent,model FROM session_profiles WHERE session_id=?1",
                [id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }
    pub fn create_session_with_profile(
        &mut self,
        auth: &Authority,
        request: StartSession,
        key: &str,
        profile: Option<(&str, &str)>,
    ) -> Result<SessionView, RunError> {
        auth.check(self, true)?;
        auth.in_scope(Some(request.workspace_id.as_str()))?;
        if request
            .title
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.chars().count() > 512)
        {
            return Err(RunError::Invalid("invalid session title"));
        }
        checkpoint_workspace(self, &request.workspace_id)?;
        let op = "/v1/sessions";
        let hash = match profile {
            Some(pair) => fingerprint(&(&request, pair))?,
            None => fingerprint(&request)?,
        };
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(reply) = cached(&tx, auth, op, key, &hash)? {
            return Ok(reply);
        }
        let id = parse_id(format!("ses_{}", ulid::Ulid::new()))?;
        let reply = SessionView {
            id,
            workspace_id: request.workspace_id,
            title: request.title,
        };
        tx.execute(
            "INSERT INTO managed_sessions VALUES(?1,?2,?3)",
            params![reply.id.as_str(), reply.workspace_id.as_str(), reply.title],
        )?;
        if let Some((agent, model)) = profile {
            tx.execute(
                "INSERT INTO session_profiles(session_id,agent,model) VALUES(?1,?2,?3)",
                params![reply.id.as_str(), agent, model],
            )?;
        }
        remember(&tx, auth, op, key, &hash, &reply)?;
        tx.commit()?;
        Ok(reply)
    }

    /// Persists a pending request; no runner or provider is invoked by admission.
    pub fn admit_run(
        &mut self,
        auth: &Authority,
        body: StartRun,
        key: &str,
        profile: Admission<'_>,
    ) -> Result<RunView, RunError> {
        self.admit_bound_run(auth, body, key, profile, None)
    }
    pub fn admit_bound_run(
        &mut self,
        auth: &Authority,
        body: StartRun,
        key: &str,
        profile: Admission<'_>,
        parent: Option<&ParentNode<'_>>,
    ) -> Result<RunView, RunError> {
        self.admit_with_uploads(auth, body, key, profile, parent, &[])
    }
    pub fn admit_with_uploads(
        &mut self,
        auth: &Authority,
        body: StartRun,
        key: &str,
        profile: Admission<'_>,
        parent: Option<&ParentNode<'_>>,
        uploads: &[crate::uploads::TextUpload],
    ) -> Result<RunView, RunError> {
        auth.check(self, true)?;
        if body.input.is_empty() || body.agent.is_empty() {
            return Err(RunError::Invalid("agent and input are required"));
        }
        let bytes = crate::uploads::validate(uploads)?;
        if body.input.len().saturating_add(bytes) > profile.max_input_bytes as usize
            || body.input.chars().count() > 65536
        {
            return Err(RunError::TooLarge);
        }
        if body.contract_revision.is_some() {
            return Err(RunError::Invalid(
                "no registered execution contract for this admission",
            ));
        }
        let workspace: String = self
            .connection
            .query_row(
                "SELECT workspace FROM managed_sessions WHERE id=?1",
                [body.session_id.as_str()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(RunError::NotFound)?;
        auth.in_scope(Some(&workspace))?;
        let workspace_revision = checkpoint_workspace(self, &parse_id(workspace.clone())?)?;
        let op = if parent.is_some() {
            "/internal/workflow/children"
        } else {
            "/v1/runs"
        };
        let hash = if uploads.is_empty() {
            fingerprint(&body)?
        } else {
            fingerprint(&(&body, uploads))?
        };
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(reply) = cached(&tx, auth, op, key, &hash)? {
            return Ok(reply);
        }
        queue_available(&tx, profile.max_queued)?;
        let agent = artifact::put(&tx, &self.blobs, "application/json", profile.agent_profile)?;
        let model = artifact::put(&tx, &self.blobs, "application/json", profile.model_profile)?;
        let input = artifact::put(
            &tx,
            &self.blobs,
            "application/json",
            &serde_json::to_vec(&body.input)?,
        )?;
        let run: RunId = parse_id(format!("run_{}", ulid::Ulid::new()))?;
        tx.execute(
            "INSERT INTO run_requests VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                run.as_str(),
                body.session_id.as_str(),
                body.agent,
                input.digest,
                workspace_revision,
                profile.config_revision
            ],
        )?;
        let mut pins = json!({"config":profile.config_revision,"agent":agent.digest,"adapter":model.digest,"workspace":workspace_revision,"input":input.digest});
        if !uploads.is_empty() {
            let scope = crate::uploads::UploadScope {
                principal: &auth.principal,
                session: &body.session_id,
                run: &run,
                workspace: &workspace,
                revision: &workspace_revision,
            };
            pins["attachments"] = json!(crate::uploads::pin(&tx, &self.blobs, scope, uploads)?);
        }
        transition(&tx, &run, RunState::Queued, "request_admitted", Some(pins))?;
        if let Some(parent) = parent {
            children::attach(
                &tx,
                parent,
                &run,
                profile.config_revision,
                &workspace_revision,
            )?;
        }
        let reply = view(&tx, &run, auth)?;
        remember(&tx, auth, op, key, &hash, &reply)?;
        if parent.is_none() && uploads.is_empty() {
            crate::keyed::record_acceptance(
                &tx,
                &self.blobs,
                auth,
                key,
                &hash,
                profile.config_revision,
                &reply,
            )?;
        }
        tx.commit()?;
        Ok(reply)
    }

    /// Confirm a browser draft only for its committed, still-retained admission receipt.
    pub fn confirms_message(
        &self,
        auth: &Authority,
        session: &SessionId,
        run: &RunId,
        key: &str,
    ) -> Result<bool, RunError> {
        auth.check(self, false)?;
        if !key_valid(key) {
            return Ok(false);
        }
        let result=self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM idempotency i JOIN run_requests r ON r.run_id=?4 AND r.session_id=?3
                JOIN managed_sessions s ON s.id=r.session_id
                WHERE i.actor=?1 AND i.operation='/v1/runs' AND i.key=?2 AND i.expires_at>unixepoch()
                  AND json_extract(i.reply,'$.id')=r.run_id AND json_extract(i.reply,'$.session_id')=r.session_id
                  AND (?5 IS NULL OR s.workspace=?5))",params![auth.principal.as_str(),key,session.as_str(),run.as_str(),auth.workspace.as_ref().map(WorkspaceId::as_str)],|r|r.get(0))?;
        Ok(result)
    }

    pub fn run_view(&self, auth: &Authority, id: &RunId) -> Result<RunView, RunError> {
        auth.check(self, false)?;
        view(&self.connection, id, auth)
    }
    pub fn run_page(
        &self,
        auth: &Authority,
        id: &RunId,
        after: Counter,
        limit: u16,
    ) -> Result<Vec<Event>, RunError> {
        let snapshot = self.run_view(auth, id)?;
        if limit == 0 || limit > 1000 {
            return Err(RunError::Invalid("invalid event page size"));
        }
        if after.get() > snapshot.last_seq.get() {
            return Err(RunError::Conflict("cursor beyond journal"));
        }
        Ok(self.events_after(id, after, limit)?)
    }

    pub fn control_run(
        &mut self,
        auth: &Authority,
        id: &RunId,
        request: ControlRequest<'_>,
    ) -> Result<RunView, RunError> {
        let ControlRequest {
            action: control,
            expected,
            key,
            config,
            queue_limit,
        } = request;
        auth.check(self, true)?;
        let before = self.run_view(auth, id)?;
        let ident = identity(&self.connection, id)?;
        if matches!(control, Control::Resume)
            && let Some(ws) = &ident.workspace
        {
            let revision = checkpoint_workspace(self, &parse_id(ws.clone())?)?;
            let pinned:Option<String>=self.connection.query_row("SELECT json_extract(value,'$.pinned_revisions.workspace') FROM views WHERE collection='run' AND key='admission' AND run_id=?1",[id.as_str()],|r|r.get(0)).optional()?.flatten();
            if pinned.as_deref() != Some(&revision) {
                return Err(RunError::Denied);
            }
        }
        if matches!(control, Control::Resume)
            && let Some(checkpoint) = self.last_run_checkpoint(id, before.last_seq)?
        {
            self.read_artifact(&checkpoint)
                .map_err(|_| RunError::Conflict("checkpoint unavailable"))?;
        }
        let action = match control {
            Control::Cancel => "cancel",
            Control::Resume => "resume",
        };
        let op = format!("/v1/runs/{}/{action}", id.as_str());
        let hash = fingerprint(&json!({"expected_seq":expected}))?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(required) = ident.config_revision
            && matches!(control, Control::Resume)
            && config != Some(required.as_str())
        {
            return Err(RunError::Denied);
        }
        if let Some(reply) = cached(&tx, auth, &op, key, &hash)? {
            return Ok(reply);
        }
        if expected != before.last_seq {
            return Err(RunError::Conflict("stale expected sequence"));
        }
        let p = journal::projection(&tx, id.as_str())?;
        match control {
            Control::Cancel => cancel(&tx, id, p)?,
            Control::Resume => resume(&tx, id, p, queue_limit)?,
        }
        let reply = view(&tx, id, auth)?;
        remember(&tx, auth, &op, key, &hash, &reply)?;
        tx.commit()?;
        Ok(reply)
    }
}

fn settled(db: &Connection, id: &RunId) -> Result<bool, RunError> {
    Ok(!db.query_row("SELECT EXISTS(SELECT 1 FROM views WHERE run_id=?1 AND collection='effect' AND json_extract(value,'$.to') NOT IN ('succeeded','failed','unsent','denied'))",[id.as_str()],|r|r.get::<_,bool>(0))?)
}
pub(crate) fn cancel(db: &Connection, id: &RunId, p: Projection) -> Result<(), RunError> {
    for child in children::unsettled(db, id)? {
        let child_projection = journal::projection(db, child.as_str())?;
        cancel(db, &child, child_projection)?;
    }
    use RunState::{BlockedUnknown, Cancelled, Cancelling, Failed, Interrupted, Queued, Succeeded};
    match p.state.ok_or(RunError::NotFound)? {
        BlockedUnknown if !p.cancel_requested => {
            transition(db, id, BlockedUnknown, "cancel_requested", None)
        }
        BlockedUnknown | Cancelling | Cancelled => Ok(()),
        Failed | Succeeded => Err(RunError::Conflict("run already terminal")),
        state => {
            transition(db, id, Cancelling, "cancel_requested", None)?;
            if matches!(state, Queued | Interrupted) && !p.attempt_active && settled(db, id)? {
                transition(db, id, Cancelled, "quiescent", None)?;
            }
            Ok(())
        }
    }
}
fn resume(db: &Connection, id: &RunId, p: Projection, max: u32) -> Result<(), RunError> {
    if p.state == Some(RunState::BlockedUnknown) || !settled(db, id)? {
        return Err(RunError::Unknown);
    }
    if p.state != Some(RunState::Interrupted) {
        return Err(RunError::Conflict("resume requires an interrupted run"));
    }
    if p.cancel_requested {
        transition(db, id, RunState::Cancelling, "cancel_latched", None)?;
        transition(db, id, RunState::Cancelled, "quiescent", None)
    } else {
        queue_available(db, max)?;
        transition(db, id, RunState::Queued, "resume_requested", None)
    }
}

mod children;
mod worker;
pub(crate) use children::close_restored_children;
pub use children::{ChildView, ParentNode};
pub use worker::PendingText;
