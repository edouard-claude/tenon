//! Schedule definitions, durable UTC cursors and atomic fire/run admission.
use crate::{Store, journal};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
use tenon_core::{Counter, PrincipalId, RunId, ScheduleId, WorkspaceId};
use tenon_kernel::Projection;
use tenon_protocol::{
    Event, RunState,
    json::{canonical, parse_strict},
};
use tenon_scheduler::{Disposition, Misfire, Plan, Schedule, TriggerDefinition};
pub use tenon_scheduler::{FireInstant, Timestamp, parse_rfc3339};
use thiserror::Error;

const MAX_BYTES: usize = 4 * 1024 * 1024;
// SQLite uses these strings as ordered keys.
fn schedule_key(at: impl Into<FireInstant>) -> String {
    at.into().key()
}

static SCHEMA: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema = serde_json::from_str(include_str!(
        "../../../specification/schemas/schedule.schema.json"
    ))
    .expect("bundled schedule schema is JSON");
    jsonschema::validator_for(&schema).expect("bundled schedule schema compiles")
});

#[derive(Debug, Error)]
pub enum ScheduleStoreError {
    #[error(transparent)]
    Request(#[from] crate::runs::RunError),
    #[error("invalid schedule at {0}")]
    Invalid(String),
    #[error("schedule or pinned workflow revision not found")]
    NotFound,
    #[error("expected revision does not match the current schedule")]
    Precondition,
    #[error("scheduled authority or workspace unavailable")]
    Unavailable,
    #[error("schedule exceeds 4 MiB")]
    Size,
    #[error("inconsistent scheduler database")]
    Inconsistent,
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Journal(#[from] crate::Error),
    #[error(transparent)]
    Trigger(#[from] tenon_scheduler::ScheduleError),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleDefinition {
    pub workflow_revision: String,
    pub workspace_id: WorkspaceId,
    pub inputs: Map<String, Value>,
    pub trigger: TriggerDefinition,
    pub misfire: Misfire,
    pub lookback_seconds: u32,
    pub enabled: bool,
}

impl ScheduleDefinition {
    pub fn parse(bytes: &[u8]) -> Result<Self, ScheduleStoreError> {
        if bytes.len() > MAX_BYTES {
            return Err(ScheduleStoreError::Size);
        }
        let value = parse_strict(bytes)?;
        SCHEMA
            .validate(&value)
            .map_err(|e| ScheduleStoreError::Invalid(e.instance_path().to_string()))?;
        let definition: Self = serde_json::from_value(value)?;
        definition.scheduler()?;
        Ok(definition)
    }
    fn scheduler(&self) -> Result<Schedule, ScheduleStoreError> {
        Ok(Schedule::new(
            self.trigger.clone().try_into()?,
            self.misfire,
            self.lookback_seconds,
        )?)
    }
}

#[derive(Debug, Serialize)]
pub struct ScheduleView {
    pub id: ScheduleId,
    pub revision: String,
    pub status: &'static str,
    pub definition: ScheduleDefinition,
}
#[derive(Debug, Serialize)]
pub struct SchedulePage {
    pub items: Vec<ScheduleView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

pub struct LaunchScope<'a> {
    pub principal: &'a PrincipalId,
    pub workspace: &'a WorkspaceId,
    pub workflow_revision: &'a str,
}

/// A denied tick records its disposition. An unavailable authority interrupts the transaction
/// so a later coordinator can retry with the same cursor and fire identity.
pub enum Authorization {
    Allowed {
        workspace_revision: String,
        policy_revision: String,
    },
    Denied,
    Unavailable,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FireStatus {
    Admitted,
    Misfire,
    Overlap,
    Denied,
}
impl FireStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Misfire => "misfire",
            Self::Overlap => "overlap",
            Self::Denied => "denied",
        }
    }
}
#[derive(Debug, Serialize)]
pub struct FireRecord {
    pub scheduled_utc: FireInstant,
    pub status: FireStatus,
    pub run_id: Option<RunId>,
}

#[derive(Debug, Serialize)]
pub struct Tick {
    pub through: FireInstant,
    pub fires: Vec<FireRecord>,
}

#[derive(Debug, Serialize)]
pub struct ScheduledLaunch {
    pub schedule_id: ScheduleId,
    pub scheduled_utc: FireInstant,
    pub schedule_revision: String,
    pub principal: PrincipalId,
    pub workflow_id: String,
    pub definition: ScheduleDefinition,
    pub workspace_revision: String,
    pub policy_revision: String,
}

struct Head {
    view: ScheduleView,
    principal: PrincipalId,
    cursor: FireInstant,
    last_run: Option<String>,
}

fn head(db: &Connection, id: &ScheduleId) -> Result<Head, ScheduleStoreError> {
    let (revision, raw, principal, cursor, last_run): (
        String,
        String,
        String,
        String,
        Option<String>,
    ) = db
        .query_row(
            "SELECT s.revision,r.definition,s.principal,s.cursor_utc,s.last_run_id FROM schedules s
         JOIN schedule_revisions r ON r.id=s.id AND r.revision=s.revision WHERE s.id=?1",
            [id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?
        .ok_or(ScheduleStoreError::NotFound)?;
    let definition: ScheduleDefinition = serde_json::from_str(&raw)?;
    let status = if definition.enabled {
        "enabled"
    } else {
        "paused"
    };
    Ok(Head {
        view: ScheduleView {
            id: id.clone(),
            revision,
            status,
            definition,
        },
        principal: principal
            .parse()
            .map_err(|_| ScheduleStoreError::Inconsistent)?,
        cursor: parse_rfc3339(&cursor).map_err(|_| ScheduleStoreError::Inconsistent)?,
        last_run,
    })
}

fn publish(
    db: &Connection,
    id: &ScheduleId,
    definition: &ScheduleDefinition,
) -> Result<String, ScheduleStoreError> {
    // Public Rust callers can construct the struct directly. Validate the canonical bytes too.
    let bytes = canonical(&serde_json::to_value(definition)?)?;
    ScheduleDefinition::parse(&bytes)?;
    let revision = format!("{:x}", Sha256::digest(&bytes));
    let registered: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=?1)",
        [definition.workspace_id.as_str()],
        |row| row.get(0),
    )?;
    if !registered {
        return Err(ScheduleStoreError::Unavailable);
    }
    let workflow_id: String = db
        .query_row(
            "SELECT id FROM workflow_revisions WHERE revision=?1",
            [&definition.workflow_revision],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(ScheduleStoreError::NotFound)?;
    db.execute(
        "INSERT INTO schedule_revisions(id,revision,workflow_id,workflow_revision,definition)
        VALUES(?1,?2,?3,?4,?5) ON CONFLICT(id,revision) DO NOTHING",
        params![
            id.as_str(),
            revision,
            workflow_id,
            definition.workflow_revision,
            String::from_utf8(bytes).expect("canonical JSON is UTF-8")
        ],
    )?;
    Ok(revision)
}

fn plan(db: &Connection, head: &Head, now: FireInstant) -> Result<Plan, ScheduleStoreError> {
    let active = match &head.last_run {
        None => false,
        Some(id) => match journal::projection(db, id)?.state {
            None => return Err(ScheduleStoreError::Inconsistent),
            Some(RunState::Succeeded | RunState::Failed | RunState::Cancelled) => false,
            Some(_) => true,
        },
    };
    Ok(head.view.definition.scheduler()?.plan(
        head.cursor,
        now,
        head.view.definition.enabled,
        active,
    ))
}

fn create_record(
    db: &Connection,
    id: &ScheduleId,
    definition: &ScheduleDefinition,
    principal: &PrincipalId,
    now: Timestamp,
) -> Result<ScheduleView, ScheduleStoreError> {
    let revision = publish(db, id, definition)?;
    db.execute(
        "INSERT INTO schedules(id,revision,principal,cursor_utc) VALUES(?1,?2,?3,?4)
             ON CONFLICT(id) DO NOTHING",
        params![id.as_str(), revision, principal.as_str(), schedule_key(now)],
    )?;
    let current = head(db, id)?;
    if current.principal != *principal || current.view.revision != revision {
        return Err(ScheduleStoreError::Precondition);
    }
    Ok(current.view)
}

fn replace_record(
    db: &Connection,
    id: &ScheduleId,
    expected: &str,
    definition: &ScheduleDefinition,
    now: Timestamp,
) -> Result<ScheduleView, ScheduleStoreError> {
    let current = head(db, id)?;
    if current.view.revision != expected {
        return Err(ScheduleStoreError::Precondition);
    }
    let revision = publish(db, id, definition)?;
    if revision != expected {
        db.execute(
            "UPDATE schedules SET revision=?2,cursor_utc=?3 WHERE id=?1",
            params![
                id.as_str(),
                revision,
                schedule_key(current.cursor.max(now.into()))
            ],
        )?;
    }
    Ok(head(db, id)?.view)
}

impl Store {
    pub fn create_schedule(
        &mut self,
        definition: &ScheduleDefinition,
        principal: &PrincipalId,
        now: Timestamp,
    ) -> Result<ScheduleView, ScheduleStoreError> {
        let id: ScheduleId = format!("sch_{}", ulid::Ulid::new())
            .parse()
            .map_err(|_| ScheduleStoreError::Inconsistent)?;
        self.create_schedule_once(&id, definition, principal, now)
    }

    /// A browser form keeps its assigned identity when a submission is retried.
    pub fn create_schedule_once(
        &mut self,
        id: &ScheduleId,
        definition: &ScheduleDefinition,
        principal: &PrincipalId,
        now: Timestamp,
    ) -> Result<ScheduleView, ScheduleStoreError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let view = create_record(&tx, id, definition, principal, now)?;
        tx.commit()?;
        Ok(view)
    }

    /// Atomically journal the outcome of a keyed operator API mutation with the revision.
    pub fn mutate_schedule(
        &mut self,
        replace: Option<(&ScheduleId, &str)>,
        key: &str,
        definition: &ScheduleDefinition,
        now: Timestamp,
    ) -> Result<Value, ScheduleStoreError> {
        let authority = crate::runs::Authority::local(self)?;
        let (method, path) = match replace {
            None => ("POST", String::from("/v1/schedules")),
            Some((id, _)) => ("PUT", format!("/v1/schedules/{}", id.as_str())),
        };
        let hash = crate::runs::fingerprint(&(method, &path, replace.map(|(_, r)| r), definition))?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(reply) = crate::runs::cached(&tx, &authority, &path, key, &hash)? {
            return Ok(reply);
        }
        let view = match replace {
            Some((id, expected)) => replace_record(&tx, id, expected, definition, now)?,
            None => {
                let id = format!("sch_{}", ulid::Ulid::new())
                    .parse()
                    .map_err(|_| ScheduleStoreError::Inconsistent)?;
                create_record(&tx, &id, definition, &authority.principal, now)?
            }
        };
        let body = serde_json::to_value(view)?;
        crate::runs::remember(&tx, &authority, &path, key, &hash, &body)?;
        tx.commit()?;
        Ok(body)
    }
    pub fn schedule(&self, id: &ScheduleId) -> Result<ScheduleView, ScheduleStoreError> {
        Ok(head(&self.connection, id)?.view)
    }

    pub fn schedules(
        &self,
        after: Option<&str>,
        limit: u8,
    ) -> Result<SchedulePage, ScheduleStoreError> {
        if !(1..=100).contains(&limit) {
            return Err(ScheduleStoreError::Invalid("limit".into()));
        }
        let mut stmt = self
            .connection
            .prepare("SELECT id FROM schedules WHERE id>?1 ORDER BY id LIMIT ?2")?;
        let ids = stmt.query_map(params![after.unwrap_or(""), u32::from(limit) + 1], |r| {
            r.get::<_, String>(0)
        })?;
        let mut items: Vec<ScheduleView> = Vec::new();
        let mut next_cursor = None;
        for id in ids {
            if items.len() == usize::from(limit) {
                next_cursor = items.last().map(|s| s.id.as_str().to_owned());
                break;
            }
            let id = id?.parse().map_err(|_| ScheduleStoreError::Inconsistent)?;
            items.push(self.schedule(&id)?);
        }
        Ok(SchedulePage { items, next_cursor })
    }

    pub fn replace_schedule(
        &mut self,
        id: &ScheduleId,
        expected: &str,
        definition: &ScheduleDefinition,
        now: Timestamp,
    ) -> Result<ScheduleView, ScheduleStoreError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let view = replace_record(&tx, id, expected, definition, now)?;
        tx.commit()?;
        Ok(view)
    }

