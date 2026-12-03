use super::{Edit, Layout, Position, coordinate, edited, parse, position};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};
use tenon_protocol::workflow::{Condition, NodeKind, Workflow};
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{
    Document, Element, Event, HtmlInputElement, HtmlSelectElement, HtmlTextAreaElement,
    PointerEvent, RequestCredentials, RequestInit, RequestMode, Response, SvgGraphicsElement,
    Window,
};

type Result<T> = std::result::Result<T, String>;
fn js_error(error: JsValue) -> String {
    error.as_string().unwrap_or_else(|| {
        "The browser could not complete the request. Reload to verify the saved revision.".into()
    })
}
struct Published {
    layout: Layout,
    etag: String,
}
struct Drag {
    node: String,
    x: i32,
    y: i32,
    start: Position,
    scale: f32,
}
struct Graph {
    window: Window,
    document: Document,
    root: Element,
    published: RefCell<Option<Published>>,
    drag: RefCell<Option<Drag>>,
    busy: Cell<bool>,
}
impl Graph {
    fn get<T: JsCast>(&self, id: &str) -> Result<T> {
        self.document
            .get_element_by_id(id)
            .and_then(|e| e.dyn_into().ok())
            .ok_or_else(|| format!("Missing editor control {id}."))
    }
    fn info(&self, message: &str) {
        if let Some(element) = self.document.get_element_by_id("graph-status") {
            element.set_text_content(Some(message));
        }
    }
    fn input(&self, id: &str) -> Result<String> {
        Ok(self.get::<HtmlInputElement>(id)?.value())
    }
    fn selected(&self, id: &str) -> Result<String> {
        Ok(self.get::<HtmlSelectElement>(id)?.value())
    }
    fn source(&self) -> Result<HtmlTextAreaElement> {
        self.get("definition")
    }
    fn attr(&self, name: &str) -> Result<String> {
        self.root
            .get_attribute(name)
            .ok_or_else(|| format!("Missing graph attribute {name}."))
    }
    fn svg(&self, tag: &str, attrs: &[(&str, &str)]) -> Result<Element> {
        let el = self
            .document
            .create_element_ns(Some("http://www.w3.org/2000/svg"), tag)
            .map_err(js_error)?;
        for (name, value) in attrs {
            el.set_attribute(name, value).map_err(js_error)?;
        }
        Ok(el)
    }
    fn point(&self, id: &str, index: usize) -> Position {
        let saved = self.published.borrow();
        if let Some(saved) = saved.as_ref() {
            return position(&saved.layout, id, index);
        }
        Position {
            x: 30 + (index % 3) as i32 * 220,
            y: 30 + (index / 3) as i32 * 110,
        }
    }
    fn draw(&self, wf: &Workflow, selected: &str) -> Result<()> {
        let svg: Element = self.get("graph-canvas")?;
        svg.set_text_content(None);
        let marker = self.svg(
            "marker",
            &[
                ("id", "arrow"),
                ("viewBox", "0 0 10 10"),
                ("refX", "9"),
                ("refY", "5"),
                ("markerWidth", "7"),
                ("markerHeight", "7"),
                ("orient", "auto-start-reverse"),
            ],
        )?;
        marker
            .append_child(self.svg("path", &[("d", "M0 0 L10 5 L0 10 Z")])?.as_ref())
            .map_err(js_error)?;
        svg.append_child(&marker).map_err(js_error)?;
        let positions: BTreeMap<_, _> = wf
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.as_str(), self.point(&n.id, i)))
            .collect();
        let min_x = positions.values().map(|p| p.x).min().unwrap_or(0) - 20;
        let min_y = positions.values().map(|p| p.y).min().unwrap_or(0) - 20;
        let max_x = positions.values().map(|p| p.x + 175).max().unwrap_or(220) + 20;
        let max_y = positions.values().map(|p| p.y + 62).max().unwrap_or(100) + 20;
        svg.set_attribute(
            "viewBox",
            &format!("{min_x} {min_y} {} {}", max_x - min_x, max_y - min_y),
        )
        .map_err(js_error)?;
        for edge in &wf.edges {
            let (Some(a), Some(b)) = (
                positions.get(edge.from.as_str()),
                positions.get(edge.to.as_str()),
            ) else {
                continue;
            };
            // Intersect the center-to-center segment with each node's boundary.
            let dx = f64::from(b.x - a.x);
            let dy = f64::from(b.y - a.y);
            let scale = 1.0 / (dx.abs() / 88.0).max(dy.abs() / 32.0).max(1.0);
            let line = self.svg(
                "line",
                &[
                    ("x1", &(f64::from(a.x + 87) + dx * scale).to_string()),
                    ("y1", &(f64::from(a.y + 31) + dy * scale).to_string()),
                    ("x2", &(f64::from(b.x + 87) - dx * scale).to_string()),
                    ("y2", &(f64::from(b.y + 31) - dy * scale).to_string()),
                    ("marker-end", "url(#arrow)"),
                ],
            )?;
            let title = self.svg("title", &[])?;
            title.set_text_content(Some(&format!(
                "{} → {} on {:?}",
                edge.from, edge.to, edge.on
            )));
            line.append_child(&title).map_err(js_error)?;
            svg.append_child(&line).map_err(js_error)?;
        }
        for node in &wf.nodes {
            let p = positions[node.id.as_str()];
            let group = self.svg(
                "g",
                &[
                    ("data-node", &node.id),
                    ("class", if node.id == selected { "selected" } else { "" }),
                    ("transform", &format!("translate({} {})", p.x, p.y)),
                ],
            )?;
            let rect = self.svg("rect", &[("width", "175"), ("height", "62"), ("rx", "6")])?;
            group.append_child(&rect).map_err(js_error)?;
            let name = self.svg("text", &[("x", "10"), ("y", "25")])?;
            let short = if node.id.len() > 17 {
                format!("{}…", &node.id[..17])
            } else {
                node.id.clone()
            };
            name.set_text_content(Some(&short));
            group.append_child(&name).map_err(js_error)?;
            let kind = self.svg("text", &[("x", "10"), ("y", "47"), ("class", "kind")])?;
            kind.set_text_content(Some(&format!("{:?}", node.kind)));
            group.append_child(&kind).map_err(js_error)?;
            let title = self.svg("title", &[])?;
            title.set_text_content(Some(&format!("{}: {}", node.id, node.target)));
            group.append_child(&title).map_err(js_error)?;
            svg.append_child(&group).map_err(js_error)?;
        }
        Ok(())
    }
    fn render(&self, preferred: Option<&str>) -> Result<()> {
        let wf = parse(&self.source()?.value())?;
        tenon_kernel::workflow::order(&wf).map_err(|e| e.to_string())?;
        for id in ["graph-selected", "graph-from", "graph-to"] {
            let select: HtmlSelectElement = self.get(id)?;
            let old = select.value();
            select.set_text_content(None);
            for node in &wf.nodes {
                let option = self.document.create_element("option").map_err(js_error)?;
                option.set_attribute("value", &node.id).map_err(js_error)?;
                option.set_text_content(Some(&node.id));
                select.append_child(&option).map_err(js_error)?;
            }
            let requested = if id == "graph-selected" {
                preferred.unwrap_or(&old)
            } else {
                &old
            };
            if wf.nodes.iter().any(|n| n.id == requested) {
                select.set_value(requested);
            }
        }
        let id = self.selected("graph-selected")?;
        if let Some(i) = wf.nodes.iter().position(|n| n.id == id) {
            let p = self.point(&id, i);
            self.get::<HtmlInputElement>("graph-x")?
                .set_value(&p.x.to_string());
            self.get::<HtmlInputElement>("graph-y")?
                .set_value(&p.y.to_string());
        }
        self.draw(&wf, &id)
    }
    async fn request(&self, options: &RequestInit) -> Result<Response> {
        options.set_credentials(RequestCredentials::SameOrigin);
        options.set_mode(RequestMode::SameOrigin);
        let url = format!("{}/layout", self.attr("data-api")?);
        let response = JsFuture::from(self.window.fetch_with_str_and_init(&url, options))
            .await
            .map_err(js_error)?
            .dyn_into::<Response>()
            .map_err(js_error)?;
        match response.status() {
            200 => Ok(response),
            409 | 412 => Err(
                "The workflow or layout changed. Reload this page before saving positions.".into(),
            ),
            401 | 403 => {
                Err("The browser session expired. Sign in again to save positions.".into())
            }
            422 => Err("Save the definition before positioning new nodes.".into()),
            code => Err(format!("Layout request failed (HTTP {code}).")),
        }
    }
    async fn snapshot(&self, response: Response) -> Result<Published> {
        let etag = response
            .headers()
            .get("ETag")
            .map_err(js_error)?
            .ok_or("The layout response lacks its revision.")?;
        let text = JsFuture::from(response.text().map_err(js_error)?)
            .await
            .map_err(js_error)?
            .as_string()
            .ok_or("Invalid layout body.")?;
        let layout: Layout = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        if layout.workflow_revision != self.attr("data-revision")? {
            return Err("The definition changed. Reload this page before saving positions.".into());
        }
        Ok(Published { layout, etag })
    }
    async fn save_position(&self) -> Result<()> {
        let id = self.selected("graph-selected")?;
        let pos = Position {
            x: coordinate(&self.input("graph-x")?)?,
            y: coordinate(&self.input("graph-y")?)?,
        };
        let (mut layout, etag) = self
            .published
            .borrow()
            .as_ref()
            .map(|p| (p.layout.clone(), p.etag.clone()))
            .ok_or("Reload the editor to obtain the current layout revision.")?;
        layout.positions.insert(id.clone(), pos);
        let options = RequestInit::new();
        options.set_method("PUT");
        let headers = web_sys::Headers::new().map_err(js_error)?;
        let mut random = [0; 16];
        self.window
            .crypto()
            .map_err(js_error)?
            .get_random_values_with_u8_array(&mut random)
            .map_err(js_error)?;
        let key = random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        for (name, value) in [
            ("Content-Type", "application/json"),
            ("If-Match", &etag),
            ("Idempotency-Key", &key),
            ("X-CSRF-Token", &self.attr("data-csrf")?),
        ] {
            headers.set(name, value).map_err(js_error)?;
        }
        options.set_headers_headers(&headers);
        options.set_body(&JsValue::from_str(
            &serde_json::to_string(&layout).map_err(|e| e.to_string())?,
        ));
        let response = self.request(&options).await?;
        *self.published.borrow_mut() = Some(self.snapshot(response).await?);
        self.render(Some(&id))?;
        self.info("Position saved.");
        Ok(())
    }
    fn edit(&self, action: &str) -> Result<()> {
        let source = self.source()?;
        let (op, selection) = match action {
            "graph-add" => {
                let id = self.input("graph-id")?;
                let kind = match self.selected("graph-kind")?.as_str() {
                    "agent" => NodeKind::Agent,
                    "tool" => NodeKind::Tool,
                    "gate" => NodeKind::Gate,
                    "verify" => NodeKind::Verify,
                    _ => return Err("Select a node kind.".into()),
                };
                (
                    Edit::Add {
                        id: id.clone(),
                        kind,
                        target: self.input("graph-target")?,
                    },
                    Some(id),
                )
            }
            "graph-delete" => (Edit::Remove(self.selected("graph-selected")?), None),
            "graph-connect" | "graph-disconnect" => {
                let from = self.selected("graph-from")?;
                let to = self.selected("graph-to")?;
                let on = match self.selected("graph-on")?.as_str() {
                    "success" => Condition::Success,
                    "failure" => Condition::Failure,
                    "always" => Condition::Always,
                    _ => return Err("Select an edge condition.".into()),
                };
                (
                    if action == "graph-connect" {
                        Edit::Connect { from, to, on }
                    } else {
                        Edit::Disconnect { from, to, on }
                    },
                    None,
                )
            }
            _ => return Ok(()),
        };
        source.set_value(&edited(&source.value(), op)?);
        self.render(selection.as_deref())?;
        self.info("Definition edited. Save the definition to publish this revision.");
        Ok(())
    }
    fn click(self: &Rc<Self>, event: Event) -> Result<()> {
        let Some(element) = event.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return Ok(());
        };
        match element.id().as_str() {
            "graph-move" => {
                if self.busy.replace(true) {
                    return Ok(());
                }
                let graph = Rc::clone(self);
                spawn_local(async move {
                    if let Err(error) = graph.save_position().await {
                        graph.info(&error);
                    }
                    graph.busy.set(false);
                });
                Ok(())
            }
            "graph-refresh" => {
                self.render(None)?;
                self.info("Graph updated from the definition JSON.");
                Ok(())
            }
            action => self.edit(action),
        }
    }
    fn pointer(&self, event: Event) -> Result<()> {
        let event: PointerEvent = event.dyn_into().map_err(|_| "Invalid pointer event.")?;
        if !event.is_primary() || event.button() != 0 {
            return Ok(());
        }
        let svg: SvgGraphicsElement = self.get("graph-canvas")?;
        if event.type_() == "pointerdown" {
            let Some(node) = event
                .target()
                .and_then(|t| t.dyn_into::<Element>().ok())
                .and_then(|e| e.closest("g[data-node]").ok().flatten())
                .and_then(|e| e.get_attribute("data-node"))
            else {
                return Ok(());
            };
            let scale = svg.get_screen_ctm().ok_or("Graph is not visible.")?.a();
            if scale <= 0.0 {
                return Ok(());
            }
            self.render(Some(&node))?;
            let start = Position {
                x: coordinate(&self.input("graph-x")?)?,
                y: coordinate(&self.input("graph-y")?)?,
            };
            svg.set_pointer_capture(event.pointer_id())
                .map_err(js_error)?;
            self.drag.replace(Some(Drag {
                node,
                x: event.client_x(),
                y: event.client_y(),
                start,
                scale,
            }));
        } else if let Some(drag) = self.drag.take() {
            let dx = f64::from(event.client_x() - drag.x) / f64::from(drag.scale);
            let dy = f64::from(event.client_y() - drag.y) / f64::from(drag.scale);
            if dx.abs() + dy.abs() > 1.0 {
                let pos = Position {
                    x: (f64::from(drag.start.x) + dx)
                        .round()
                        .clamp(-100000., 100000.) as i32,
                    y: (f64::from(drag.start.y) + dy)
                        .round()
                        .clamp(-100000., 100000.) as i32,
                };
                self.get::<HtmlInputElement>("graph-x")?
                    .set_value(&pos.x.to_string());
                self.get::<HtmlInputElement>("graph-y")?
                    .set_value(&pos.y.to_string());
                // Node ids pass the workflow identifier grammar before drawing.
                if let Some(group) = svg
                    .query_selector(&format!("g[data-node='{}']", drag.node))
                    .map_err(js_error)?
                {
                    group
                        .set_attribute("transform", &format!("translate({} {})", pos.x, pos.y))
                        .map_err(js_error)?;
                }
                self.info("Position changed. Save position to publish the layout.");
            }
        }
        Ok(())
    }
}

