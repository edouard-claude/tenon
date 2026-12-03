use super::{Result, database, random, unavailable, validate_origin};
use clap::{Subcommand, ValueEnum};
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::path::Path;
use tenon_core::{PrincipalId, WorkspaceId};
use tenon_runtime::runs::{Authority, Role};
pub(super) const SCHEMA:&str="CREATE TABLE IF NOT EXISTS tokens(
    id TEXT PRIMARY KEY, digest BLOB NOT NULL UNIQUE, actor TEXT NOT NULL,
    origin TEXT NOT NULL, workspace TEXT NOT NULL, role TEXT NOT NULL CHECK(role IN ('viewer','operator')),
    expires INTEGER NOT NULL, revoked INTEGER) STRICT;";
#[derive(Clone, Copy, ValueEnum)]
pub enum Access {
    Viewer,
    Operator,
}
#[derive(Subcommand)]
pub enum Command {
    Issue {
        #[arg(long)]
        workspace: WorkspaceId,
        #[arg(long, value_enum)]
        role: Access,
        #[arg(long, default_value = "http://127.0.0.1:7337")]
        origin: String,
        #[arg(long,default_value_t=900,value_parser=clap::value_parser!(u32).range(1..=86400))]
        ttl_seconds: u32,
    },
    Revoke {
        id: String,
    },
}

pub fn execute(home: &Path, cmd: Command) -> Result<()> {
    let mut db = database(home, false)?;
    match cmd {
        Command::Issue {
            workspace,
            role,
            origin,
            ttl_seconds,
        } => {
            validate_origin(&origin)?;
            let journal = rusqlite::Connection::open_with_flags(
                home.canonicalize()
                    .map_err(unavailable)?
                    .join("tenon.sqlite"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .map_err(unavailable)?;
            let registered: bool = journal
                .query_row(
                    "SELECT exists(SELECT 1 FROM workspaces WHERE id=?1)",
                    [workspace.as_str()],
                    |r| r.get(0),
                )
                .map_err(unavailable)?;
            if !registered {
                return Err((2, "unknown workspace".into()));
            }
            let token = random()?;
            let id = format!("tok_{}", ulid::Ulid::new());
            let digest = Sha256::digest(token.as_bytes());
            let role = match role {
                Access::Operator => "operator",
                Access::Viewer => "viewer",
            };
            let tx = db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(unavailable)?;
            tx.execute("DELETE FROM tokens WHERE expires < unixepoch()-86400", [])
                .map_err(unavailable)?;
            let count: i64 = tx
                .query_row(
                    "SELECT count(*) FROM tokens WHERE expires>unixepoch() AND revoked IS NULL",
                    [],
                    |r| r.get(0),
                )
                .map_err(unavailable)?;
            if count >= 256 {
                return Err((4, "too many active run credentials".into()));
            }
            let n=tx.execute("INSERT INTO tokens SELECT ?1,?2,actor,?3,?4,?5,unixepoch()+?6,NULL FROM identity WHERE slot=1",
                params![id,digest.as_slice(),origin,workspace.as_str(),role,ttl_seconds]).map_err(unavailable)?;
            if n != 1 {
                return Err((4, "initialize this home before issuing credentials".into()));
            }
            tx.commit().map_err(unavailable)?;
            println!(
                "{}",
                serde_json::json!({"id":id,"token":token,"role":role,"workspace_id":workspace,"origin":origin,"ttl_seconds":ttl_seconds})
            );
        }
        Command::Revoke { id } => {
            if db
                .execute(
                    "UPDATE tokens SET revoked=coalesce(revoked,unixepoch()) WHERE id=?1",
                    [&id],
                )
                .map_err(unavailable)?
                != 1
            {
                return Err((2, "unknown credential id".into()));
            }
            println!("{}", serde_json::json!({"id":id,"revoked":true}));
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Credential {
    digest: [u8; 32],
    origin: String,
}
impl Credential {
    pub(crate) fn new(token: &str, origin: &str) -> Self {
        Self {
            digest: Sha256::digest(token.as_bytes()).into(),
            origin: origin.to_owned(),
        }
    }
    pub(crate) fn from_digest(digest: [u8; 32], origin: &str) -> Self {
        Self {
            digest,
            origin: origin.to_owned(),
        }
    }
    pub(crate) fn authority(
        &self,
        home: &Path,
        principal: &PrincipalId,
    ) -> Result<Option<Authority>> {
        let db = database(home, false)?;
        let grant:Option<(String,String)>=db.query_row("SELECT workspace,role FROM tokens WHERE digest=?1 AND origin=?2 AND actor=?3 AND revoked IS NULL AND expires>unixepoch()",
            params![self.digest.as_slice(),self.origin,principal.as_str()],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(unavailable)?;
        grant
            .map(|(ws, role)| {
                Ok(Authority {
                    principal: principal.clone(),
                    workspace: Some(ws.parse().map_err(unavailable)?),
                    role: match role.as_str() {
                        "viewer" => Role::Viewer,
                        "operator" => Role::Operator,
                        _ => return Err(unavailable("invalid role")),
                    },
                })
            })
            .transpose()
    }
}
