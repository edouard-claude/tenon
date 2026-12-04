//! Operator inspection and revision-checked schedule management in embedded and HTTP modes.
use super::{
    Backend, Client, Error, Result,
    management::{Snapshot, check_name, resource_error, valid_revision},
    operator::Page,
};
use serde_json::{Value, json};
pub use tenon_core::ScheduleId;
pub use tenon_store::integrations::ProfileSelection;
use tenon_store::integrations::{Change, IntegrationSnapshot, Registry};
pub use tenon_store::schedules::ScheduleDefinition;
use tenon_store::{Store, schedules::ScheduleStoreError};

const LIMIT: usize = 4 << 20;

fn service(status: u16, code: &str) -> Error {
    Error::Service {
        status,
        code: code.into(),
    }
}

fn schedule_error(error: ScheduleStoreError) -> Error {
    match error {
        ScheduleStoreError::Request(e) => e.into(),
        ScheduleStoreError::Precondition => service(412, "precondition_failed"),
        ScheduleStoreError::NotFound => service(404, "not_found"),
        ScheduleStoreError::Unavailable => service(409, "workspace_unavailable"),
        ScheduleStoreError::Size => service(413, "too_large"),
        ScheduleStoreError::Invalid(_)
        | ScheduleStoreError::Json(_)
        | ScheduleStoreError::Trigger(_) => service(422, "invalid_schedule"),
        _ => Error::Unavailable,
    }
}

fn registry_error(error: tenon_store::Error) -> Error {
    match error {
        tenon_store::Error::UnknownPlugin | tenon_store::Error::Invalid => {
            service(404, "not_found")
        }
        tenon_store::Error::Stale => service(409, "stale_revision"),
        _ => Error::Unavailable,
    }
}

#[derive(Clone, Copy)]
enum Collection {
    Schedules,
    Plugins,
    Mcp,
    Audit,
}

impl Collection {
    fn path(self) -> &'static str {
        match self {
            Self::Schedules => "schedules",
            Self::Plugins => "plugins",
            Self::Mcp => "mcp",
            Self::Audit => "audit",
        }
    }
    fn next(self, db: &Store, cursor: Option<&str>) -> Result<Option<Value>> {
        match self {
            Self::Schedules => db
                .schedules(cursor, 1)
                .map_err(schedule_error)?
                .items
                .pop()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|_| Error::Protocol),
            Self::Plugins => db
                .plugin_ids(cursor.unwrap_or(""), 1)
                .map_err(registry_error)?
                .pop()
                .map(|id| db.public_plugin(&id).map_err(registry_error))
                .transpose(),
            Self::Mcp => db
                .mcp_list(cursor, 1)
                .map_err(registry_error)?
                .pop()
                .map(|c| db.public_mcp(&c.name).map_err(registry_error))
                .transpose(),
            Self::Audit => {
                let after = cursor
                    .map(str::parse::<u64>)
                    .transpose()
                    .map_err(|_| Error::Protocol)?
                    .unwrap_or(0);
                Ok(db
                    .audit_page(after, 1)
                    .map_err(|_| Error::Unavailable)?
                    .pop())
            }
        }
    }
}

fn snapshot(body: Value) -> Result<Snapshot> {
    let revision = body["revision"]
        .as_str()
        .filter(|r| valid_revision(r))
        .ok_or(Error::Protocol)?
        .to_owned();
    Ok(Snapshot { revision, body })
}

