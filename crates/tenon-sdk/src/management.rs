//! Owner-scoped versioned resources and durable session workflows, embedded or over HTTP.
use super::{Backend, Client, Counter, Error, Result, RunHandle, RunId, RunView, SessionId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
pub use tenon_runtime::workflow::SessionLaunch;
use tenon_runtime::{chat, config::ConfigRevision, contracts, settings};
use tenon_store::{
    definitions::{DefinitionError, WorkflowResource},
    resources::ResourceError,
};

#[derive(Clone, Debug)]
pub enum Resource {
    Settings,
    Agent(String),
    Model(String),
    Contract(String),
    Workflow(String),
    Layout(String),
}
impl Resource {
    fn path(&self) -> Result<String> {
        let (group, id) = match self {
            Self::Settings => return Ok("settings".into()),
            Self::Agent(n) => ("agents", n),
            Self::Model(n) => ("models", n),
            Self::Contract(n) => ("contracts", n),
            Self::Workflow(n) | Self::Layout(n) => ("workflows", n),
        };
        check_name(id)?;
        Ok(if matches!(self, Self::Layout(_)) {
            format!("{group}/{id}/layout")
        } else {
            format!("{group}/{id}")
        })
    }
    fn settings(&self) -> Option<settings::Resource<'_>> {
        match self {
            Self::Settings => Some(settings::Resource::Settings),
            Self::Agent(n) => Some(settings::Resource::Agent(n)),
            Self::Model(n) => Some(settings::Resource::Model(n)),
            _ => None,
        }
    }
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub revision: String,
    pub body: Value,
}
pub(super) fn valid_revision(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}
pub(super) fn check_name(s: &str) -> Result<()> {
    if s.len() > 64
        || !s.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || !s
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err(Error::Protocol);
    }
    Ok(())
}
fn service(status: u16, code: &str) -> Error {
    Error::Service {
        status,
        code: code.into(),
    }
}
fn definition(e: DefinitionError) -> Error {
    match e {
        DefinitionError::NotFound => service(404, "not_found"),
        DefinitionError::Precondition => service(412, "precondition_failed"),
        DefinitionError::IdempotencyConflict => service(409, "idempotency_conflict"),
        DefinitionError::WorkflowChanged => service(409, "workflow_changed"),
        DefinitionError::Size => service(413, "too_large"),
        DefinitionError::Json(_) | DefinitionError::Limit => service(400, "invalid_request"),
        DefinitionError::Sql(_) => Error::Unavailable,
        _ => service(422, "invalid_definition"),
    }
}
pub(super) fn resource_error(e: ResourceError) -> Error {
    match e {
        ResourceError::Precondition => service(412, "precondition_failed"),
        ResourceError::Run(e) => e.into(),
        _ => Error::Unavailable,
    }
}
fn settings_error(e: settings::Error) -> Error {
    match e {
        settings::Error::NotFound => service(404, "not_found"),
        settings::Error::Conflict => service(409, "conflict"),
        settings::Error::Precondition => service(412, "precondition_failed"),
        settings::Error::Size => service(413, "too_large"),
        settings::Error::Invalid => service(422, "invalid_config"),
        _ => Error::Unavailable,
    }
}
fn chat_error(e: chat::ChatError) -> Error {
    match e {
        chat::ChatError::Input("unknown chat session") => service(404, "not_found"),
        chat::ChatError::Input(_) => service(422, "invalid_request"),
        chat::ChatError::Conflict(_) => service(409, "conflict"),
        _ => Error::Unavailable,
    }
}
fn wire(v: impl Serialize) -> Result<Value> {
    serde_json::to_value(v).map_err(|_| Error::Protocol)
}
fn snapshot(body: Value) -> Result<Snapshot> {
    Ok(Snapshot {
        revision: body["revision"].as_str().ok_or(Error::Protocol)?.into(),
        body,
    })
}
impl Client {
    pub async fn resource(&self, target: Resource) -> Result<Snapshot> {
        let path = target.path()?;
        match &self.0 {
            Backend::Remote(h) => h.snapshot(&path).await,
            Backend::Embedded(e) => {
                e.owner(move |db, inner| {
                    if let Some(r) = target.settings() {
                        let view = settings::get(&inner.path, r).map_err(settings_error)?;
                        return Ok(Snapshot {
                            body: view.body,
                            revision: view.revision,
                        });
                    }
                    match target {
                        Resource::Contract(id) => {
                            snapshot(db.named_contract(&id).map_err(resource_error)?)
                        }
                        Resource::Workflow(id) => {
                            snapshot(wire(db.workflow(&id, None).map_err(definition)?)?)
                        }
                        Resource::Layout(id) => {
                            let v = db.workflow_layout(&id).map_err(definition)?;
                            Ok(Snapshot {
                                revision: v.revision,
                                body: wire(v.definition)?,
                            })
                        }
                        _ => Err(Error::Protocol),
                    }
                })
                .await
            }
        }
    }
    /// Use None to require absence and Some(revision) to replace an exact version.
    pub async fn put_resource(
        &self,
        target: Resource,
        expected: Option<&str>,
        key: &str,
        body: Value,
    ) -> Result<Snapshot> {
        let path = target.path()?;
        if expected.is_some_and(|s| !valid_revision(s))
            || expected.is_none() && matches!(target, Resource::Settings | Resource::Layout(_))
        {
            return Err(Error::Protocol);
        }
        if !(22..=128).contains(&key.len())
            || !key.bytes().all(|b| b.is_ascii_graphic() && b != b',')
        {
            return Err(Error::Protocol);
        }
        match &self.0 {
            Backend::Remote(h) => h.put(&path, expected, key, &body).await,
            Backend::Embedded(e) => {
                let expected = expected.map(str::to_owned);
                let key = key.to_owned();
                e.owner(move |db, inner| {
                    let expected = expected.as_deref();
                    if let Some(r) = target.settings() {
                        let v = settings::put(db, &inner.path, r, expected, &key, body)
                            .map_err(settings_error)?;
                        let config =
                            ConfigRevision::load(&inner.path).map_err(|_| Error::Unavailable)?;
                        *inner.config.write().unwrap_or_else(|e| e.into_inner()) =
                            std::sync::Arc::new(config);
                        return Ok(Snapshot {
                            body: v.body,
                            revision: v.revision,
                        });
                    }
                    let bytes = serde_json::to_vec(&body).map_err(|_| Error::Protocol)?;
                    let (name, which) = match target {
                        Resource::Contract(id) => {
                            let revision = contracts::publish_with_registered_rules(db, &bytes)
                                .map_err(|e| match e {
                                    contracts::Error::Store(
                                        tenon_store::Error::ArtifactNotFound,
                                    ) => service(422, "verifier_unavailable"),
                                    contracts::Error::Store(_) => Error::Unavailable,
                                    _ => service(400, "invalid_request"),
                                })?;
                            return snapshot(
                                db.bind_contract(&id, &revision, expected, &key)
                                    .map_err(resource_error)?,
                            );
                        }
                        Resource::Workflow(id) => (id, WorkflowResource::Definition),
                        Resource::Layout(id) => (id, WorkflowResource::Layout),
                        _ => return Err(Error::Protocol),
                    };
                    let layout = matches!(which, WorkflowResource::Layout);
                    let v = db
                        .put_workflow_resource(
                            &inner.authority.principal,
                            &name,
                            which,
                            &key,
                            expected,
                            &bytes,
                        )
                        .map_err(definition)?;
                    Ok(Snapshot {
                        revision: v.etag,
                        body: if layout {
                            v.body["definition"].clone()
                        } else {
                            v.body
                        },
                    })
                })
                .await
            }
        }
    }
    pub async fn export_session(&self, id: &SessionId) -> Result<Value> {
        match &self.0 {
            Backend::Remote(h) => h.get(&format!("sessions/{}/export", id.as_str())).await,
            Backend::Embedded(e) => {
                let id = id.clone();
                e.owner(move |db, _| {
                    let mut v = wire(chat::export(db, &id).map_err(chat_error)?)?;
                    v["managed"] = json!(
                        db.managed_session_exists(&id)
                            .map_err(|_| Error::Unavailable)?
                    );
                    Ok(v)
                })
                .await
            }
        }
    }
    pub async fn fork_session(
        &self,
        session: &SessionId,
        run: &RunId,
        seq: Counter,
        key: &str,
    ) -> Result<Value> {
        match &self.0 {
            Backend::Remote(h) => {
                h.post(
                    &format!("sessions/{}/fork", session.as_str()),
                    &json!({"source_run":run,"source_seq":seq}),
                    key,
                )
                .await
            }
            Backend::Embedded(e) => {
                let (id, run, key) = (session.clone(), run.clone(), key.to_owned());
                e.owner(move |db, _| {
                    wire(chat::fork_keyed(db, &id, &run, seq, &key).map_err(chat_error)?)
                })
                .await
            }
        }
    }
    pub async fn start_workflow(
        &self,
        name: &str,
        request: SessionLaunch,
        key: &str,
    ) -> Result<RunHandle> {
        check_name(name)?;
        if !valid_revision(&request.revision) {
            return Err(Error::Protocol);
        }
        let v: RunView = match &self.0 {
            Backend::Remote(h) => {
                h.post(&format!("workflows/{name}/run"), &request, key)
                    .await?
            }
            Backend::Embedded(e) => {
                let (name, key) = (name.to_owned(), key.to_owned());
                e.owner(move |db, inner| {
                    tenon_runtime::workflow::admit_in_session(
                        db,
                        &name,
                        request,
                        &key,
                        Some(&inner.config()),
                    )
                    .map_err(|e| match e {
                        tenon_runtime::workflow::Error::Run(e) => e.into(),
                        tenon_runtime::workflow::Error::Definition(e) => definition(e),
                        tenon_runtime::workflow::Error::Denied => service(403, "denied"),
                        tenon_runtime::workflow::Error::Store(_) => Error::Unavailable,
                        _ => service(400, "invalid_request"),
                    })
                })
                .await?
            }
        };
        Ok(self.run(v.id))
    }
}

