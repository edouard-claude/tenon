//! Supervise admitted session workflows and their claimed children.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tenon_core::RunId;
use tenon_store::Store;
use tokio::{sync::watch, task::JoinHandle};
pub fn spawn(
    store: Arc<Mutex<Store>>,
    configuration: impl Fn() -> Option<Arc<crate::config::ConfigRevision>> + Send + Sync + 'static,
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
            let config = configuration();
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
                let result =
                    crate::workflow::advance_with_config(&mut db, &id, None, cfg.as_deref());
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
                                    crate::worker::run_one(store, path, Some(child.clone())).await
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
