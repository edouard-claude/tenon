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
        tx.execute(
            "INSERT INTO plugin_versions VALUES(?1,?2,?3,?4) ON CONFLICT(id,revision) DO NOTHING",
            params![id, version, manifest_digest, component_digest],
        )?;
        let changed = tx.execute(
            "INSERT INTO plugins(id,staged) VALUES(?1,?2)
            ON CONFLICT(id) DO UPDATE SET staged=excluded.staged WHERE staged!=excluded.staged",
            params![id, manifest_digest],
        )?;
        if changed != 0 {
            audit(&tx, id, manifest_digest, "stage")?;
        }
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

    pub fn plugin_ids(&self, after: &str, limit: u8) -> Result<Vec<String>, Error> {
        let mut statement = self
            .connection
            .prepare("SELECT id FROM plugins WHERE id>?1 ORDER BY id LIMIT ?2")?;
        Ok(statement
            .query_map(params![after, limit.min(100)], |r| r.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// Bind the operator's action to the exact revision they inspected.
    pub fn set_plugin_active(
        &mut self,
        id: &str,
        revision: &str,
        enable: bool,
    ) -> Result<PluginRevision, Error> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut view = read(&tx, id, Some(revision))?;
        let changed = if enable {
            tx.execute(
                "UPDATE plugins SET active=?2 WHERE id=?1 AND active IS NOT ?2",
                params![id, revision],
            )?
        } else {
            tx.execute(
                "UPDATE plugins SET active=NULL WHERE id=?1 AND active=?2",
                params![id, revision],
            )?
        };
        if changed != 0 {
            audit(
                &tx,
                id,
                revision,
                if enable { "activate" } else { "disable" },
            )?;
        }
        view.active = enable;
        tx.commit()?;
        Ok(view)
    }
}
