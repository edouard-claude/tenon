//! Explicit operator connection definitions and atomically published discovery snapshots.
use crate::{Error, Store, artifact};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
pub const MAX_SEAL_BYTES: usize = 128 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum Definition {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
    },
    StreamableHttp {
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        secret_ref: Option<String>,
    },
}
#[derive(Serialize)]
pub struct ConnectionInfo {
    pub name: String,
    pub revision: String,
    pub epoch: String,
    pub enabled: bool,
    pub catalog_ref: Option<String>,
}
pub struct Registered {
    pub info: ConnectionInfo,
    pub definition: Definition,
}
pub(crate) fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}
impl Definition {
    fn valid(&self) -> bool {
        match self {
            Self::Stdio { command, args } => {
                std::path::Path::new(command).is_absolute()
                    && command.len() <= 512
                    && !command.contains('\0')
                    && args.len() <= 256
                    && args
                        .iter()
                        .all(|s| !s.is_empty() && s.len() <= 512 && !s.contains('\0'))
            }
            Self::StreamableHttp { url, secret_ref } => {
                url.len() <= 4096
                    && url::Url::parse(url).is_ok_and(|u| {
                        let local = match u.host() {
                            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                            Some(url::Host::Domain(s)) => s.eq_ignore_ascii_case("localhost"),
                            None => false,
                        };
                        u.has_host()
                            && u.username().is_empty()
                            && u.password().is_none()
                            && u.query().is_none()
                            && u.fragment().is_none()
                            && (u.scheme() == "https" || u.scheme() == "http" && local)
                    })
                    && secret_ref.as_deref().is_none_or(name_ok)
            }
        }
    }
}
fn info(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConnectionInfo> {
    Ok(ConnectionInfo {
        name: row.get(0)?,
        revision: row.get(1)?,
        epoch: row.get(2)?,
        enabled: row.get(3)?,
        catalog_ref: row.get(4)?,
    })
}
impl Store {
    /// Approve the exact bytes of one operator-supplied local profile without activating it.
    pub fn approve_mcp_profile(&mut self, name: &str, def: &Definition) -> Result<String, Error> {
        if !name_ok(name) || !def.valid() {
            return Err(Error::Invalid);
        }
        let definition = serde_jcs::to_string(def)?;
        let revision = format!("{:x}", Sha256::digest(definition.as_bytes()));
        self.connection.execute(
            "INSERT INTO mcp_approved_profiles VALUES(?1,?2,?3) ON CONFLICT DO NOTHING",
            params![name, revision, definition],
        )?;
        Ok(revision)
    }

    pub fn forget_mcp_profile(&mut self, name: &str, revision: &str) -> Result<(), Error> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "DELETE FROM mcp_approved_profiles WHERE name=?1 AND revision=?2",
            params![name, revision],
        )? != 1
        {
            return Err(Error::Stale);
        }
        tx.execute("UPDATE mcp_connections SET enabled=0,catalog_ref=NULL,epoch=?3 WHERE name=?1 AND revision=?2",params![name,revision,ulid::Ulid::new().to_string()])?;
        tx.commit()?;
        Ok(())
    }

    pub fn mcp_register(
        &mut self,
        name: &str,
        def: &Definition,
        expected: Option<&str>,
    ) -> Result<ConnectionInfo, Error> {
        if !name_ok(name) || !def.valid() {
            return Err(Error::Invalid);
        }
        let bytes = serde_jcs::to_vec(def)?;
        let revision = format!("{:x}", Sha256::digest(&bytes));
        let canonical = std::str::from_utf8(&bytes).map_err(|_| Error::Invalid)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT epoch FROM mcp_connections WHERE name=?1",
                [name],
                |r| r.get(0),
            )
            .optional()?;
        if existing.as_deref() != expected {
            return Err(Error::Stale);
        }
        tx.execute(
            "INSERT INTO mcp_approved_profiles VALUES(?1,?2,?3) ON CONFLICT DO NOTHING",
            params![name, revision, canonical],
        )?;
        let epoch = set_connection(&tx, name, canonical, &revision, true)?;
        tx.commit()?;
        Ok(ConnectionInfo {
            name: name.into(),
            revision,
            epoch,
            enabled: true,
            catalog_ref: None,
        })
    }
    pub fn mcp_connection(&self, name: &str) -> Result<Registered, Error> {
        let (meta,def):(ConnectionInfo,String)=self.connection.query_row("SELECT name,revision,epoch,enabled,catalog_ref,definition FROM mcp_connections WHERE name=?1",[name],|r|Ok((info(r)?,r.get(5)?))).optional()?.ok_or(Error::Invalid)?;
        Ok(Registered {
            info: meta,
            definition: serde_json::from_str(&def)?,
        })
    }
    /// Return only the origin of an HTTP endpoint and redact local executable details.
    pub fn public_mcp(&self, id: &str) -> Result<Value, Error> {
        let registered = self.mcp_connection(id)?;
        let definition = match registered.definition {
            Definition::Stdio { .. } => {
                serde_json::json!({"transport":"stdio","command":"[redacted]"})
            }
            Definition::StreamableHttp { url, .. } => {
                let url = url::Url::parse(&url).map_err(|_| Error::InvalidArtifact)?;
                serde_json::json!({"transport":"streamable_http","url":url.origin().ascii_serialization()})
            }
        };
        Ok(
            serde_json::json!({"id":id,"revision":registered.info.revision,
            "status":if registered.info.enabled { "enabled" } else { "revoked" },"definition":definition}),
        )
    }

    pub fn mcp_list(&self, after: Option<&str>, limit: u8) -> Result<Vec<ConnectionInfo>, Error> {
        if limit == 0 || limit > 100 {
            return Err(Error::Invalid);
        }
        Ok(self.connection.prepare("SELECT name,revision,epoch,enabled,catalog_ref FROM mcp_connections WHERE name>?1 ORDER BY name LIMIT ?2")?
            .query_map(params![after.unwrap_or(""),limit],info)?.collect::<rusqlite::Result<_>>()?)
    }
    /// Reactivate only a locally approved profile after rechecking its displayed epoch.
    pub fn mcp_reactivate(&mut self, name: &str, expected: &str) -> Result<ConnectionInfo, Error> {
        if self.connection.execute("UPDATE mcp_connections SET enabled=1,catalog_ref=NULL,epoch=?3 WHERE name=?1 AND epoch=?2 AND enabled=0 AND EXISTS(SELECT 1 FROM mcp_approved_profiles p WHERE p.name=mcp_connections.name AND p.revision=mcp_connections.revision)",params![name,expected,ulid::Ulid::new().to_string()])? != 1{return Err(Error::Stale);}
        Ok(self.mcp_connection(name)?.info)
    }

    pub fn mcp_revoke(&mut self, name: &str, expected: &str) -> Result<ConnectionInfo, Error> {
        if self.connection.execute(
            "UPDATE mcp_connections SET enabled=0,catalog_ref=NULL,epoch=?3 WHERE name=?1 AND epoch=?2",
            params![name, expected,ulid::Ulid::new().to_string()],
        )? != 1
        {
            return Err(Error::Stale);
        }
        Ok(self.mcp_connection(name)?.info)
    }
    pub fn mcp_publish(
        &mut self,
        registered: &ConnectionInfo,
        tools: &Value,
    ) -> Result<ConnectionInfo, Error> {
        let encode = |epoch: &str| {
            serde_jcs::to_vec(
                &serde_json::json!({"connection":registered.name,"connection_revision":registered.revision,"epoch":epoch,"tools":tools}),
            )
        };
        let mut epoch = registered.epoch.clone();
        let mut canonical = encode(&epoch)?;
        if canonical.len() > 8 * 1024 * 1024 || tools.as_array().is_none_or(|v| v.len() > 512) {
            return Err(Error::Invalid);
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current:Option<String>=tx.query_row("SELECT catalog_ref FROM mcp_connections WHERE name=?1 AND revision=?2 AND epoch=?3 AND enabled=1",params![registered.name,registered.revision,registered.epoch],|r|r.get(0)).optional()?.ok_or(Error::Stale)?;
        if let Some(previous) = current {
            if previous == format!("{:x}", Sha256::digest(&canonical)) {
                tx.commit()?;
                return Ok(self.mcp_connection(&registered.name)?.info);
            }
            // A descriptor change followed by a reversion must never revive a previous grant.
            epoch = ulid::Ulid::new().to_string();
            canonical = encode(&epoch)?;
        }
        let blob = artifact::put(&tx, &self.blobs, "application/json", &canonical)?;
        tx.execute(
            "UPDATE mcp_connections SET catalog_ref=?1,epoch=?2 WHERE name=?3",
            params![blob.digest, epoch, registered.name],
        )?;
        tx.commit()?;
        Ok(self.mcp_connection(&registered.name)?.info)
    }
    pub fn mcp_catalog(&self, name: &str) -> Result<Value, Error> {
        let info = self.mcp_connection(name)?.info;
        if !info.enabled {
            return Err(Error::Stale);
        }
        let bytes = self.read_artifact(&info.catalog_ref.ok_or(Error::Invalid)?)?;
        let catalog: Value = serde_json::from_slice(&bytes)?;
        if catalog["epoch"] != info.epoch || catalog["connection_revision"] != info.revision {
            return Err(Error::Stale);
        }
        Ok(catalog)
    }
}