    pub fn preview_schedule(
        &self,
        id: &ScheduleId,
        now: impl Into<FireInstant>,
    ) -> Result<Plan, ScheduleStoreError> {
        let current = head(&self.connection, id)?;
        plan(&self.connection, &current, now.into())
    }

    /// Read the original immutable inputs and authority scope of an admitted scheduled run.
    pub fn scheduled_launch(
        &self,
        run: &RunId,
    ) -> Result<Option<ScheduledLaunch>, ScheduleStoreError> {
        let mut statement = self.connection.prepare(
            "SELECT f.schedule_id,f.scheduled_utc,f.schedule_revision,s.principal,r.workflow_id,
                    r.definition,f.workspace_revision,f.policy_revision FROM fires f
             JOIN schedules s ON f.schedule_id=s.id
             JOIN schedule_revisions r ON f.schedule_id=r.id AND f.schedule_revision=r.revision
             WHERE f.run_id=?1",
        )?;
        let mut rows = statement.query([run.as_str()])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let scope = ScheduledLaunch {
            schedule_id: row
                .get::<_, String>(0)?
                .parse()
                .map_err(|_| ScheduleStoreError::Inconsistent)?,
            scheduled_utc: parse_rfc3339(&row.get::<_, String>(1)?)
                .map_err(|_| ScheduleStoreError::Inconsistent)?,
            schedule_revision: row.get(2)?,
            principal: row
                .get::<_, String>(3)?
                .parse()
                .map_err(|_| ScheduleStoreError::Inconsistent)?,
            workflow_id: row.get(4)?,
            definition: serde_json::from_str(&row.get::<_, String>(5)?)?,
            workspace_revision: row.get(6)?,
            policy_revision: row.get(7)?,
        };
        Ok(Some(scope))
    }

