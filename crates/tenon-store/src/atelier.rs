//! Small projections for the operator's session navigation.
use crate::{Error, Store};
use rusqlite::OptionalExtension;
use tenon_core::SessionId;

#[derive(Clone, Debug)]
pub struct AtelierSession {
    pub id: SessionId,
    pub title: String,
    pub workspace: String,
}

fn session(row: &rusqlite::Row<'_>) -> rusqlite::Result<AtelierSession> {
    let raw: String = row.get(0)?;
    let id = raw.parse().map_err(|_| rusqlite::Error::InvalidQuery)?;
    let title: Option<String> = row.get(1)?;
    Ok(AtelierSession {
        id,
        title: title
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Session {}", &raw[raw.len() - 8..])),
        workspace: row.get(2)?,
    })
}
impl Store {
    pub fn atelier_session(&self, id: &SessionId) -> Result<Option<AtelierSession>, Error> {
        Ok(self.connection.query_row("SELECT s.id,s.title,w.label FROM managed_sessions s JOIN workspaces w ON w.id=s.workspace WHERE s.id=?1", [id.as_str()], session).optional()?)
    }
    pub fn recent_atelier_sessions(&self) -> Result<Vec<AtelierSession>, Error> {
        let mut stmt = self.connection.prepare("SELECT s.id,s.title,w.label FROM managed_sessions s JOIN workspaces w ON w.id=s.workspace ORDER BY s.id DESC LIMIT 12")?;
        Ok(stmt
            .query_map([], session)?
            .collect::<rusqlite::Result<_>>()?)
    }
}
