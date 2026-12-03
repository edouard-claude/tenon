use serde::Deserialize;
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use tenon_core::Counter;
use tenon_protocol::Event;
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Document, Element, EventSource, HtmlInputElement, MessageEvent, Response, Window};

const DURABLE: &[&str] = &[
    "run.transition",
    "attempt.transition",
    "node.transition",
    "effect.transition",
    "approval.decision",
    "verification.result",
    "workspace.checkpoint",
    "message.finalized",
];
type Result<T> = std::result::Result<T, String>;

struct Feed {
    document: Document,
    window: Window,
    source: EventSource,
    run: String,
    session: String,
    cursor: Cell<u64>,
    generation: Cell<u64>,
    state: RefCell<String>,
    closed: Cell<bool>,
    final_seen: Cell<bool>,
    snapshot_ticket: Cell<u64>,
}
#[derive(Deserialize)]
struct Preview {
    generation: Counter,
    message_id: String,
    text: String,
    truncated: bool,
}
impl Feed {
    fn element(&self, id: &str) -> Option<Element> {
        self.document.get_element_by_id(id)
    }
    fn text(&self, id: &str, value: &str) {
        if let Some(el) = self.element(id) {
            el.set_text_content(Some(value));
        }
    }
    fn input(&self, id: &str, value: &str) {
        if let Some(el) = self
            .element(id)
            .and_then(|e| e.dyn_into::<HtmlInputElement>().ok())
        {
            el.set_value(value);
        }
    }
    fn hidden(&self, id: &str, hide: bool) {
        if let Some(el) = self.element(id) {
            let _ = if hide {
                el.set_attribute("hidden", "")
            } else {
                el.remove_attribute("hidden")
            };
        }
    }
    fn close(&self) {
        self.closed.set(true);
        self.source.close();
    }
    async fn get(&self, path: &str) -> Result<Value> {
        let response = JsFuture::from(self.window.fetch_with_str(path))
            .await
            .map_err(|_| "The connection was interrupted. Refresh to load the saved snapshot.")?
            .dyn_into::<Response>()
            .map_err(|_| "Unreadable response.")?;
        if !response.ok() {
            return Err(format!(
                "Snapshot unavailable (HTTP {}). Refresh to retry.",
                response.status()
            ));
        }
        let value = JsFuture::from(response.text().map_err(|_| "Unreadable snapshot.")?)
            .await
            .map_err(|_| "Snapshot download was interrupted.")?
            .as_string()
            .ok_or("Invalid snapshot.")?;
        serde_json::from_str(&value).map_err(|_| "Invalid JSON snapshot.".into())
    }
    fn transcript(self: &Rc<Self>) {
        if self.element("live-answer").is_none() {
            return;
        }
        let ticket = self.snapshot_ticket.get().wrapping_add(1);
        self.snapshot_ticket.set(ticket);
        let feed = self.clone();
        spawn_local(async move {
            let result = feed.get(&format!("/v1/sessions/{}", feed.session)).await;
            if feed.snapshot_ticket.get() != ticket {
                return;
            }
            match result {
                Ok(data) => {
                    if let Some(turn) = data["turns"]
                        .as_array()
                        .and_then(|rows| rows.iter().find(|r| r["run"].as_str() == Some(&feed.run)))
                    {
                        if let Some(user) = turn["user"].as_str() {
                            feed.text("live-user", user);
                        }
                        if let Some(reply) = turn["assistant"].as_str() {
                            feed.final_seen.set(true);
                            feed.text("live-answer", reply);
                        } else if feed.closed.get() {
                            feed.text("live-answer", "");
                        }
                    } else if feed.closed.get() {
                        feed.text("live-answer", "");
                    }
                }
                Err(error) => feed.text("live-status", &error),
            }
        });
    }
    fn approval(self: &Rc<Self>) {
        if self.element("approval").is_none() {
            return;
        }
        let feed = self.clone();
        spawn_local(async move {
            let result = feed.get(&format!("/v1/runs/{}/approval", feed.run)).await;
            if *feed.state.borrow() != "awaiting_approval" {
                return;
            }
            match result {
                Ok(data) => {
                    let pending = &data["pending"];
                    let fields = (
                        pending["seal"].as_str(),
                        pending["approval_id"].as_str(),
                        pending["expected_seq"].as_str(),
                    );
                    if let (Some(seal), Some(id), Some(seq)) = fields {
                        feed.input("approval-id", id);
                        feed.input("approval-seal", seal);
                        feed.input("approval-seq", seq);
                        feed.text("approval-digest", seal);
                        let details = serde_json::json!({"effect":pending["effect"],"input":pending["input"],"limits":pending["limits"]});
                        if let Ok(pretty) = serde_json::to_string_pretty(&details) {
                            feed.text("approval-description", &pretty);
                        }
                        feed.hidden("approval", false);
                    } else {
                        feed.hidden("approval", true);
                    }
                }
                Err(error) => feed.text("live-status", &error),
            }
        });
    }
    fn append_event(&self, event: &Event) -> Result<()> {
        let Some(list) = self.element("live-events") else {
            return Ok(());
        };
        if list.child_element_count() >= 40
            && let Some(first) = list.first_element_child()
        {
            first.remove();
        }
        let details = self
            .document
            .create_element("details")
            .map_err(|_| "Could not show event.")?;
        details.set_class_name("event");
        let summary = self
            .document
            .create_element("summary")
            .map_err(|_| "Could not show event.")?;
        summary.set_text_content(Some(&format!(
            "#{} {} {}",
            event.seq.get(),
            event.kind,
            event.at
        )));
        let pre = self
            .document
            .create_element("pre")
            .map_err(|_| "Could not show event.")?;
        pre.set_text_content(Some(
            &serde_json::to_string_pretty(&event.data).map_err(|_| "Invalid event body.")?,
        ));
        details
            .append_child(&summary)
            .map_err(|_| "Could not show event.")?;
        details
            .append_child(&pre)
            .map_err(|_| "Could not show event.")?;
        list.append_child(&details)
            .map_err(|_| "Could not show event.")?;
        Ok(())
    }
    fn event(self: &Rc<Self>, frame: MessageEvent) -> Result<()> {
        let raw = frame.data().as_string().ok_or("Invalid event data.")?;
        if frame.type_() == "message.preview" {
            let preview: Preview = serde_json::from_str(&raw).map_err(|_| "Invalid preview.")?;
            if !self.closed.get()
                && !self.final_seen.get()
                && preview.generation.get() == self.generation.get()
                && preview.message_id.starts_with("msg_")
            {
                self.text("live-answer", &preview.text);
                self.text(
                    "live-status",
                    if preview.truncated {
                        "Partial preview reached its display limit. Waiting for the saved reply."
                    } else {
                        "Streaming response…"
                    },
                );
            }
            return Ok(());
        }
        let event: Event = serde_json::from_str(&raw).map_err(|_| "Invalid journal frame.")?;
        let seq = event.seq.get();
        if event.run_id.as_str() != self.run
            || event.kind != frame.type_()
            || frame.last_event_id() != seq.to_string()
        {
            return Err("Journal identity mismatch. Refresh the snapshot.".into());
        }
        if seq <= self.cursor.get() {
            return Ok(());
        }
        if self.cursor.get().checked_add(1) != Some(seq) {
            return Err("A journal event is missing. Refresh to load the saved snapshot.".into());
        }
        self.cursor.set(seq);
        self.text("summary-seq", &seq.to_string());
        self.input("live-expected", &seq.to_string());
        if self.generation.replace(event.generation.get()) != event.generation.get() {
            self.final_seen.set(false);
            self.text("live-answer", "");
        }
        self.text("summary-generation", &event.generation.get().to_string());
        self.append_event(&event)?;
        if event.kind == "message.finalized" {
            if event.data.get("role").and_then(Value::as_str) == Some("assistant") {
                self.final_seen.set(true);
            }
            self.transcript();
        }
        if event.kind == "approval.decision" {
            self.hidden("approval", true);
        }
        if event.kind == "run.transition" {
            let state = event
                .data
                .get("to")
                .and_then(Value::as_str)
                .ok_or("Invalid run transition.")?;
            self.state.replace(state.into());
            self.text("summary-state", state);
            self.text("live-state", state);
            self.hidden(
                "cancel-form",
                !matches!(
                    state,
                    "queued" | "running" | "awaiting_approval" | "verifying"
                ),
            );
            if state == "awaiting_approval" {
                self.approval()
            } else {
                self.hidden("approval", true);
            }
            if matches!(state, "succeeded" | "failed" | "cancelled") {
                self.close();
                self.text("live-status", "Saved run snapshot.");
                self.transcript();
            }
        }
        Ok(())
    }
}
fn mount(window: Window, document: Document, root: &Element) -> Result<()> {
    if root.get_attribute("data-observe").as_deref() != Some("true") {
        return Ok(());
    }
    let attr = |name: &str| root.get_attribute(name).ok_or("Missing stream attributes.");
    let run = attr("data-run")?;
    let session = attr("data-session")?;
    let cursor = attr("data-seq")?
        .parse()
        .map_err(|_| "Invalid event cursor.")?;
    // EventSource automatically sends Last-Event-ID on reconnect. Only durable frames carry one.
    let source = EventSource::new(&format!("/v1/runs/{run}/events?after={cursor}"))
        .map_err(|_| "Could not open the journal stream.")?;
    let feed = Rc::new(Feed {
        document,
        window,
        source,
        run,
        session,
        cursor: Cell::new(cursor),
        generation: Cell::new(
            attr("data-generation")?
                .parse()
                .map_err(|_| "Invalid generation.")?,
        ),
        state: RefCell::new(attr("data-state")?),
        closed: Cell::new(false),
        final_seen: Cell::new(false),
        snapshot_ticket: Cell::new(0),
    });
    let f = feed.clone();
    let on_event = Closure::<dyn FnMut(MessageEvent)>::new(move |event| {
        if let Err(error) = f.event(event) {
            f.close();
            f.text("live-status", &error);
        }
    });
    for kind in DURABLE.iter().copied().chain(["message.preview"]) {
        feed.source
            .add_event_listener_with_callback(kind, on_event.as_ref().unchecked_ref())
            .map_err(|_| "Cannot observe journal events.")?;
    }
    on_event.forget();
    let f = feed.clone();
    let on_open =
        Closure::<dyn FnMut()>::new(move || f.text("live-status", "Connected to the run journal."));
    feed.source
        .set_onopen(Some(on_open.as_ref().unchecked_ref()));
    on_open.forget();
    let f = feed.clone();
    let on_error = Closure::<dyn FnMut()>::new(move || {
        if f.closed.get() {
            return;
        }
        if f.source.ready_state() == EventSource::CLOSED {
            f.text(
                "live-status",
                "Stream closed. Refresh to verify your session and run state.",
            );
        } else {
            f.text(
                "live-status",
                &format!(
                    "Connection interrupted. Reconnecting after event {}.",
                    f.cursor.get()
                ),
            );
        }
    });
    feed.source
        .set_onerror(Some(on_error.as_ref().unchecked_ref()));
    on_error.forget();
    Ok(())
}
pub(super) fn start(window: Window, document: Document, root: Element) {
    if let Err(e) = mount(window, document.clone(), &root)
        && let Some(status) = document.get_element_by_id("live-status")
    {
        status.set_text_content(Some(&e));
    }
}