    /// Select one durable fire awaiting its first workflow step. The cursor lets a
    /// damaged admission yield to later runs while preserving its recovery evidence.
    pub fn next_scheduled_run(
        &self,
        after: Option<&RunId>,
        max_active: u32,
    ) -> Result<Option<RunId>, ScheduleStoreError> {
        let raw: Option<String> = self
            .connection
            .query_row(
                "SELECT f.run_id FROM fires f JOIN views v ON v.run_id=f.run_id
             WHERE v.collection='run' AND v.key=v.run_id
               AND json_extract(v.value,'$.state')='queued' AND f.run_id>?1
               AND (SELECT count(*) FROM (SELECT 1 FROM views a
                    WHERE a.collection='run' AND a.key=a.run_id
                      AND json_extract(a.value,'$.attempt_active')=1
                    LIMIT ?2)) < ?2
             ORDER BY f.run_id LIMIT 1",
                params![after.map_or("", RunId::as_str), max_active],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|id| id.parse().map_err(|_| ScheduleStoreError::Inconsistent))
            .transpose()
    }

    pub fn scheduled_queue_available(&self, max_queued: u32) -> Result<bool, ScheduleStoreError> {
        Ok(self.connection.query_row(
            "SELECT count(*) < ?1 FROM (SELECT 1 FROM views
             WHERE collection='run' AND key=run_id AND json_extract(value,'$.state')='queued' LIMIT ?1)",
            [max_queued],
            |row| row.get(0),
        )?)
    }

    /// Local embedded-owner admission policy. The workspace handle is checked against its
    /// registered inode, held through commit, and reverified on use by effect executors.
    pub fn tick_local_schedule(
        &mut self,
        id: &ScheduleId,
        now: Timestamp,
    ) -> Result<Tick, ScheduleStoreError> {
        self.tick_local_schedule_pinned(id, now, None)
    }

    pub fn tick_local_schedule_pinned(
        &mut self,
        id: &ScheduleId,
        now: Timestamp,
        config_revision: Option<&str>,
    ) -> Result<Tick, ScheduleStoreError> {
        let owner = self.owner_id()?;
        let workspace = self.open_workspace_root(&self.schedule(id)?.definition.workspace_id);
        self.tick_pinned(id, now, config_revision, |scope| {
            if *scope.principal != owner {
                return Authorization::Denied;
            }
            let Ok((registered, _handle)) = &workspace else {
                return Authorization::Unavailable;
            };
            if &registered.id != scope.workspace {
                return Authorization::Denied;
            }
            Authorization::Allowed {
                workspace_revision: registered.revision.clone(),
                policy_revision: format!(
                    "{:x}",
                    Sha256::digest(b"tenon.local_owner.schedule_admission.v1")
                ),
            }
        })
    }

    pub fn schedule_fires(
        &self,
        id: &ScheduleId,
        after: Option<FireInstant>,
        limit: u8,
    ) -> Result<Vec<FireRecord>, ScheduleStoreError> {
        if !(1..=100).contains(&limit) {
            return Err(ScheduleStoreError::Invalid("limit".into()));
        }
        self.schedule(id)?;
        let mut stmt=self.connection.prepare("SELECT scheduled_utc,status,run_id FROM fires WHERE schedule_id=?1 AND scheduled_utc>?2 ORDER BY scheduled_utc LIMIT ?3")?;
        let mut rows = stmt.query(params![
            id.as_str(),
            after.map(schedule_key).unwrap_or_default(),
            limit
        ])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            let raw: String = row.get(0)?;
            let status = match row.get::<_, String>(1)?.as_str() {
                "admitted" => FireStatus::Admitted,
                "denied" => FireStatus::Denied,
                "misfire" => FireStatus::Misfire,
                "overlap" => FireStatus::Overlap,
                _ => return Err(ScheduleStoreError::Inconsistent),
            };
            let run: Option<String> = row.get(2)?;
            records.push(FireRecord {
                scheduled_utc: parse_rfc3339(&raw).map_err(|_| ScheduleStoreError::Inconsistent)?,
                status,
                run_id: run
                    .map(|id| id.parse())
                    .transpose()
                    .map_err(|_| ScheduleStoreError::Inconsistent)?,
            });
        }
        Ok(records)
    }

    /// Commit each disposition and any admitted run together with the new cursor.
    /// Rechecks principal/workspace authority at admission under the exclusive store owner.
    /// The callback must be a local, synchronous read and may not perform external effects.
    pub fn tick_schedule(
        &mut self,
        id: &ScheduleId,
        now: Timestamp,
        authorize: impl FnMut(&LaunchScope<'_>) -> Authorization,
    ) -> Result<Tick, ScheduleStoreError> {
        self.tick_pinned(id, now, None, authorize)
    }

    fn tick_pinned(
        &mut self,
        id: &ScheduleId,
        now: Timestamp,
        config_revision: Option<&str>,
        mut authorize: impl FnMut(&LaunchScope<'_>) -> Authorization,
    ) -> Result<Tick, ScheduleStoreError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = head(&tx, id)?;
        let plan = plan(&tx, &current, now.into())?;
        let mut fires = Vec::with_capacity(plan.fires.len());
        let mut last_run = current.last_run.clone();
        for candidate in plan.fires {
            let mut run_id = None;
            let mut workspace = None;
            let mut policy = None;
            let status = match candidate.disposition {
                Disposition::Misfire => FireStatus::Misfire,
                Disposition::Overlap => FireStatus::Overlap,
                Disposition::Admit => {
                    let scope = LaunchScope {
                        principal: &current.principal,
                        workspace: &current.view.definition.workspace_id,
                        workflow_revision: &current.view.definition.workflow_revision,
                    };
                    match authorize(&scope) {
                        Authorization::Denied => FireStatus::Denied,
                        Authorization::Unavailable => return Err(ScheduleStoreError::Unavailable),
                        Authorization::Allowed {
                            workspace_revision,
                            policy_revision,
                        } => {
                            let registered: bool = tx.query_row(
                                "SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=?1 AND revision=?2)",
                                params![scope.workspace.as_str(), workspace_revision], |row| row.get(0))?;
                            if !registered {
                                return Err(ScheduleStoreError::Unavailable);
                            }
                            let run: RunId = format!("run_{}", ulid::Ulid::new())
                                .parse()
                                .map_err(|_| ScheduleStoreError::Inconsistent)?;
                            let mut data = json!({
                                "from": null, "to": "queued", "reason": "schedule_fired",
                                "pinned_revisions": {
                                    "workflow": scope.workflow_revision, "schedule": current.view.revision,
                                    "workspace": workspace_revision, "policy": policy_revision
                                }
                            });
                            if let Some(rev) = config_revision {
                                data["pinned_revisions"]["config"] = json!(rev);
                            }
                            let event = Event {
                                version: 1,
                                run_id: run.clone(),
                                seq: Counter::default()
                                    .next()
                                    .ok_or(ScheduleStoreError::Inconsistent)?,
                                generation: Counter::default(),
                                kind: "run.transition".into(),
                                at: schedule_key(now),
                                projection_delta_ref: None,
                                caused_by: Some(id.as_str().to_owned()),
                                effect_id: None,
                                data: data.as_object().expect("object literal").clone(),
                            };
                            journal::append(&tx, Projection::default(), &event)?;
                            last_run = Some(run.as_str().to_owned());
                            run_id = Some(run);
                            workspace = Some(workspace_revision);
                            policy = Some(policy_revision);
                            FireStatus::Admitted
                        }
                    }
                }
            };
            tx.execute("INSERT INTO fires(schedule_id,scheduled_utc,schedule_revision,status,run_id,workspace_revision,policy_revision)
                VALUES(?1,?2,?3,?4,?5,?6,?7)",params![id.as_str(),schedule_key(candidate.scheduled_utc),current.view.revision,status.as_str(),run_id.as_ref().map(RunId::as_str),workspace,policy])?;
            fires.push(FireRecord {
                scheduled_utc: candidate.scheduled_utc,
                status,
                run_id,
            });
        }
        tx.execute(
            "UPDATE schedules SET cursor_utc=?2,last_run_id=?3 WHERE id=?1",
            params![id.as_str(), schedule_key(plan.through), last_run],
        )?;
        tx.commit()?;
        Ok(Tick {
            through: plan.through,
            fires,
        })
    }
}

#[cfg(test)]
mod crash_tests;
