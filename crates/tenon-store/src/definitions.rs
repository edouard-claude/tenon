//! Named workflow publications and their independently revisioned editor layouts.
use crate::Store;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};
use tenon_kernel::workflow::{InvalidWorkflow, order};
use tenon_protocol::json;
use tenon_protocol::workflow::Workflow;
use thiserror::Error;

const MAX_BYTES: usize = 4 * 1024 * 1024;
static SCHEMA: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let value = serde_json::from_str(include_str!(
        "../../../specification/schemas/workflow.schema.json"
    ))
    .expect("bundled workflow schema is JSON");
    jsonschema::validator_for(&value).expect("bundled workflow schema compiles")
});

#[derive(Debug, Error)]
pub enum DefinitionError {
    #[error("workflow or layout exceeds 4 MiB")]
    Size,
    #[error("invalid workflow at {0}")]
    Schema(String),
    #[error(transparent)]
    Graph(#[from] InvalidWorkflow),
    #[error("idempotency key reused for another request")]
    IdempotencyConflict,
    #[error("request and resource name differ")]
    NameMismatch,
    #[error("workflow or revision not found")]
    NotFound,
    #[error("expected revision does not match the current resource")]
    Precondition,
    #[error("layout references a different workflow revision")]
    WorkflowChanged,
    #[error("invalid position for node {0}")]
    Position(String),
    #[error("limit must be between 1 and 100")]
    Limit,
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
}

pub struct WorkflowDefinition {
    workflow: Workflow,
    canonical: String,
    revision: String,
}

impl WorkflowDefinition {
    pub fn parse(bytes: &[u8]) -> Result<Self, DefinitionError> {
        if bytes.len() > MAX_BYTES {
            return Err(DefinitionError::Size);
        }
        let raw = json::parse_strict(bytes)?;
        SCHEMA
            .validate(&raw)
            .map_err(|e| DefinitionError::Schema(e.instance_path().to_string()))?;
        let workflow: Workflow = serde_json::from_value(raw)?;
        order(&workflow)?;
        // Encoding the validated type materializes join and retry defaults; ordered arrays
        // keep their original order, and empty/missing input maps share one representation.
        let (canonical, revision) = encode(&workflow)?;
        Ok(Self {
            workflow,
            canonical,
            revision,
        })
    }

