//! Progressive keyboard navigation over the server-rendered atelier.
mod draft;

use std::{cell::RefCell, rc::Rc};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use web_sys::{
    Document, Element, Event, EventTarget, HtmlDialogElement, HtmlElement, HtmlInputElement,
    KeyboardEvent, Node,
};

type Result<T> = std::result::Result<T, JsValue>;
fn query<T: JsCast>(root: &Element, selector: &str) -> Option<T> {
    root.query_selector(selector)
        .ok()
        .flatten()?
        .dyn_into()
        .ok()
}
fn elements(root: &Element, selector: &str) -> Vec<Element> {
    let Ok(nodes) = root.query_selector_all(selector) else {
        return Vec::new();
    };
    (0..nodes.length())
        .filter_map(|i| nodes.item(i)?.dyn_into().ok())
        .collect()
}
fn bind(target: &EventTarget, name: &str, handler: impl FnMut(Event) + 'static) -> Result<()> {
    let listener = Closure::<dyn FnMut(Event)>::new(handler);
    target.add_event_listener_with_callback(name, listener.as_ref().unchecked_ref())?;
    listener.forget();
    Ok(())
}
fn make<T: JsCast>(doc: &Document, tag: &str) -> Result<T> {
    Ok(doc.create_element(tag)?.dyn_into()?)
}
fn focus(el: &Element) {
    if let Some(el) = el.dyn_ref::<HtmlElement>() {
        let _ = el.focus();
    }
}

