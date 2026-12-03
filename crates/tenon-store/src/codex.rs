//! Fenced mappings between a sealed delegation, a process instance and its upstream turn.
use crate::{
    Error, Store, artifact, journal,
    plugin_effects::{self, Step},
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use std::sync::Mutex;
use tenon_codex::{Journal, RunnerStatus, ThreadKey, TurnKey};
use tenon_core::{Counter, RunId};
use tenon_effects::{Operation, SealedEffect};
use tenon_protocol::RunState;

impl Store {
    pub fn prepare_delegation(&mut self, seal: &SealedEffect) -> Result<(), Error> {
        let e = seal.effect();
        let Operation::DelegatedTurn { input_ref, .. } = &e.operation else {
            return Err(Error::Invalid);
        };
        self.check_plugin_root(seal, &Step::Prepare)?;
        for digest in [input_ref, &e.adapter_revision, &e.policy_revision] {
            self.read_artifact(digest)?;
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let artifact = artifact::put(&tx, &self.blobs, "application/json", seal.canonical())?;
        if artifact.digest != seal.digest() {
            return Err(Error::Invalid);
        }
        tx.execute("INSERT INTO codex_turns(seal,run_id,generation,effect_id,owner,workspace,workspace_revision,backend_revision,policy_revision,phase) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'new')",
            params![seal.digest(),e.run_id.as_str(),String::from(e.generation),e.effect_id.as_str(),e.principal.as_str(),e.workspace_id.as_str(),e.workspace_revision,e.adapter_revision,e.policy_revision])?;
        plugin_effects::apply_step(&tx, seal, Step::Prepare)?;
        tx.commit()?;
        Ok(())
    }
    /// Close an authorized turn whose adapter failed before transmitting turn/start.
    pub fn close_unclaimed_delegation(&mut self, seal: &SealedEffect) -> Result<(), Error> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let phase: String = tx.query_row(
            "SELECT phase FROM codex_turns WHERE seal=?1",
            [seal.digest()],
            |r| r.get(0),
        )?;
        if !matches!(phase.as_str(), "new" | "bound") {
            return Err(Error::Stale);
        }
        let receipt = recover(
            &tx,
            &self.blobs,
            seal.digest(),
            "unsent",
            &plugin_effects::now(&tx)?,
        )?;
        plugin_effects::apply_step(&tx, seal, Step::Unsent(&receipt))?;
        tx.commit()?;
        Ok(())
    }
    pub fn delegation_mapping(&self, digest: &str) -> Result<Value, Error> {
        self.connection.query_row("SELECT run_id,generation,effect_id,instance,thread,turn,phase,receipt_ref FROM codex_turns WHERE seal=?1",[digest],|r|{
            Ok(json!({"run_id":r.get::<_,String>(0)?,"generation":r.get::<_,String>(1)?,"effect_id":r.get::<_,String>(2)?,"process_instance":r.get::<_,Option<String>>(3)?,"thread":r.get::<_,Option<String>>(4)?,"turn":r.get::<_,Option<String>>(5)?,"phase":r.get::<_,String>(6)?,"receipt_ref":r.get::<_,Option<String>>(7)?}))
        }).optional()?.ok_or(Error::Invalid)
    }
}
pub struct DelegationJournal<'a> {
    db: &'a Mutex<Store>,
    seal: &'a SealedEffect,
    account: Option<String>,
}
impl<'a> DelegationJournal<'a> {
    pub fn new(db: &'a Mutex<Store>, seal: &'a SealedEffect) -> Result<Self, Error> {
        let store = db.lock().map_err(|_| Error::Invalid)?;
        let e = seal.effect();
        if !matches!(e.operation, Operation::DelegatedTurn { .. })
            || store.owner_id()? != e.principal
            || store.plugin_effect_state(seal)?["to"] != "authorized"
            || store.delegation_mapping(seal.digest())?["phase"] != "new"
        {
            return Err(Error::Stale);
        }
        store.check_plugin_root(seal, &Step::Claim)?;
        Ok(Self {
            db,
            seal,
            account: None,
        })
    }
    fn mutate(
        &self,
        key: &ThreadKey,
        check_scope: bool,
        write: impl FnOnce(&Transaction<'_>, &artifact::Blobs) -> Result<(), Error>,
    ) -> Result<(), tenon_codex::Error> {
        let e = self.seal.effect();
        if key.run != e.run_id || key.generation != e.generation || key.effect != e.effect_id {
            return Err(tenon_codex::Error::Journal);
        }
        let action = || -> Result<(), Error> {
            let mut db = self.db.lock().map_err(|_| Error::Invalid)?;
            if check_scope {
                db.check_plugin_root(self.seal, &Step::Claim)?;
            }
            let Store {
                connection, blobs, ..
            } = &mut *db;
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let p = journal::projection(&tx, key.run.as_str())?;
            if !p.attempt_active
                || p.generation != key.generation
                || (check_scope && (p.cancel_requested || p.state != Some(RunState::Running)))
            {
                return Err(Error::Stale);
            }
            write(&tx, blobs)?;
            tx.commit()?;
            Ok(())
        };
        action().map_err(|_| tenon_codex::Error::Journal)
    }
    fn check_thread(
        &self,
        db: &rusqlite::Connection,
        thread: &str,
        resuming: bool,
    ) -> Result<(), Error> {
        let e = self.seal.effect();
        let exists:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM codex_turns WHERE thread=?1 AND backend_revision=?2 AND (NOT ?3 OR phase IN ('bound','claimed','acknowledged','unknown')))",params![thread,e.adapter_revision,resuming],|r|r.get(0))?;
        if exists {
            return Err(Error::Stale);
        }
        if resuming {
            let account = self.account.as_ref().ok_or(Error::Stale)?;
            let matched:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM codex_turns WHERE thread=?1 AND owner=?2 AND workspace=?3 AND workspace_revision=?4 AND backend_revision=?5 AND policy_revision=?6 AND account=?7 AND phase='completed')",
                params![thread,e.principal.as_str(),e.workspace_id.as_str(),e.workspace_revision,e.adapter_revision,e.policy_revision,account],|r|r.get(0))?;
            if !matched {
                return Err(Error::Stale);
            }
        }
        Ok(())
    }
    fn close(
        &self,
        key: &ThreadKey,
        turn: Option<&str>,
        outcome: &str,
        transcript: Option<&Value>,
    ) -> Result<(), tenon_codex::Error> {
        self.mutate(key,false,|tx,blobs|{
            let row:Option<(Option<String>,String)>=tx.query_row("SELECT turn,phase FROM codex_turns WHERE seal=?1 AND instance=?2 AND thread=?3",
                params![self.seal.digest(),key.process_instance,key.thread],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            let (bound,phase)=row.ok_or(Error::Stale)?;
            if if outcome=="unknown" {!matches!(phase.as_str(),"acknowledged"|"claimed")}else{phase!="acknowledged" || bound.as_deref()!=turn} {return Err(Error::Stale);}
            let output=transcript.map(|value| -> Result<String,Error> {Ok(artifact::put(tx,blobs,"application/json",&serde_jcs::to_vec(value)?)?.digest)}).transpose()?;
            let at=plugin_effects::now(tx)?;
            let receipt=receipt(self.seal,&key.process_instance,&key.thread,bound.as_deref(),outcome,output.as_deref(),&at);
            let artifact=artifact::put(tx,blobs,"application/json",&serde_jcs::to_vec(&receipt)?)?;
            tx.execute("UPDATE codex_turns SET phase=?2,receipt_ref=?3 WHERE seal=?1",params![self.seal.digest(),outcome,artifact.digest])?;
            let step=match outcome{"completed"=>Step::Succeeded(&artifact.digest),"failed"|"interrupted"=>Step::Failed(&artifact.digest),"unknown"=>Step::Unknown(&artifact.digest),_=>return Err(Error::Invalid)};
            plugin_effects::apply_step(tx,self.seal,step)
        })
    }
}
fn updated(rows: usize) -> Result<(), Error> {
    if rows == 1 { Ok(()) } else { Err(Error::Stale) }
}
fn receipt(
    seal: &SealedEffect,
    process: &str,
    thread: &str,
    turn: Option<&str>,
    outcome: &str,
    output: Option<&str>,
    at: &str,
) -> Value {
    let e = seal.effect();
    json!({"version":1,"seal":seal.digest(),"run_id":e.run_id,"generation":e.generation,"effect_id":e.effect_id,"workspace_id":e.workspace_id,"workspace_revision":e.workspace_revision,"adapter_revision":e.adapter_revision,"policy_revision":e.policy_revision,"process_instance":process,"thread":thread,"turn":turn,"runner_status":outcome,"transcript_ref":output,"observed_at":at})
}
impl Journal for DelegationJournal<'_> {
    fn needs_account(&self) -> bool {
        true
    }
    fn authenticated(&mut self, account: Option<&str>) -> Result<(), tenon_codex::Error> {
        use sha2::{Digest, Sha256};
        self.account = account.map(|s| format!("{:x}", Sha256::digest(s.as_bytes())));
        Ok(())
    }
    fn authorize_resume(
        &mut self,
        run: &RunId,
        generation: Counter,
        thread: &str,
    ) -> Result<(), tenon_codex::Error> {
        let e = self.seal.effect();
        if run != &e.run_id
            || generation != e.generation
            || !matches!(&e.operation,Operation::DelegatedTurn{thread_id:Some(t),..} if t==thread)
        {
            return Err(tenon_codex::Error::Journal);
        }
        let db = self.db.lock().map_err(|_| tenon_codex::Error::Journal)?;
        self.check_thread(&db.connection, thread, true)
            .map_err(|_| tenon_codex::Error::Journal)
    }
    fn record_thread(&mut self, key: &ThreadKey) -> Result<(), tenon_codex::Error> {
        self.mutate(key,true,|tx,_|{
            let Operation::DelegatedTurn{thread_id,..}=&self.seal.effect().operation else{return Err(Error::Invalid)};
            if thread_id.as_ref().is_some_and(|id|id!=&key.thread){return Err(Error::Stale);}
            self.check_thread(tx,&key.thread,thread_id.is_some())?;
            let rows=tx.execute("UPDATE codex_turns SET instance=?2,thread=?3,account=?4,phase='bound' WHERE seal=?1 AND phase='new'",params![self.seal.digest(),key.process_instance,key.thread,self.account])?;
            updated(rows)
        })
    }
    fn claim(&mut self, key: &ThreadKey) -> Result<(), tenon_codex::Error> {
        self.mutate(key,true,|tx,_|{
            updated(tx.execute("UPDATE codex_turns SET phase='claimed' WHERE seal=?1 AND instance=?2 AND thread=?3 AND phase='bound'",params![self.seal.digest(),key.process_instance,key.thread])?)?;
            plugin_effects::apply_step(tx,self.seal,Step::Claim)
        })
    }
    fn acknowledge(&mut self, key: &TurnKey) -> Result<(), tenon_codex::Error> {
        self.mutate(&key.owner,false,|tx,_|updated(tx.execute("UPDATE codex_turns SET turn=?4,phase='acknowledged' WHERE seal=?1 AND instance=?2 AND thread=?3 AND phase='claimed'",params![self.seal.digest(),key.owner.process_instance,key.owner.thread,key.turn])?))
    }
    fn finish(&mut self, key: &TurnKey, status: RunnerStatus) -> Result<(), tenon_codex::Error> {
        self.finish_with_transcript(key, status, &json!([]))
    }
    fn finish_with_transcript(
        &mut self,
        key: &TurnKey,
        status: RunnerStatus,
        items: &Value,
    ) -> Result<(), tenon_codex::Error> {
        self.close(
            &key.owner,
            Some(&key.turn),
            match status {
                RunnerStatus::Completed => "completed",
                RunnerStatus::Failed => "failed",
                RunnerStatus::Interrupted => "interrupted",
            },
            Some(items),
        )
    }
    fn unknown(&mut self, key: &ThreadKey) -> Result<(), tenon_codex::Error> {
        self.close(key, None, "unknown", None)
    }
}
pub(crate) fn recover(
    tx: &Transaction<'_>,
    blobs: &artifact::Blobs,
    digest: &str,
    to: &str,
    at: &str,
) -> Result<String, Error> {
    let item = artifact::lookup(tx, digest)?.ok_or(Error::ArtifactNotFound)?;
    let seal =
        SealedEffect::verify_json(&blobs.read(&item)?, digest, 8192).map_err(|_| Error::Invalid)?;
    let (process, thread, turn): (Option<String>, Option<String>, Option<String>) = tx.query_row(
        "SELECT instance,thread,turn FROM codex_turns WHERE seal=?1",
        [digest],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut rec = receipt(
        &seal,
        process.as_deref().unwrap_or(""),
        thread.as_deref().unwrap_or(""),
        turn.as_deref(),
        to,
        None,
        at,
    );
    rec["process_instance"] = json!(process);
    rec["thread"] = json!(thread);
    let blob = artifact::put(tx, blobs, "application/json", &serde_jcs::to_vec(&rec)?)?;
    updated(tx.execute("UPDATE codex_turns SET phase=?2,receipt_ref=?3 WHERE seal=?1 AND phase IN ('new','bound','claimed','acknowledged')",params![digest,to,blob.digest])?)?;
    Ok(blob.digest)
}
