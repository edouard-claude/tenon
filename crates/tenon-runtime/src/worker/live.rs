//! Lossy, process-local previews. The final journal message always supersedes these bytes.
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tenon_core::{Counter, RunId};
const RUNS: usize = 64;
const BYTES: usize = 32 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Preview {
    pub message_id: String,
    pub generation: Counter,
    pub text: String,
    pub truncated: bool,
}
#[derive(Clone, Default)]
pub struct LiveText(Arc<Mutex<HashMap<RunId, Preview>>>);
impl LiveText {
    pub fn visible(&self, run: &tenon_store::runs::RunView) -> Option<Preview> {
        if run.state != tenon_protocol::RunState::Running {
            return None;
        }
        self.preview(&run.id)
            .filter(|p| p.generation == run.generation)
    }
    fn preview(&self, id: &RunId) -> Option<Preview> {
        self.0.lock().ok()?.get(id).cloned()
    }
    pub(super) fn begin(
        &self,
        id: &RunId,
        generation: Counter,
        message_id: &str,
    ) -> Option<Active> {
        let mut map = self.0.lock().ok()?;
        if map
            .get(id)
            .is_some_and(|p| p.generation.get() > generation.get())
            || (!map.contains_key(id) && map.len() >= RUNS)
        {
            return None;
        }
        map.insert(
            id.clone(),
            Preview {
                message_id: message_id.to_owned(),
                generation,
                text: String::new(),
                truncated: false,
            },
        );
        Some(Active {
            hub: self.clone(),
            id: id.clone(),
            generation,
            message_id: message_id.to_owned(),
        })
    }
}
pub(super) struct Active {
    hub: LiveText,
    id: RunId,
    generation: Counter,
    message_id: String,
}
impl Active {
    pub(super) fn push(&self, text: &str) {
        if let Ok(mut map) = self.hub.0.lock()
            && let Some(v) = map.get_mut(&self.id)
            && v.generation == self.generation
            && v.message_id == self.message_id
            && !v.truncated
        {
            let n = (BYTES - v.text.len()).min(text.len());
            let mut boundary = n;
            while !text.is_char_boundary(boundary) {
                boundary -= 1
            }
            v.text.push_str(&text[..boundary]);
            v.truncated = boundary < text.len();
        }
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        if let Ok(mut map) = self.hub.0.lock()
            && map
                .get(&self.id)
                .is_some_and(|v| v.generation == self.generation && v.message_id == self.message_id)
        {
            map.remove(&self.id);
        }
    }
}
