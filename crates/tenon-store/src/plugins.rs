//! Operator-managed, immutable component revisions.
use crate::{Error, Store};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct PluginRevision {
    pub id: String,
    pub version: String,
    pub revision: String,
    pub component_digest: String,
    pub active: bool,
}

pub struct PluginStatus {
    pub staged: PluginRevision,
    pub active: Option<PluginRevision>,
    pub epoch: i64,
}

fn state(db: &Connection, id: &str) -> Result<PluginStatus, Error> {
    let staged = read(db, id, None)?;
    let (active, epoch): (Option<String>, i64) = db.query_row(
        "SELECT p.active,(SELECT max(seq) FROM plugin_audit WHERE id=p.id)
         FROM plugins p WHERE p.id=?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(PluginStatus {
        staged,
        active: active
            .as_deref()
            .map(|rev| read(db, id, Some(rev)))
            .transpose()?,
        epoch,
    })
}

fn read(db: &Connection, id: &str, revision: Option<&str>) -> Result<PluginRevision, Error> {
    db.query_row(
        "SELECT v.version,v.revision,v.component_digest,coalesce(p.active=v.revision,0)
        FROM plugins p JOIN plugin_versions v ON v.id=p.id AND v.revision=coalesce(?2,p.staged)
        WHERE p.id=?1",
        params![id, revision],
        |r| {
            Ok(PluginRevision {
                id: id.into(),
                version: r.get(0)?,
                revision: r.get(1)?,
                component_digest: r.get(2)?,
                active: r.get(3)?,
            })
        },
    )
    .optional()?
    .ok_or(Error::UnknownPlugin)
}

fn audit(db: &Connection, id: &str, revision: &str, action: &str) -> Result<(), Error> {
    db.execute("INSERT INTO plugin_audit(id,revision,action,at) VALUES(?1,?2,?3,strftime('%Y-%m-%dT%H:%M:%fZ','now'))",params![id,revision,action])?;
    Ok(())
}

impl Store {
    /// Retain a validated local revision for subsequent conditional staging.
    pub fn approve_plugin(
        &self,
        id: &str,
        version: &str,
        manifest_digest: &str,
        component_digest: &str,
    ) -> Result<(), Error> {
        record_version(
            &self.connection,
            id,
            version,
            manifest_digest,
            component_digest,
        )
    }
    /// Called by the trusted installer after validating manifest, digest, imports and exports.
    pub fn stage_plugin(
        &mut self,
        id: &str,
        version: &str,
        manifest_digest: &str,
        component_digest: &str,
    ) -> Result<PluginRevision, Error> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        record_version(&tx, id, version, manifest_digest, component_digest)?;
        set_staged(&tx, id, manifest_digest)?;
        let view = read(&tx, id, Some(manifest_digest))?;
        if view.version != version || view.component_digest != component_digest {
            return Err(Error::Invalid);
        }
        tx.commit()?;
        Ok(view)
    }

    pub fn plugin_revision(
        &self,
        id: &str,
        revision: Option<&str>,
    ) -> Result<PluginRevision, Error> {
        read(&self.connection, id, revision)
    }

    pub fn plugin_status(&self, id: &str) -> Result<PluginStatus, Error> {
        state(&self.connection, id)
    }

    /// Operator projection. Operation schema literals can contain private defaults.
    pub fn public_plugin(&self, id: &str) -> Result<serde_json::Value, Error> {
        let status = self.plugin_status(id)?;
        let mut definition: serde_json::Value =
            serde_json::from_slice(&self.read_artifact(&status.staged.revision)?)?;
        for op in definition["operations"]
            .as_array_mut()
            .ok_or(Error::InvalidArtifact)?
        {
            op["input_schema"] = serde_json::json!({});
            op["output_schema"] = serde_json::json!({});
        }
        let state = if status.staged.active {
            "active"
        } else if status.active.is_some() {
            "previous_active"
        } else {
            "inactive"
        };
        Ok(
            serde_json::json!({"id":id,"revision":status.staged.revision,"status":state,"definition":definition}),
        )
    }

    pub fn plugin_ids(&self, after: &str, limit: u8) -> Result<Vec<String>, Error> {
        let mut statement = self
            .connection
            .prepare("SELECT id FROM plugins WHERE id>?1 ORDER BY id LIMIT ?2")?;
        Ok(statement
            .query_map(params![after, limit.min(101)], |r| r.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// Bind the operator's action to the exact revision they inspected.
    pub fn set_plugin_active(
        &mut self,
        id: &str,
        revision: &str,
        enable: bool,
    ) -> Result<PluginRevision, Error> {
        self.change_activation(id, revision, enable, None)
    }

    /// An operator form applies only to the staged/active pair that was inspected.
    pub fn change_activation(
        &mut self,
        id: &str,
        revision: &str,
        enable: bool,
        expected_epoch: Option<i64>,
    ) -> Result<PluginRevision, Error> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let view = activate(&tx, id, revision, enable, expected_epoch)?;
        tx.commit()?;
        Ok(view)
    }
}

pub(crate) fn set_staged(db: &Connection, id: &str, manifest_digest: &str) -> Result<(), Error> {
    let changed = db.execute(
        "INSERT INTO plugins(id,staged) VALUES(?1,?2)
            ON CONFLICT(id) DO UPDATE SET staged=excluded.staged WHERE staged!=excluded.staged",
        params![id, manifest_digest],
    )?;
    if changed != 0 {
        audit(db, id, manifest_digest, "stage")?;
    }
    Ok(())
}
pub(crate) fn activate(
    db: &Connection,
    id: &str,
    revision: &str,
    enable: bool,
    expected_epoch: Option<i64>,
) -> Result<PluginRevision, Error> {
    if let Some(expected) = expected_epoch {
        let current = state(db, id)?;
        let target = if enable {
            Some(&current.staged)
        } else {
            current.active.as_ref()
        };
        if current.epoch != expected
            || target.is_none_or(|v| v.revision != revision || v.active == enable)
        {
            return Err(Error::Stale);
        }
    }
    let mut view = read(db, id, Some(revision))?;
    let changed = if enable {
        db.execute(
            "UPDATE plugins SET active=?2 WHERE id=?1 AND active IS NOT ?2",
            params![id, revision],
        )?
    } else {
        db.execute(
            "UPDATE plugins SET active=NULL WHERE id=?1 AND active=?2",
            params![id, revision],
        )?
    };
    if changed != 0 {
        audit(
            db,
            id,
            revision,
            if enable { "activate" } else { "disable" },
        )?;
    }
    view.active = enable;
    Ok(view)
}

fn record_version(
    db: &Connection,
    id: &str,
    version: &str,
    manifest_digest: &str,
    component_digest: &str,
) -> Result<(), Error> {
    db.execute(
        "INSERT INTO plugin_versions VALUES(?1,?2,?3,?4) ON CONFLICT(id,revision) DO NOTHING",
        params![id, version, manifest_digest, component_digest],
    )?;
    let stored:bool=db.query_row("SELECT version=?3 AND component_digest=?4 FROM plugin_versions WHERE id=?1 AND revision=?2",params![id,manifest_digest,version,component_digest],|r|r.get(0))?;
    if !stored {
        return Err(Error::Invalid);
    }
    Ok(())
}