    pub fn workflow(&self) -> &Workflow {
        &self.workflow
    }
    pub fn revision(&self) -> &str {
        &self.revision
    }
}

fn encode<T: Serialize>(value: &T) -> Result<(String, String), DefinitionError> {
    let bytes = json::canonical(&serde_json::to_value(value)?)?;
    if bytes.len() > MAX_BYTES {
        return Err(DefinitionError::Size);
    }
    let revision = format!("{:x}", Sha256::digest(&bytes));
    Ok((String::from_utf8(bytes).expect("JSON is UTF-8"), revision))
}

#[derive(Debug, Serialize)]
pub struct WorkflowView {
    pub id: String,
    pub revision: String,
    pub definition: Value,
    pub status: &'static str,
}

#[derive(Debug, Serialize)]
pub struct WorkflowPage {
    pub items: Vec<WorkflowView>,
    /// CLI keyset continuation. HTTP callers bind and encode it for their principal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Position {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    pub workflow_revision: String,
    pub positions: BTreeMap<String, Position>,
}

#[derive(Debug, Serialize)]
pub struct LayoutView {
    pub revision: String,
    pub definition: Layout,
}

fn load_layout(db: &Connection, id: &str) -> Result<LayoutView, DefinitionError> {
    let (revision, raw): (String, String) = db
        .query_row(
            "SELECT revision, definition FROM workflow_layouts WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(DefinitionError::NotFound)?;
    Ok(LayoutView {
        revision,
        definition: serde_json::from_str(&raw)?,
    })
}

fn save_layout(
    db: &Connection,
    id: &str,
    definition: Layout,
) -> Result<LayoutView, DefinitionError> {
    let (raw, revision) = encode(&definition)?;
    db.execute(
        "INSERT INTO workflow_layouts (id,revision,definition) VALUES (?1,?2,?3)
        ON CONFLICT(id) DO UPDATE SET revision=excluded.revision,definition=excluded.definition",
        params![id, revision, raw],
    )?;
    Ok(LayoutView {
        revision,
        definition,
    })
}

fn head(db: &Connection, id: &str) -> Result<Option<String>, DefinitionError> {
    Ok(db
        .query_row(
            "SELECT revision FROM workflow_heads WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?)
}

fn load_workflow(
    db: &Connection,
    id: &str,
    revision: &str,
) -> Result<WorkflowView, DefinitionError> {
    let raw: String = db
        .query_row(
            "SELECT definition FROM workflow_revisions WHERE id=?1 AND revision=?2",
            params![id, revision],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(DefinitionError::NotFound)?;
    Ok(WorkflowView {
        id: id.into(),
        revision: revision.into(),
        definition: serde_json::from_str(&raw)?,
        status: "published",
    })
}

impl Store {
    /// None creates a name; replacement requires its current digest.
    pub fn publish_workflow(
        &mut self,
        definition: &WorkflowDefinition,
        expected: Option<&str>,
    ) -> Result<WorkflowView, DefinitionError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let view = publish(&tx, definition, expected)?;
        tx.commit()?;
        Ok(view)
    }

    pub fn workflow(
        &self,
        id: &str,
        revision: Option<&str>,
    ) -> Result<WorkflowView, DefinitionError> {
        match revision {
            Some(pinned) => load_workflow(&self.connection, id, pinned),
            None => {
                let current = head(&self.connection, id)?.ok_or(DefinitionError::NotFound)?;
                load_workflow(&self.connection, id, &current)
            }
        }
    }

    pub fn workflows(
        &self,
        after: Option<&str>,
        limit: u8,
    ) -> Result<WorkflowPage, DefinitionError> {
        if !(1..=100).contains(&limit) {
            return Err(DefinitionError::Limit);
        }
        let mut statement = self.connection.prepare(
            "SELECT h.id,h.revision,r.definition FROM workflow_heads h
             JOIN workflow_revisions r ON r.id=h.id AND h.revision=r.revision
             WHERE h.id>?1 ORDER BY h.id LIMIT ?2",
        )?;
        let mut rows = statement.query(params![after.unwrap_or(""), u32::from(limit) + 1])?;
        let mut items = Vec::new();
        let mut next_cursor = None;
        while let Some(row) = rows.next()? {
            if items.len() == usize::from(limit) {
                next_cursor = items.last().map(|last: &WorkflowView| last.id.clone());
                break;
            }
            items.push(WorkflowView {
                id: row.get(0)?,
                revision: row.get(1)?,
                definition: serde_json::from_str(&row.get::<_, String>(2)?)?,
                status: "published",
            });
        }
        Ok(WorkflowPage { items, next_cursor })
    }

    pub fn workflow_layout(&self, id: &str) -> Result<LayoutView, DefinitionError> {
        load_layout(&self.connection, id)
    }

    pub fn replace_workflow_layout(
        &mut self,
        id: &str,
        expected: &str,
        layout: Layout,
    ) -> Result<LayoutView, DefinitionError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let view = replace_layout(&tx, id, expected, layout)?;
        tx.commit()?;
        Ok(view)
    }
}

fn publish(
    db: &Connection,
    definition: &WorkflowDefinition,
    expected: Option<&str>,
) -> Result<WorkflowView, DefinitionError> {
    let id = &definition.workflow.id;
    let current = head(db, id)?;
    if current.as_deref() != expected {
        return Err(DefinitionError::Precondition);
    }

    db.execute("INSERT INTO workflow_revisions(id,revision,definition) VALUES(?1,?2,?3) ON CONFLICT(id,revision) DO NOTHING",
            params![id,definition.revision,definition.canonical])?;
    db.execute("INSERT INTO workflow_heads(id,revision) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET revision=excluded.revision",
            params![id,definition.revision])?;
    let mut positions = if current.is_some() {
        load_layout(db, id)?.definition.positions
    } else {
        BTreeMap::new()
    };
    let nodes: BTreeSet<_> = definition
        .workflow
        .nodes
        .iter()
        .map(|node| node.id.as_str())
        .collect();
    positions.retain(|node, _| nodes.contains(node.as_str()));
    save_layout(
        db,
        id,
        Layout {
            workflow_revision: definition.revision.clone(),
            positions,
        },
    )?;
    load_workflow(db, id, &definition.revision)
}

fn replace_layout(
    db: &Connection,
    id: &str,
    expected: &str,
    layout: Layout,
) -> Result<LayoutView, DefinitionError> {
    let current = head(db, id)?.ok_or(DefinitionError::NotFound)?;
    if layout.workflow_revision != current {
        return Err(DefinitionError::WorkflowChanged);
    }
    if load_layout(db, id)?.revision != expected {
        return Err(DefinitionError::Precondition);
    }
    let definition = load_workflow(db, id, &current)?;
    let workflow: Workflow = serde_json::from_value(definition.definition)?;
    let nodes: BTreeSet<_> = workflow.nodes.iter().map(|node| node.id.as_str()).collect();
    for (node, position) in &layout.positions {
        if !nodes.contains(node.as_str())
            || !(-100_000..=100_000).contains(&position.x)
            || !(-100_000..=100_000).contains(&position.y)
        {
            return Err(DefinitionError::Position(node.clone()));
        }
    }
    save_layout(db, id, layout)
}

#[derive(Clone, Copy)]
pub enum WorkflowResource {
    Definition,
    Layout,
}

#[derive(Serialize, Deserialize)]
pub struct MutationResult {
    pub status: u16,
    pub etag: String,
    pub body: Value,
}

impl Store {
    /// Called after authenticating and authorizing the principal for this resource.
    /// Caches the exact success in the transaction that advances its head.
    pub fn put_workflow_resource(
        &mut self,
        principal: &tenon_core::PrincipalId,
        name: &str,
        resource: WorkflowResource,
        key: &str,
        expected: Option<&str>,
        bytes: &[u8],
    ) -> Result<MutationResult, DefinitionError> {
        if bytes.len() > MAX_BYTES {
            return Err(DefinitionError::Size);
        }
        let raw = json::parse_strict(bytes)?;
        let path = match resource {
            WorkflowResource::Definition => format!("/v1/workflows/{name}"),
            WorkflowResource::Layout => format!("/v1/workflows/{name}/layout"),
        };
        let fingerprint = format!(
            "{:x}",
            Sha256::digest(json::canonical(&serde_json::json!([
                "PUT", path, expected, raw
            ]))?)
        );
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM idempotency WHERE expires_at <= unixepoch()",
            [],
        )?;
        if let Some((digest,reply))=tx.query_row(
            "SELECT fingerprint,reply FROM idempotency WHERE actor=?1 AND operation=?2 AND key=?3",
            params![principal.as_str(),path,key], |row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?))).optional()? {
            if digest!=fingerprint { return Err(DefinitionError::IdempotencyConflict); }
            return Ok(serde_json::from_str(&reply)?);
        }
        let reply = match resource {
            WorkflowResource::Definition => {
                let definition = WorkflowDefinition::parse(bytes)?;
                if definition.workflow().id != name {
                    return Err(DefinitionError::NameMismatch);
                }
                let view = publish(&tx, &definition, expected)?;
                MutationResult {
                    status: if expected.is_none() { 201 } else { 200 },
                    etag: view.revision.clone(),
                    body: serde_json::to_value(view)?,
                }
            }
            WorkflowResource::Layout => {
                let view = replace_layout(
                    &tx,
                    name,
                    expected.ok_or(DefinitionError::Precondition)?,
                    serde_json::from_value(raw)?,
                )?;
                MutationResult {
                    status: 200,
                    etag: view.revision.clone(),
                    body: serde_json::to_value(view)?,
                }
            }
        };
        tx.execute(
            "INSERT INTO idempotency VALUES(?1,?2,?3,?4,?5,unixepoch()+86400)",
            params![
                principal.as_str(),
                path,
                key,
                fingerprint,
                serde_json::to_string(&reply)?
            ],
        )?;
        tx.commit()?;
        Ok(reply)
    }
}