/// Canonical evidence shared by the live coordinator, restart and restore.
pub fn receipt(
    seal: &tenon_effects::SealedEffect,
    disposition: &str,
    output_ref: Option<&str>,
    at: &str,
) -> Value {
    let e = seal.effect();
    serde_json::json!({
        "version":1,"run_id":e.run_id,"generation":e.generation,"effect_id":e.effect_id,"principal":e.principal,
        "workspace_id":e.workspace_id,"workspace_revision":e.workspace_revision,"seal":seal.digest(),
        "operation":e.operation,"adapter_revision":e.adapter_revision,"policy_revision":e.policy_revision,
        "disposition":disposition,"output_ref":output_ref,"observed_at":at
    })
}

pub(crate) fn set_connection(
    db: &rusqlite::Connection,
    name: &str,
    canonical: &str,
    revision: &str,
    enabled: bool,
) -> Result<String, Error> {
    let epoch = ulid::Ulid::new().to_string();
    db.execute("INSERT INTO mcp_connections VALUES(?1,?2,?3,?4,?5,NULL) ON CONFLICT(name) DO UPDATE SET definition=excluded.definition,revision=excluded.revision,epoch=excluded.epoch,enabled=excluded.enabled,catalog_ref=NULL",params![name,canonical,revision,epoch,enabled])?;
    Ok(epoch)
}