fn convert(data: IntegrationSnapshot) -> Snapshot {
    Snapshot {
        body: data.body,
        revision: data.revision,
    }
}
impl Client {
    pub async fn doctor(&self) -> Result<Value> {
        match &self.0 {
            Backend::Remote(h) => h.get("doctor").await,
            Backend::Embedded(e) => {
                e.owner(|db, inner| {
                    db.verify_projections().map_err(|_| Error::Unavailable)?;
                    Ok(tenon_runtime::diagnostics::report(Some(&inner.config())))
                })
                .await
            }
        }
    }
    pub async fn audit(&self, cursor: Option<&str>, limit: u8) -> Result<Page> {
        self.integration_page(Collection::Audit, cursor, limit)
            .await
    }
    pub async fn schedules(&self, cursor: Option<&str>, limit: u8) -> Result<Page> {
        self.integration_page(Collection::Schedules, cursor, limit)
            .await
    }
    pub async fn plugins(&self, cursor: Option<&str>, limit: u8) -> Result<Page> {
        self.integration_page(Collection::Plugins, cursor, limit)
            .await
    }
    pub async fn mcp_connections(&self, cursor: Option<&str>, limit: u8) -> Result<Page> {
        self.integration_page(Collection::Mcp, cursor, limit).await
    }
    pub async fn plugin(&self, id: &str) -> Result<Value> {
        Ok(self.plugin_snapshot(id).await?.body)
    }
    pub async fn mcp_connection(&self, id: &str) -> Result<Value> {
        Ok(self.mcp_snapshot(id).await?.body)
    }
    pub async fn plugin_snapshot(&self, id: &str) -> Result<Snapshot> {
        self.integration_snapshot(Registry::Plugins, id).await
    }
    pub async fn mcp_snapshot(&self, id: &str) -> Result<Snapshot> {
        self.integration_snapshot(Registry::Mcp, id).await
    }
    async fn integration_snapshot(&self, registry: Registry, id: &str) -> Result<Snapshot> {
        check_name(id)?;
        let group = match registry {
            Registry::Mcp => "mcp",
            Registry::Plugins => "plugins",
        };
        match &self.0 {
            Backend::Remote(h) => h.snapshot(&format!("{group}/{id}")).await,
            Backend::Embedded(e) => {
                let id = id.to_owned();
                e.owner(move |db, _| {
                    db.integration_snapshot(registry, &id)
                        .map(convert)
                        .map_err(resource_error)
                })
                .await
            }
        }
    }
    /// Stage an exact manifest previously approved by the host's local component installer.
    pub async fn stage_plugin(
        &self,
        id: &str,
        expected: Option<&str>,
        manifest: &Value,
        key: &str,
    ) -> Result<Snapshot> {
        if manifest["id"].as_str() != Some(id) {
            return Err(service(400, "invalid_request"));
        }
        self.change_integration(
            id,
            expected,
            Change::plugin_manifest(manifest)?,
            manifest.clone(),
            key,
        )
        .await
    }
    pub async fn activate_plugin(
        &self,
        id: &str,
        expected: &str,
        enabled: bool,
        key: &str,
    ) -> Result<Snapshot> {
        self.change_integration(
            id,
            Some(expected),
            Change::PluginActivation(enabled),
            json!({"enabled":enabled}),
            key,
        )
        .await
    }
    /// Name and revision must identify a profile approved by the local owner.
    pub async fn select_mcp_profile(
        &self,
        id: &str,
        expected: Option<&str>,
        profile: &ProfileSelection,
        key: &str,
    ) -> Result<Snapshot> {
        self.change_integration(
            id,
            expected,
            Change::McpProfile(profile.clone()),
            serde_json::to_value(profile).map_err(|_| Error::Protocol)?,
            key,
        )
        .await
    }
    async fn change_integration(
        &self,
        id: &str,
        expected: Option<&str>,
        change: Change,
        body: Value,
        key: &str,
    ) -> Result<Snapshot> {
        check_name(id)?;
        if expected.is_some_and(|s| !valid_revision(s)) {
            return Err(Error::Protocol);
        }
        match &self.0 {
            Backend::Remote(h) => match change {
                Change::PluginRevision(_) => {
                    h.put(&format!("plugins/{id}"), expected, key, &body).await
                }
                Change::PluginActivation(_) => {
                    h.post_snapshot(
                        &format!("plugins/{id}/activation"),
                        expected.ok_or(Error::Protocol)?,
                        key,
                        &body,
                    )
                    .await
                }
                Change::McpProfile(_) => h.put(&format!("mcp/{id}"), expected, key, &body).await,
            },
            Backend::Embedded(e) => {
                let (id, expected, key) =
                    (id.to_owned(), expected.map(str::to_owned), key.to_owned());
                e.owner(move |db, _| {
                    db.mutate_integration(&id, &change, expected.as_deref(), &key)
                        .map(convert)
                        .map_err(resource_error)
                })
                .await
            }
        }
    }
    async fn integration_page(
        &self,
        collection: Collection,
        cursor: Option<&str>,
        limit: u8,
    ) -> Result<Page> {
        if !(1..=100).contains(&limit)
            || cursor.is_some_and(|s| {
                s.is_empty()
                    || s.len() > 512
                    || !s
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
        {
            return Err(Error::Protocol);
        }
        match &self.0 {
            Backend::Remote(h) => {
                let mut path = format!("{}?limit={limit}", collection.path());
                if let Some(cursor) = cursor {
                    path.push_str("&cursor=");
                    path.push_str(cursor);
                }
                h.get(&path).await
            }
            Backend::Embedded(e) => {
                let mut after = cursor.map(str::to_owned);
                e.owner(move |db, _| {
                    let mut items = Vec::new();
                    let mut bytes = 0;
                    let mut next_cursor = None;
                    while let Some(item) = collection.next(db, after.as_deref())? {
                        if items.len() == usize::from(limit) {
                            next_cursor = after;
                            break;
                        }
                        bytes += serde_json::to_vec(&item)
                            .map_err(|_| Error::Protocol)?
                            .len();
                        if bytes > LIMIT {
                            if matches!(collection, Collection::Plugins) {
                                return Err(service(413, "page_limit"));
                            }
                            if !items.is_empty() {
                                next_cursor = after;
                                break;
                            }
                        }
                        after = Some(item["id"].as_str().ok_or(Error::Protocol)?.to_owned());
                        items.push(item);
                    }
                    Ok(Page { items, next_cursor })
                })
                .await
            }
        }
    }
    pub async fn schedule(&self, id: &ScheduleId) -> Result<Snapshot> {
        match &self.0 {
            Backend::Remote(h) => h.snapshot(&format!("schedules/{}", id.as_str())).await,
            Backend::Embedded(e) => {
                let id = id.clone();
                e.owner(move |db, _| {
                    snapshot(
                        serde_json::to_value(db.schedule(&id).map_err(schedule_error)?)
                            .map_err(|_| Error::Protocol)?,
                    )
                })
                .await
            }
        }
    }
    pub async fn create_schedule(
        &self,
        definition: &ScheduleDefinition,
        key: &str,
    ) -> Result<Snapshot> {
        self.save_schedule(None, definition, key).await
    }
    pub async fn replace_schedule(
        &self,
        id: &ScheduleId,
        revision: &str,
        definition: &ScheduleDefinition,
        key: &str,
    ) -> Result<Snapshot> {
        if !valid_revision(revision) {
            return Err(Error::Protocol);
        }
        self.save_schedule(Some((id, revision)), definition, key)
            .await
    }
    async fn save_schedule(
        &self,
        expected: Option<(&ScheduleId, &str)>,
        definition: &ScheduleDefinition,
        key: &str,
    ) -> Result<Snapshot> {
        let body = serde_json::to_value(definition).map_err(|_| Error::Protocol)?;
        let def =
            ScheduleDefinition::parse(&serde_json::to_vec(&body).map_err(|_| Error::Protocol)?)
                .map_err(schedule_error)?;
        match &self.0 {
            Backend::Remote(h) => match expected {
                Some((id, rev)) => {
                    h.put(&format!("schedules/{}", id.as_str()), Some(rev), key, &body)
                        .await
                }
                None => snapshot(h.post("schedules", &body, key).await?),
            },
            Backend::Embedded(e) => {
                let expected = expected.map(|(id, rev)| (id.clone(), rev.to_owned()));
                let key = key.to_owned();
                e.owner(move |db, _| {
                    let prior = expected.as_ref().map(|(id, rev)| (id, rev.as_str()));
                    snapshot(
                        db.mutate_schedule(
                            prior,
                            &key,
                            &def,
                            tenon_store::schedules::Timestamp::now(),
                        )
                        .map_err(schedule_error)?,
                    )
                })
                .await
            }
        }
    }
}