fn listen(
    graph: &Rc<Graph>,
    id: &str,
    event: &str,
    handler: impl Fn(&Rc<Graph>, Event) -> Result<()> + 'static,
) -> Result<()> {
    let element: Element = graph.get(id)?;
    let graph = Rc::clone(graph);
    let listener = Closure::<dyn FnMut(Event)>::new(move |event| {
        if let Err(error) = handler(&graph, event) {
            graph.info(&error);
        }
    });
    element
        .add_event_listener_with_callback(event, listener.as_ref().unchecked_ref())
        .map_err(js_error)?;
    // These four delegates live for the document lifetime. Redrawing SVG creates no handlers.
    listener.forget();
    Ok(())
}
async fn init(graph: &Rc<Graph>) -> Result<()> {
    let response = graph.request(&RequestInit::new()).await?;
    *graph.published.borrow_mut() = Some(graph.snapshot(response).await?);
    graph.render(None)?;
    listen(graph, "graph-controls", "click", Graph::click)?;
    listen(graph, "graph-selected", "change", |g, _| g.render(None))?;
    for event in ["pointerdown", "pointerup"] {
        listen(graph, "graph-canvas", event, |g, e| g.pointer(e))?;
    }
    graph
        .get::<Element>("graph-controls")?
        .remove_attribute("hidden")
        .map_err(js_error)?;
    graph.info("Select a node to inspect or move it.");
    Ok(())
}
fn link_session_selectors(document: &Document) {
    let select = |id: &str| {
        document
            .get_element_by_id(id)?
            .dyn_into::<HtmlSelectElement>()
            .ok()
    };
    let (Some(agent), Some(model)) = (select("session-profile"), select("session-model")) else {
        return;
    };
    let listen = |source: &HtmlSelectElement, listener: Closure<dyn FnMut(Event)>| {
        if source
            .add_event_listener_with_callback("change", listener.as_ref().unchecked_ref())
            .is_ok()
        {
            listener.forget();
        }
    };
    let pick = agent.clone();
    let target = model.clone();
    listen(
        &agent,
        Closure::new(move |_| {
            if let Ok(Some(option)) = pick.query_selector("option:checked")
                && let Some(value) = option.get_attribute("data-model")
            {
                target.set_value(&value);
            }
        }),
    );
    let pick = model.clone();
    listen(
        &model,
        Closure::new(move |_| {
            let value = pick.value();
            if let Ok(Some(current)) = agent.query_selector("option:checked")
                && current.get_attribute("data-model").as_deref() == Some(&value)
            {
                return;
            }
            if let Ok(Some(option)) = agent.query_selector(&format!("option[data-model='{value}']"))
                && let Some(name) = option.get_attribute("value")
            {
                agent.set_value(&name);
            }
        }),
    );
}

#[wasm_bindgen(start)]
pub fn start() {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };
    link_session_selectors(&document);
    if let Ok(Some(shell)) = document.query_selector("[data-atelier]") {
        crate::atelier::start(&document, shell);
    }
    if let Some(root) = document.get_element_by_id("live-run") {
        crate::live::start(window.clone(), document.clone(), root);
    }
    let Some(root) = document.get_element_by_id("graph") else {
        return;
    };
    let graph = Rc::new(Graph {
        window,
        document,
        root,
        published: RefCell::new(None),
        drag: RefCell::new(None),
        busy: Cell::new(false),
    });
    spawn_local(async move {
        if let Err(error) = init(&graph).await {
            graph.info(&format!("{error} The JSON editor is available below."));
        }
    });
}