struct Drawer {
    panel: Element,
    parent: Node,
    next: Option<Node>,
}
struct Atelier {
    document: Document,
    shell: Element,
    dialog: HtmlDialogElement,
    palette: HtmlElement,
    search: HtmlInputElement,
    list: Element,
    empty: HtmlElement,
    original: RefCell<Option<Element>>,
    moved: RefCell<Option<Drawer>>,
    french: bool,
}
impl Atelier {
    fn build(document: &Document, shell: Element) -> Result<Self> {
        let french = document
            .document_element()
            .and_then(|e| e.get_attribute("lang"))
            .is_some_and(|v| v.to_lowercase().starts_with("fr"));
        let dialog: HtmlDialogElement = make(document, "dialog")?;
        dialog.set_id("atelier-dialog");
        let header: Element = make(document, "div")?;
        header.set_class_name("dlghead");
        dialog.append_child(&header)?;
        let title: Element = make(document, "h2")?;
        title.set_id("atelier-dialog-title");
        dialog.set_attribute("aria-labelledby", &title.id())?;
        header.append_child(&title)?;
        let close: HtmlElement = make(document, "button")?;
        close.set_class_name("atelier-dialog-close");
        close.set_attribute("type", "button")?;
        close.set_attribute("data-atelier-close", "")?;
        close.set_text_content(Some(if french { "Fermer" } else { "Close" }));
        header.append_child(&close)?;
        let palette: HtmlElement = make(document, "div")?;
        palette.set_id("atelier-commands");
        palette.set_class_name("dlgbody");
        let search: HtmlInputElement = make(document, "input")?;
        search.set_id("atelier-command-filter");
        search.set_type("search");
        search.set_class_name("filter");
        let search_name = if french {
            "Rechercher une commande ou une session"
        } else {
            "Search commands and sessions"
        };
        search.set_attribute("aria-label", search_name)?;
        search.set_attribute("aria-controls", "atelier-command-list")?;
        search.set_placeholder(search_name);
        palette.append_child(&search)?;
        let list: Element = make(document, "ul")?;
        list.set_id("atelier-command-list");
        palette.append_child(&list)?;
        let empty: HtmlElement = make(document, "p")?;
        empty.set_attribute("role", "status")?;
        empty.set_text_content(Some(if french {
            "Aucun résultat"
        } else {
            "No results"
        }));
        palette.append_child(&empty)?;
        dialog.append_child(&palette)?;
        shell.append_child(&dialog)?;
        Ok(Self {
            document: document.clone(),
            shell,
            dialog,
            palette,
            search,
            list,
            empty,
            original: RefCell::new(None),
            moved: RefCell::new(None),
            french,
        })
    }
    fn restore_panel(&self) {
        if let Some(old) = self.moved.borrow_mut().take() {
            let sibling = old.next.filter(|n| {
                n.parent_node()
                    .is_some_and(|p| p.is_same_node(Some(&old.parent)))
            });
            let _ = old.parent.insert_before(&old.panel, sibling.as_ref());
        }
        for trigger in elements(&self.shell, "[data-atelier-open]") {
            let _ = trigger.set_attribute("aria-expanded", "false");
        }
    }
    fn open(&self, section: &str, trigger: Option<Element>) -> Result<()> {
        if !matches!(section, "commands" | "navigation" | "execution") {
            return Ok(());
        }
        let panel = if section == "commands" {
            None
        } else {
            let Some(panel) =
                query::<Element>(&self.shell, &format!("[data-atelier-panel='{section}']"))
            else {
                return Ok(());
            };
            Some(panel)
        };
        if !self.dialog.open() {
            self.original
                .replace(trigger.clone().or_else(|| self.document.active_element()));
        }
        self.restore_panel();
        let commands = panel.is_none();
        self.palette.set_hidden(!commands);
        let title = if let Some(panel) = panel {
            let title = panel.get_attribute("aria-label").unwrap_or_else(|| {
                if section == "navigation" {
                    "Navigation".into()
                } else if self.french {
                    "Exécution".into()
                } else {
                    "Execution".into()
                }
            });
            let parent = panel.parent_node().ok_or(JsValue::NULL)?;
            let next = panel.next_sibling();
            self.dialog.append_child(&panel)?;
            self.moved.replace(Some(Drawer {
                panel,
                parent,
                next,
            }));
            self.dialog.set_class_name("atelier-drawer");
            title
        } else {
            self.dialog.set_class_name("atelier-palette");
            self.populate()?;
            self.search.set_value("");
            self.filter();
            if self.french {
                "Commandes et sessions".into()
            } else {
                "Commands and sessions".into()
            }
        };
        if let Some(heading) = self.document.get_element_by_id("atelier-dialog-title") {
            heading.set_text_content(Some(&title));
        }
        if !self.dialog.open() {
            self.dialog.show_modal()?;
        }
        for el in elements(&self.shell, &format!("[data-atelier-open='{section}']")) {
            el.set_attribute("aria-expanded", "true")?;
        }
        if commands {
            self.search.focus()?;
        } else if let Some(close) = query::<HtmlElement>(&self.dialog, "[data-atelier-close]") {
            close.focus()?;
        }
        Ok(())
    }
    fn populate(&self) -> Result<()> {
        self.list.set_text_content(None);
        let mut seen = std::collections::BTreeSet::new();
        for source in elements(&self.shell, "a[data-atelier-command]") {
            let Some(href) = source.get_attribute("href") else {
                continue;
            };
            // The palette mirrors same-site paths already rendered by the authenticated server.
            if !href.starts_with('/')
                || href.starts_with("//")
                || href.contains('\\')
                || !seen.insert(href.clone())
            {
                continue;
            }
            let label = source
                .get_attribute("data-atelier-command")
                .filter(|s| !s.trim().is_empty())
                .or_else(|| source.text_content())
                .unwrap_or_default();
            let item: HtmlElement = make(&self.document, "li")?;
            let link: Element = make(&self.document, "a")?;
            link.set_attribute("href", &href)?;
            link.set_text_content(Some(label.trim()));
            item.append_child(&link)?;
            self.list.append_child(&item)?;
        }
        Ok(())
    }
    fn filter(&self) {
        let text = self.search.value().trim().to_lowercase();
        let mut found = false;
        for entry in elements(&self.list, "li") {
            let visible = entry
                .text_content()
                .is_some_and(|s| s.to_lowercase().contains(&text));
            if let Some(item) = entry.dyn_ref::<HtmlElement>() {
                item.set_hidden(!visible);
            }
            found |= visible;
        }
        self.empty.set_hidden(found);
    }
    fn key(&self, event: Event) {
        let Some(k) = event.dyn_ref::<KeyboardEvent>() else {
            return;
        };
        if k.default_prevented() || k.is_composing() || k.key_code() == 229 {
            return;
        }
        if k.key().eq_ignore_ascii_case("k")
            && (k.meta_key() || k.ctrl_key())
            && !k.alt_key()
            && !k.shift_key()
        {
            k.prevent_default();
            if k.repeat() {
                return;
            }
            if self.dialog.open() && !self.palette.hidden() {
                self.dialog.close();
            } else {
                let _ = self.open("commands", None);
            }
            return;
        }
        if !self.dialog.open() {
            return;
        }
        if k.key() == "Escape" {
            k.prevent_default();
            self.dialog.close();
            return;
        }
        if self.palette.hidden() {
            return;
        }
        let links = elements(&self.list, "li:not([hidden]) a");
        if links.is_empty() {
            return;
        }
        let active = self.document.active_element();
        let search = active
            .as_ref()
            .is_some_and(|el| el.is_same_node(Some(&self.search)));
        let selected = links
            .iter()
            .position(|link| link.is_same_node(active.as_deref()));
        match k.key().as_str() {
            "Enter" if search => {
                k.prevent_default();
                if let Some(link) = links[0].dyn_ref::<HtmlElement>() {
                    link.click();
                }
            }
            "ArrowDown" | "ArrowUp" if search || selected.is_some() => {
                k.prevent_default();
                let n = links.len();
                let i = if k.key() == "ArrowDown" {
                    selected.map_or(0, |i| (i + 1) % n)
                } else {
                    selected.map_or(n - 1, |i| (i + n - 1) % n)
                };
                focus(&links[i]);
            }
            _ => (),
        }
    }
}

