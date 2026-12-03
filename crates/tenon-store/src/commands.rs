//! Positive registration for supervised, read-only command profiles.
use super::{
    Error, Store, artifact,
    plugin_effects::{self, Step},
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tenon_effects::{Operation, SealedEffect};

#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Program {
    WordCount,
    Sha256,
    Sleep,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub program: Program,
    pub max_timeout_ms: u32,
    pub max_output_bytes: u32,
}
#[derive(Serialize)]
pub struct Entry {
    pub name: String,
    pub revision: String,
    pub epoch: String,
    pub enabled: bool,
}
fn entry(r: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        name: r.get(0)?,
        revision: r.get(1)?,
        epoch: r.get(2)?,
        enabled: r.get(3)?,
    })
}
impl Store {
    pub fn register_command(
        &mut self,
        name: &str,
        p: &Profile,
        expected: Option<&str>,
    ) -> Result<Entry, Error> {
        if name.is_empty()
            || name.len() > 64
            || !name.as_bytes()[0].is_ascii_lowercase()
            || !name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
            || !(50..=60_000).contains(&p.max_timeout_ms)
            || !(16..=1_048_576).contains(&p.max_output_bytes)
        {
            return Err(Error::Invalid);
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: Option<String> = tx
            .query_row(
                "SELECT epoch FROM command_profiles WHERE name=?1",
                [name],
                |r| r.get(0),
            )
            .optional()?;
        if current.as_deref() != expected {
            return Err(Error::Stale);
        }
        let revision =
            artifact::put(&tx, &self.blobs, "application/json", &serde_jcs::to_vec(p)?)?.digest;
        let epoch = ulid::Ulid::new().to_string();
        tx.execute("INSERT INTO command_profiles VALUES(?1,?2,?3,1) ON CONFLICT(name) DO UPDATE SET revision=excluded.revision,epoch=excluded.epoch,enabled=1",params![name,revision,epoch])?;
        tx.commit()?;
        self.command(name)
    }
    pub fn command(&self, name: &str) -> Result<Entry, Error> {
        self.connection
            .query_row(
                "SELECT name,revision,epoch,enabled FROM command_profiles WHERE name=?1",
                [name],
                entry,
            )
            .optional()?
            .ok_or(Error::Invalid)
    }
    pub fn commands(&self, after: Option<&str>, limit: u8) -> Result<Vec<Entry>, Error> {
        if !(1..=100).contains(&limit) {
            return Err(Error::Invalid);
        }
        Ok(self.connection.prepare("SELECT name,revision,epoch,enabled FROM command_profiles WHERE name>?1 ORDER BY name LIMIT ?2")?.query_map(params![after.unwrap_or(""),limit],entry)?.collect::<rusqlite::Result<_>>()?)
    }
    pub fn revoke_command(&mut self, name: &str, epoch: &str) -> Result<Entry, Error> {
        let n=self.connection.execute("UPDATE command_profiles SET enabled=0,epoch=?3 WHERE name=?1 AND epoch=?2 AND enabled=1",params![name,epoch,ulid::Ulid::new().to_string()])?;
        if n != 1 {
            return Err(Error::Stale);
        }
        self.command(name)
    }
    pub fn prepare_command(&mut self, seal: &SealedEffect, epoch: &str) -> Result<(), Error> {
        let Operation::Process { command_id, .. } = &seal.effect().operation else {
            return Err(Error::Invalid);
        };
        self.check_plugin_root(seal, &Step::Prepare)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let digest = artifact::put(&tx, &self.blobs, "application/json", seal.canonical())?.digest;
        tx.execute(
            "INSERT INTO command_proposals VALUES(?1,?2,?3)",
            params![digest, command_id, epoch],
        )?;
        plugin_effects::apply_step(&tx, seal, Step::Prepare)?;
        tx.commit()?;
        Ok(())
    }
}
pub(crate) fn recovery_receipt(
    tx: &rusqlite::Transaction<'_>,
    blobs: &artifact::Blobs,
    digest: &str,
    status: &str,
    at: &str,
) -> Result<String, Error> {
    let item = artifact::lookup(tx, digest)?.ok_or(Error::ArtifactNotFound)?;
    let seal =
        SealedEffect::verify_json(&blobs.read(&item)?, digest, 8192).map_err(|_| Error::Invalid)?;
    let mut receipt = base_receipt(&seal, status, at);
    receipt["reason"] = json!("runtime_lost");
    receipt["quiescent"] = json!(status == "unsent");
    Ok(artifact::put(tx, blobs, "application/json", &serde_jcs::to_vec(&receipt)?)?.digest)
}
pub fn base_receipt(seal: &SealedEffect, disposition: &str, at: &str) -> Value {
    let e = seal.effect();
    json!({"version":1,"run_id":e.run_id,"generation":e.generation,"effect_id":e.effect_id,"principal":e.principal,"workspace_id":e.workspace_id,
    "workspace_revision":e.workspace_revision,"adapter_revision":e.adapter_revision,"policy_revision":e.policy_revision,"seal":seal.digest(),"operation":e.operation,
    "container":format!("tenon-command-{}",seal.digest()),"disposition":disposition,"observed_at":at,"exit_status":null,"stdout_ref":null,"stderr_ref":null,"truncated":null})
}
