//! Operator inspection and revision-checked schedule management in embedded and HTTP modes.
use super::{
    Backend, Client, Error, Result,
    management::{Snapshot, check_name, valid_revision},
    operator::Page,
};
use serde_json::Value;
pub use tenon_core::ScheduleId;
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
    Audit,
}

impl Collection {
    fn path(self) -> &'static str {
        match self {
            Self::Schedules => "schedules",
            Self::Plugins => "plugins",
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
    pub async fn plugin(&self, id: &str) -> Result<Value> {
        check_name(id)?;
        match &self.0 {
            Backend::Remote(h) => h.get(&format!("plugins/{id}")).await,
            Backend::Embedded(e) => {
                let id = id.to_owned();
                e.owner(move |db, _| db.public_plugin(&id).map_err(registry_error))
                    .await
            }
        }
    }
    pub async fn mcp_connection(&self, id: &str) -> Result<Value> {
        check_name(id)?;
        match &self.0 {
            Backend::Remote(h) => h.get(&format!("mcp/{id}")).await,
            Backend::Embedded(e) => {
                let id = id.to_owned();
                e.owner(move |db, _| db.public_mcp(&id).map_err(registry_error))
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
                        db.mutate_schedule(prior, &key, &def, std::time::SystemTime::now().into())
                            .map_err(schedule_error)?,
                    )
                })
                .await
            }
        }
    }
}