fn install(document: &Document, shell: Element) -> Result<()> {
    draft::start(document, &shell)?;
    let ui = Rc::new(Atelier::build(document, shell)?);
    let clicked = ui.clone();
    bind(document, "click", move |event| {
        let Some(el) = event.target().and_then(|v| v.dyn_into::<Element>().ok()) else {
            return;
        };
        if let Ok(Some(trigger)) = el.closest("[data-atelier-open]")
            && let Some(section) = trigger.get_attribute("data-atelier-open")
            && clicked.shell.contains(Some(&trigger))
            && clicked.open(&section, Some(trigger)).is_ok()
            && clicked.dialog.open()
        {
            event.prevent_default();
        } else if clicked.dialog.open()
            && (el.is_same_node(Some(&clicked.dialog))
                || el.closest("[data-atelier-close]").ok().flatten().is_some())
        {
            clicked.dialog.close();
        }
    })?;
    let closed = ui.clone();
    bind(&ui.dialog, "close", move |_| {
        if !closed.dialog.open() {
            closed.restore_panel();
            if let Some(el) = closed.original.borrow_mut().take() {
                focus(&el);
            }
        }
    })?;
    let keys = ui.clone();
    bind(document, "keydown", move |event| keys.key(event))?;
    let filtered = ui.clone();
    bind(&ui.search, "input", move |_| filtered.filter())?;
    for button in elements(&ui.shell, "[data-atelier-open]") {
        if button.get_attribute("data-atelier-open").as_deref() == Some("commands") {
            button.remove_attribute("hidden")?;
        }
        button.set_attribute("aria-haspopup", "dialog")?;
        button.set_attribute("aria-controls", "atelier-dialog")?;
        button.set_attribute("aria-expanded", "false")?;
    }
    ui.shell.set_attribute("data-atelier-ready", "")?;
    Ok(())
}
pub(super) fn start(document: &Document, shell: Element) {
    let _ = install(document, shell);
}