impl Client {
    /// Page cursors are opaque and belong to the client backend and collection that returned them.
    pub async fn list_resources(
        &self,
        kind: super::operator::Catalog,
        cursor: Option<&str>,
        limit: u8,
    ) -> Result<super::operator::Page> {
        use super::operator::{Catalog, Page};
        if !(1..=100).contains(&limit)
            || cursor.is_some_and(|s| {
                s.is_empty()
                    || s.len() > 512
                    || !s
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            })
        {
            return Err(Error::Protocol);
        }
        match &self.0 {
            Backend::Remote(h) => {
                let mut path = format!("{}?limit={limit}", kind.path());
                if let Some(c) = cursor {
                    path.push_str("&cursor=");
                    path.push_str(c);
                }
                h.get(&path).await
            }
            Backend::Embedded(e) => {
                let cursor = cursor.map(str::to_owned);
                e.owner(move |db, inner| {
                    let mut items = Vec::new();
                    let key = inner.pagination_key.as_bytes();
                    let actor = &inner.authority.principal;
                    let after = cursor
                        .map(|c| {
                            tenon_runtime::pagination::decode(key, actor, kind.path(), &c)
                                .ok_or_else(|| service(400, "invalid_request"))
                        })
                        .transpose()?
                        .unwrap_or_default();
                    let mut size = 0;
                    let mut more = false;
                    let mut push = |v: Value| -> Result<bool> {
                        let n = serde_json::to_vec(&v).map_err(|_| Error::Protocol)?.len();
                        if items.len() == usize::from(limit)
                            || (!items.is_empty() && size + n > 4 << 20)
                        {
                            more = true;
                            return Ok(false);
                        }
                        size += n;
                        items.push(v);
                        Ok(true)
                    };
                    match kind {
                        Catalog::Runs => {
                            let after = if after.is_empty() {
                                None
                            } else {
                                Some(after.parse().map_err(|_| Error::Protocol)?)
                            };
                            for v in db.list_runs(
                                &inner.authority,
                                after.as_ref(),
                                usize::from(limit) + 1,
                            )? {
                                if !push(wire(v)?)? {
                                    break;
                                }
                            }
                        }
                        Catalog::Workspaces => {
                            let after = if after.is_empty() {
                                None
                            } else {
                                Some(after.parse().map_err(|_| Error::Protocol)?)
                            };
                            for v in db
                                .workspace_records(after.as_ref(), usize::from(limit) + 1)
                                .map_err(|_| Error::Unavailable)?
                            {
                                if !push(v)? {
                                    break;
                                }
                            }
                        }
                        Catalog::Workflows => {
                            let mut next = Some(after);
                            while let Some(last) = next {
                                let page = db.workflows(Some(&last), 1).map_err(definition)?;
                                if let Some(v) = page.items.into_iter().next()
                                    && !push(wire(v)?)?
                                {
                                    break;
                                }
                                next = page.next_cursor;
                            }
                        }
                        Catalog::Contracts => {
                            for name in db
                                .contract_names(&after, limit + 1)
                                .map_err(resource_error)?
                            {
                                if !push(db.named_contract(&name).map_err(resource_error)?)? {
                                    break;
                                }
                            }
                        }
                        Catalog::Sessions => {
                            let after = if after.is_empty() {
                                None
                            } else {
                                Some(after.parse().map_err(|_| Error::Protocol)?)
                            };
                            for id in db
                                .session_ids_after(after.as_ref(), u16::from(limit) + 1)
                                .map_err(|_| Error::Unavailable)?
                            {
                                if !push(json!({"id":id}))? {
                                    break;
                                }
                            }
                        }
                        Catalog::Agents | Catalog::Models => {
                            let cfg = inner.config();
                            let map = cfg.document()[kind.path()]
                                .as_object()
                                .ok_or(Error::Protocol)?;
                            let mut keys = map
                                .keys()
                                .filter(|k| k.as_str() > after.as_str())
                                .collect::<Vec<_>>();
                            keys.sort_unstable();
                            for id in keys {
                                let r = if matches!(kind, Catalog::Agents) {
                                    settings::Resource::Agent(id)
                                } else {
                                    settings::Resource::Model(id)
                                };
                                if !push(
                                    settings::active_view(&cfg, r).map_err(settings_error)?.body,
                                )? {
                                    break;
                                }
                            }
                        }
                    }
                    let next_cursor = more
                        .then(|| {
                            items.last().and_then(|v| v["id"].as_str()).map(|last| {
                                tenon_runtime::pagination::encode(key, actor, kind.path(), last)
                            })
                        })
                        .flatten();
                    Ok(Page { items, next_cursor })
                })
                .await
            }
        }
    }
}
