use crate::language::{current, text};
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
    activity_busy: Cell<bool>,
    activity_dirty: Cell<bool>,
    approval_ticket: Cell<u64>,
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
            .map_err(|_| {
                text(
                    "The connection was interrupted. Reload to fetch the last saved state.",
                    "Connexion interrompue. Actualisez pour charger le dernier état enregistré.",
                )
            })?
            .dyn_into::<Response>()
            .map_err(|_| text("Could not read the response.", "Réponse illisible."))?;
        if !response.ok() {
            return Err(format!(
                "{} (HTTP {}). {}",
                text("State unavailable", "État indisponible"),
                response.status(),
                text("Reload to try again.", "Actualisez pour réessayer.")
            ));
        }
        let value = JsFuture::from(response.text().map_err(|_| {
            text(
                "Could not read the saved state.",
                "État enregistré illisible.",
            )
        })?)
        .await
        .map_err(|_| {
            text(
                "Loading the saved state was interrupted.",
                "Chargement de l’état interrompu.",
            )
        })?
        .as_string()
        .ok_or(text("Invalid saved state.", "État enregistré invalide."))?;
        serde_json::from_str(&value)
            .map_err(|_| text("Invalid JSON state.", "État JSON invalide.").into())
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
    fn grant_enabled(&self, enabled: bool) {
        if let Some(button) = self.element("approval-grant") {
            if enabled {
                let _ = button.remove_attribute("disabled");
            } else {
                let _ = button.set_attribute("disabled", "");
            }
        }
    }
    fn approval(self: &Rc<Self>) {
        if self.element("approval").is_none() {
            return;
        }
        let ticket = self.approval_ticket.get().wrapping_add(1);
        self.approval_ticket.set(ticket);
        self.grant_enabled(false);
        self.hidden("approval", true);
        let feed = self.clone();
        spawn_local(async move {
            let url = format!("/v1/runs/{}/approval", feed.run);
            let result = feed.get(&url).await;
            let current = || {
                feed.approval_ticket.get() == ticket && *feed.state.borrow() == "awaiting_approval"
            };
            if !current() {
                return;
            }
            let data = match result {
                Ok(v) => v,
                Err(e) => {
                    feed.text("live-status", &e);
                    return;
                }
            };
            let pending = &data["pending"];
            let (Some(seal), Some(id), Some(seq)) = (
                pending["seal"].as_str(),
                pending["approval_id"].as_str(),
                pending["expected_seq"].as_str(),
            ) else {
                return;
            };
            feed.input("approval-id", id);
            feed.input("approval-seal", seal);
            feed.input("approval-seq", seq);
            feed.text("approval-digest", seal);
            let details = serde_json::json!({"effect":pending["effect"],"input":pending["input"],"limits":pending["limits"]});
            if let Ok(text) = serde_json::to_string_pretty(&details) {
                feed.text("approval-description", &text);
            }
            let write = pending["effect"]["operation"] == "workspace.write";
            feed.text(
                "approval-heading",
                if write {
                    text("Apply this change?", "Appliquer cette modification ?")
                } else {
                    text("Allow this operation?", "Autoriser cette opération ?")
                },
            );
            feed.hidden("write-preview", !write);
            feed.hidden("approval", false);
            if !write {
                feed.grant_enabled(true);
                return;
            }
            feed.text(
                "write-path",
                pending["input"]["path"].as_str().unwrap_or(""),
            );
            feed.text("write-diff", "");
            feed.text(
                "write-notice",
                text("Checking the file…", "Vérification du fichier…"),
            );
            let result = feed
                .get(&format!("/runs/{}/review-diff/{seal}", feed.run))
                .await;
            if !current() {
                return;
            }
            let preview = match result {
                Ok(p) if p["seal"].as_str() == Some(seal) => p,
                _ => {
                    feed.text(
                        "write-notice",
                        text(
                            "Preview unavailable. Reload the proposal.",
                            "Aperçu indisponible. Actualisez la proposition.",
                        ),
                    );
                    return;
                }
            };
            feed.text("write-notice", preview["notice"].as_str().unwrap_or(""));
            if let Some(el) = feed.element("write-diff")
                && let Some(lines) = preview["lines"].as_array()
            {
                for row in lines {
                    if let Ok(span) = feed.document.create_element("span") {
                        span.set_class_name(match row["class"].as_str() {
                            Some("minus") => "minus",
                            Some("plus") => "plus",
                            _ => "context",
                        });
                        span.set_text_content(row["text"].as_str());
                        let _ = el.append_child(&span);
                    }
                }
            }
            feed.grant_enabled(preview["stale"] == false);
        });
    }

    fn activity(self: &Rc<Self>) {
        if self.element("live-timeline").is_none() {
            return;
        }
        self.activity_dirty.set(true);
        if self.activity_busy.replace(true) {
            return;
        }
        let feed = self.clone();
        spawn_local(async move {
            while feed.activity_dirty.replace(false) {
                if let Ok(snapshot) = feed
                    .get(&format!("/runs/{}/recent-activity", feed.run))
                    .await
                {
                    let _ = feed.render_activity(&snapshot);
                }
            }
            feed.activity_busy.set(false);
        });
    }
    fn render_activity(&self, snapshot: &Value) -> std::result::Result<(), JsValue> {
        if let Some(pill) = self.element("execution-state") {
            pill.set_text_content(snapshot["label"].as_str());
            pill.set_attribute("data-state", snapshot["state"].as_str().unwrap_or(""))?;
        }
        self.render_verification(snapshot)?;
        let Some(list) = self.element("live-timeline") else {
            return Ok(());
        };
        for row in snapshot["items"].as_array().into_iter().flatten() {
            let Some(seq) = row["seq"].as_u64() else {
                continue;
            };
            let id = format!("activity-{seq}");
            if self.element(&id).is_some() {
                continue;
            }
            let create = |tag: &str| self.document.create_element(tag);
            let item = create("li")?;
            item.set_id(&id);
            let detail = create("details")?;
            let summary = create("summary")?;
            let dot = create("span")?;
            dot.set_attribute("aria-hidden", "true")?;
            let tone = row["tone"].as_str().unwrap_or("");
            dot.set_class_name(match tone {
                "done" => "dot done",
                "wait" => "dot wait",
                _ => "dot",
            });
            let mark = create("i")?;
            if tone == "done" {
                mark.set_text_content(Some("✓"));
            }
            dot.append_child(&mark)?;
            summary.append_child(&dot)?;
            let label = create("span")?;
            label.set_text_content(row["label"].as_str());
            summary.append_child(&label)?;
            detail.append_child(&summary)?;
            let timing = create("p")?;
            timing.set_text_content(Some(&format!(
                "{} · #{seq}",
                row["at"].as_str().unwrap_or("")
            )));
            detail.append_child(&timing)?;
            let why = create("code")?;
            why.set_text_content(row["reason"].as_str());
            detail.append_child(&why)?;
            item.append_child(&detail)?;
            list.append_child(&item)?;
        }
        while list.child_element_count() > 12 {
            if let Some(first) = list.first_element_child() {
                first.remove();
            } else {
                break;
            }
        }
        Ok(())
    }
    fn render_verification(&self, snapshot: &Value) -> std::result::Result<(), JsValue> {
        let Some(review) = self.element("verification-review") else {
            return Ok(());
        };
        let check = &snapshot["verification"];
        if let (Some(checkpoint), Some(seq)) =
            (check["checkpoint"].as_str(), check["sequence"].as_str())
        {
            if review.get_attribute("data-checkpoint").as_deref() != Some(checkpoint)
                || review.get_attribute("data-seq").as_deref() != Some(seq)
            {
                let link = self.document.create_element("a")?;
                link.set_attribute(
                    "href",
                    &format!(
                        "/sessions/{}?run={}#verification-review",
                        self.session, self.run
                    ),
                )?;
                link.set_text_content(Some(if check["correction"] == true {
                    text("Review the correction", "Examiner la correction")
                } else {
                    text("Run tests", "Lancer les tests")
                }));
                review.set_text_content(None);
                review.append_child(&link)?;
                review.set_attribute("data-checkpoint", checkpoint)?;
                review.set_attribute("data-seq", seq)?;
            }
        } else {
            review.set_text_content(None);
            review.remove_attribute("data-checkpoint")?;
            review.remove_attribute("data-seq")?;
        }
        if let (Some(panel), Some(summary)) = (
            self.element("verification-result"),
            snapshot["report"].as_str(),
        ) && panel.get_attribute("data-report").as_deref() != Some(summary)
        {
            let paragraph = self.document.create_element("p")?;
            paragraph.set_text_content(Some(summary));
            let proof = self.document.create_element("a")?;
            proof.set_attribute("href", &format!("/runs/{}/verification/evidence", self.run))?;
            proof.set_text_content(Some(text("View evidence", "Consulter les preuves")));
            panel.set_text_content(None);
            panel.append_child(&paragraph)?;
            panel.append_child(&proof)?;
            panel.set_attribute("data-report", summary)?;
        }
        Ok(())
    }
    fn append_event(&self, event: &Event) -> Result<()> {
        let Some(list) = self.element("live-events") else {
            return Ok(());
        };
        if list
            .get_attribute("data-kind")
            .is_some_and(|kind| !kind.is_empty() && kind != event.kind)
        {
            return Ok(());
        }
        if list.child_element_count() >= 40
            && let Some(first) = list.first_element_child()
        {
            first.remove();
        }
        let details = self.document.create_element("details").map_err(|_| {
            text(
                "Could not display the event.",
                "Affichage de l’événement impossible.",
            )
        })?;
        details.set_class_name("event");
        let summary = self.document.create_element("summary").map_err(|_| {
            text(
                "Could not display the event.",
                "Affichage de l’événement impossible.",
            )
        })?;
        summary.set_text_content(Some(&format!(
            "#{} {} {}",
            event.seq.get(),
            event.kind,
            event.at
        )));
        let pre = self.document.create_element("pre").map_err(|_| {
            text(
                "Could not display the event.",
                "Affichage de l’événement impossible.",
            )
        })?;
        pre.set_text_content(Some(&serde_json::to_string_pretty(&event.data).map_err(
            |_| text("Invalid event content.", "Contenu de l’événement invalide."),
        )?));
        details.append_child(&summary).map_err(|_| {
            text(
                "Could not display the event.",
                "Affichage de l’événement impossible.",
            )
        })?;
        details.append_child(&pre).map_err(|_| {
            text(
                "Could not display the event.",
                "Affichage de l’événement impossible.",
            )
        })?;
        list.append_child(&details).map_err(|_| {
            text(
                "Could not display the event.",
                "Affichage de l’événement impossible.",
            )
        })?;
        Ok(())
    }
    fn event(self: &Rc<Self>, frame: MessageEvent) -> Result<()> {
        let raw = frame.data().as_string().ok_or(text(
            "Invalid event data.",
            "Données de l’événement invalides.",
        ))?;
        if frame.type_() == "message.preview" {
            let preview: Preview = serde_json::from_str(&raw)
                .map_err(|_| text("Invalid preview.", "Aperçu invalide."))?;
            if !self.closed.get()
                && !self.final_seen.get()
                && preview.generation.get() == self.generation.get()
                && preview.message_id.starts_with("msg_")
            {
                self.text("live-answer", &preview.text);
                self.text(
                    "live-status",
                    if preview.truncated {
                        text(
                            "Display limit reached. Waiting for the complete response.",
                            "Limite d’affichage atteinte. En attente de la réponse complète.",
                        )
                    } else {
                        text("Response in progress…", "Réponse en cours…")
                    },
                );
            }
            return Ok(());
        }
        let event: Event = serde_json::from_str(&raw)
            .map_err(|_| text("Invalid journal event.", "Événement du journal invalide."))?;
        let seq = event.seq.get();
        if event.run_id.as_str() != self.run
            || event.kind != frame.type_()
            || frame.last_event_id() != seq.to_string()
        {
            return Err(text(
                "The journal identifier changed. Reload the page.",
                "L’identifiant du journal a changé. Actualisez la page.",
            )
            .into());
        }
        if seq <= self.cursor.get() {
            return Ok(());
        }
        if self.cursor.get().checked_add(1) != Some(seq) {
            return Err(text(
                "The journal is missing an event. Reload the page.",
                "Un événement manque dans le journal. Actualisez la page.",
            )
            .into());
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
        if event.kind != "message.finalized" {
            self.activity();
        }
        if event.kind == "message.finalized" {
            if event.data.get("role").and_then(Value::as_str) == Some("assistant") {
                self.final_seen.set(true);
            }
            self.transcript();
        }
        if event.kind == "approval.decision" {
            self.approval_ticket
                .set(self.approval_ticket.get().wrapping_add(1));
            self.hidden("approval", true);
        }
        if event.kind == "run.transition" {
            let state = event.data.get("to").and_then(Value::as_str).ok_or(text(
                "Invalid run transition.",
                "Transition d’exécution invalide.",
            ))?;
            self.state.replace(state.into());
            for id in ["summary-state", "live-state"] {
                if let Some(el) = self.element(id) {
                    el.set_text_content(Some(current().run_state(state)));
                    let _ = el.set_attribute("data-state", state);
                }
            }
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
                self.text(
                    "live-status",
                    text("Run state saved.", "État de l’exécution enregistré."),
                );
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
    let attr = |name: &str| {
        root.get_attribute(name).ok_or(text(
            "Stream attributes are missing.",
            "Attributs du flux manquants.",
        ))
    };
    let run = attr("data-run")?;
    let session = attr("data-session")?;
    let cursor = attr("data-seq")?.parse().map_err(|_| {
        text(
            "Invalid journal position.",
            "Position invalide dans le journal.",
        )
    })?;
    // EventSource automatically sends Last-Event-ID on reconnect. Only durable frames carry one.
    let source =
        EventSource::new(&format!("/v1/runs/{run}/events?after={cursor}")).map_err(|_| {
            text(
                "Could not open the journal.",
                "Ouverture du journal impossible.",
            )
        })?;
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
                .map_err(|_| text("Invalid generation.", "Génération invalide."))?,
        ),
        state: RefCell::new(attr("data-state")?),
        closed: Cell::new(false),
        final_seen: Cell::new(false),
        snapshot_ticket: Cell::new(0),
        activity_busy: Cell::new(false),
        activity_dirty: Cell::new(false),
        approval_ticket: Cell::new(0),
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
            .map_err(|_| {
                text(
                    "Journal updates are unavailable.",
                    "Suivi du journal indisponible.",
                )
            })?;
    }
    on_event.forget();
    let f = feed.clone();
    let on_open = Closure::<dyn FnMut()>::new(move || {
        f.text(
            "live-status",
            text(
                "Connected to the run journal.",
                "Connecté au journal d’exécution.",
            ),
        )
    });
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
                text(
                    "Stream closed. Reload to check the session and run state.",
                    "Flux fermé. Actualisez pour vérifier l’état de la session et de l’exécution.",
                ),
            );
        } else {
            f.text(
                "live-status",
                &format!(
                    "{} {}.",
                    text(
                        "Connection interrupted. Resuming after event",
                        "Connexion interrompue. Reprise après l’événement"
                    ),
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
