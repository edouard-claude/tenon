use std::time::Duration;
use tenon_core::RunId;
use tenon_store::{
    Store,
    schedules::{DateTime, ScheduleStoreError, Utc},
};
use tokio::{sync::watch, task::JoinHandle};

// Keep the store lock for a bounded sweep. A new owner rediscovers queued
// runs from their atomic fire records even if a previous owner lost this cursor.
#[derive(Default)]
struct Cursor {
    schedule: Option<String>,
    run: Option<RunId>,
}

impl Cursor {
    fn poll(
        &mut self,
        store: &mut Store,
        max_active: u32,
        max_queued: u32,
        now: DateTime<Utc>,
    ) -> Result<Duration, ScheduleStoreError> {
        let mut more = false;
        if store.scheduled_queue_available(max_queued)? {
            let page = store.schedules(self.schedule.as_deref(), 4)?;
            for entry in page.items {
                if entry.definition.enabled
                    && store.scheduled_queue_available(max_queued)?
                    && let Err(error) = store.tick_local_schedule(&entry.id, now)
                    && !matches!(error, ScheduleStoreError::Unavailable)
                {
                    eprintln!("schedule {} tick failed: {error}", entry.id.as_str());
                }
            }
            self.schedule = page.next_cursor;
            more = self.schedule.is_some();
        }
        self.run = store.next_scheduled_run(self.run.as_ref(), max_active)?;
        if let Some(id) = &self.run {
            if let Err(error) = tenon_runtime::workflow::advance(store, id, None) {
                eprintln!("scheduled run {} advance failed: {error}", id.as_str());
            }
            more = true;
        }
        Ok(if more {
            Duration::from_millis(50)
        } else {
            Duration::from_secs(1)
        })
    }
}

pub(super) fn spawn(api: super::Api, mut stop: watch::Receiver<bool>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut cursor = Cursor::default();
        while !*stop.borrow() {
            let cfg = api.config();
            let max_active = cfg
                .as_ref()
                .and_then(|c| c.config().limits.max_runs)
                .unwrap_or(1);
            let max_queued = cfg
                .as_ref()
                .and_then(|c| c.config().limits.max_queued)
                .unwrap_or(128);
            let store = api.0.store.clone();
            let result = tokio::task::spawn_blocking(move || {
                let delay = match store.lock() {
                    Ok(mut db) => cursor.poll(
                        &mut db,
                        max_active,
                        max_queued,
                        std::time::SystemTime::now().into(),
                    ),
                    Err(_) => return None,
                };
                Some((cursor, delay))
            })
            .await;
            let Ok(Some((next, delay))) = result else {
                break;
            };
            cursor = next;
            let delay = delay.unwrap_or_else(|error| {
                eprintln!("scheduler poll failed: {error}");
                Duration::from_secs(1)
            });
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = stop.changed() => break,
            }
        }
    })
}

pub(super) fn managed_workflows(
    api: super::Api,
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut cursor = None;
        let mut active = std::collections::BTreeSet::new();
        let mut children = tokio::task::JoinSet::new();
        while !*stop.borrow() {
            while let Some(Ok(id)) = children.try_join_next() {
                active.remove(&id);
            }
            let store = api.0.store.clone();
            let config = api.config();
            let max_active = config
                .as_ref()
                .and_then(|c| c.config().limits.max_runs)
                .unwrap_or(1);
            let db = store.clone();
            let cfg = config.clone();
            let next = tokio::task::spawn_blocking(move || {
                let mut db = db.lock().ok()?;
                let id = db
                    .next_managed_workflow(cursor.as_ref(), max_active)
                    .ok()??;
                let result = tenon_runtime::workflow::advance_with_config(
                    &mut db,
                    &id,
                    None,
                    cfg.as_deref(),
                );
                let pending = match result {
                    Ok(status) => {
                        serde_json::from_value::<Vec<RunId>>(status["pending_children"].clone())
                            .unwrap_or_default()
                    }
                    Err(error) => {
                        eprintln!("managed workflow {}: {error}", id.as_str());
                        Vec::new()
                    }
                };
                Some((id, pending))
            })
            .await
            .ok()
            .flatten();
            let delay = if let Some((id, pending)) = next {
                cursor = Some(id);
                if let Some(cfg) = &config {
                    for child in pending {
                        if active.len() >= max_active as usize {
                            break;
                        }
                        if active.insert(child.clone()) {
                            let store = store.clone();
                            let path = cfg.path().to_owned();
                            children.spawn(async move {
                                if let Err(error) =
                                    tenon_runtime::worker::run_one(store, path, Some(child.clone()))
                                        .await
                                {
                                    eprintln!("workflow child {}: {error}", child.as_str());
                                }
                                child
                            });
                        }
                    }
                }
                Duration::from_millis(100)
            } else {
                cursor = None;
                Duration::from_millis(350)
            };
            tokio::select! {
                _=stop.changed()=>break,
                _=tokio::time::sleep(delay)=>{},
                Some(Ok(id))=children.join_next(),if !children.is_empty()=>{active.remove(&id);}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tenon_protocol::RunState;
    use tenon_store::{definitions::WorkflowDefinition, schedules::ScheduleDefinition};

    #[test]
    fn capacity_and_restart_preserve_one_fire_and_its_gate() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let mut db = Store::open(&home).unwrap();
        let workspace = db.register_workspace(&root, "fixture").unwrap();
        let wf = WorkflowDefinition::parse(br#"{"version":1,"id":"review","max_parallel":1,"nodes":[{"id":"choice","kind":"gate","target":"Approve?","inputs":{}}],"edges":[]}"#).unwrap();
        db.publish_workflow(&wf, None).unwrap();
        let now = std::time::SystemTime::now();
        let due: DateTime<Utc> = now.into();
        let before = (now - Duration::from_secs(5)).into();
        let owner = db.owner_id().unwrap();
        let data = json!({"workspace_id":workspace.id,"workflow_revision":wf.revision(),"inputs":{},
            "trigger":{"at":due.to_rfc3339()},"misfire":"latest","lookback_seconds":60,"enabled":true});
        let def = ScheduleDefinition::parse(&serde_json::to_vec(&data).unwrap()).unwrap();
        let first = db.create_schedule(&def, &owner, before).unwrap().id;
        let second = db.create_schedule(&def, &owner, before).unwrap().id;
        Cursor::default().poll(&mut db, 0, 1, due).unwrap();
        let queued = db.next_scheduled_run(None, 1).unwrap().unwrap();
        assert!(!db.scheduled_queue_available(1).unwrap());
        drop(db);
        let mut db = Store::open(&home).unwrap();
        db.recover_now().unwrap();
        let mut cursor = Cursor::default();
        for _ in 0..3 {
            cursor.poll(&mut db, 1, 1, due).unwrap();
        }
        assert_eq!(
            db.run_projection(&queued).unwrap().state,
            Some(RunState::AwaitingApproval)
        );
        for id in [first, second] {
            assert_eq!(db.schedule_fires(&id, None, 5).unwrap().len(), 1);
        }
        assert!(db.next_scheduled_run(None, 1).unwrap().is_none());
        assert!(db.next_scheduled_run(None, 2).unwrap().is_some());
    }
}
