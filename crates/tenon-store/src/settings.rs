//! Durable receipt for a settings publication crossing the SQLite / atomic rename boundary.
use super::*;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone)]
pub struct SettingsReply {
    pub status: u16,
    pub revision: String,
    pub body_ref: String,
}
#[derive(Serialize, Deserialize)]
pub struct SettingsIntent {
    pub operation: String,
    pub key: String,
    pub fingerprint: String,
    pub previous: String,
    pub next: String,
    pub settings_ref: String,
    pub resource: Option<(String, String)>,
    pub reply: SettingsReply,
}
const KEY: &str = "materialize";
impl Store {
    pub fn settings_pending(&self, scope: &str) -> Result<Option<SettingsIntent>, Error> {
        let text: Option<String> = self
            .connection
            .query_row(
                "SELECT reply FROM idempotency WHERE actor=?1 AND operation=?2 AND key=?3",
                params![self.owner_id()?.as_str(), scope, KEY],
                |r| r.get(0),
            )
            .optional()?;
        text.map(|s| serde_json::from_str(&s).map_err(Into::into))
            .transpose()
    }
    pub fn cached_settings(
        &self,
        op: &str,
        key: &str,
    ) -> Result<Option<(String, SettingsReply)>, Error> {
        let found:Option<(String,String)>=self.connection.query_row("SELECT fingerprint,reply FROM idempotency WHERE actor=?1 AND operation=?2 AND key=?3 AND expires_at>unixepoch()",
            params![self.owner_id()?.as_str(),op,key],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        found
            .map(|(hash, s)| Ok((hash, serde_json::from_str(&s)?)))
            .transpose()
    }
    pub fn stage_settings(&mut self, scope: &str, intent: &SettingsIntent) -> Result<(), Error> {
        self.connection.execute(
            "INSERT INTO idempotency VALUES(?1,?2,?3,?4,?5,9223372036854775807)",
            params![
                self.owner_id()?.as_str(),
                scope,
                KEY,
                intent.fingerprint,
                serde_json::to_string(intent)?
            ],
        )?;
        Ok(())
    }
    pub fn finish_settings(
        &mut self,
        scope: &str,
        intent: &SettingsIntent,
        status: u16,
    ) -> Result<(), Error> {
        let owner = self.owner_id()?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "DELETE FROM idempotency WHERE actor=?1 AND operation=?2 AND key=?3 AND fingerprint=?4",
            params![owner.as_str(), scope, KEY, intent.fingerprint],
        )? != 1
        {
            return Err(Error::Stale);
        }
        tx.execute("DELETE FROM idempotency WHERE expires_at<=unixepoch()", [])?;
        let mut reply = intent.reply.clone();
        reply.status = status;
        tx.execute(
            "INSERT INTO idempotency VALUES(?1,?2,?3,?4,?5,unixepoch()+86400)",
            params![
                owner.as_str(),
                intent.operation,
                intent.key,
                intent.fingerprint,
                serde_json::to_string(&reply)?
            ],
        )?;
        tx.commit()?;
        Ok(())
    }
}
