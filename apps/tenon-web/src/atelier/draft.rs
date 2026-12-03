use super::{bind, query};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::rc::Rc;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{
    Document, Element, HtmlFormElement, HtmlInputElement, HtmlTextAreaElement, KeyboardEvent,
    Storage,
};

const PREFIX: &str = "tenon.atelier.draft.v1.";
#[derive(Serialize, Deserialize)]
struct Draft {
    text: String,
    submitted_key: Option<String>,
}

fn save(storage: &Storage, key: &str, text: String, submitted_key: Option<String>) {
    if text.is_empty() {
        let _ = storage.remove_item(key);
    } else if let Ok(value) = serde_json::to_string(&Draft {
        text,
        submitted_key,
    }) {
        let _ = storage.set_item(key, &value);
    }
}

fn bind_storage(
    shell: &Element,
    form: &HtmlFormElement,
    input: &HtmlTextAreaElement,
    storage: Storage,
    key: String,
) -> Result<(), JsValue> {
    if let Ok(Some(raw)) = storage.get_item(&key)
        && let Ok(saved) = serde_json::from_str::<Draft>(&raw)
    {
        let receipt = form
            .get_attribute("data-atelier-sent")
            .or_else(|| shell.get_attribute("data-atelier-sent"));
        if receipt.is_some() && receipt == saved.submitted_key {
            let _ = storage.remove_item(&key);
        } else if input.value().is_empty() {
            input.set_value(&saved.text);
        }
    }
    let (typed, cache, slot) = (input.clone(), storage.clone(), key.clone());
    bind(input, "input", move |_| {
        save(&cache, &slot, typed.value(), None)
    })?;
    let message = input.clone();
    let field = query::<HtmlInputElement>(form, "input[name=key]");
    bind(form, "submit", move |event| {
        if !event.default_prevented() {
            save(
                &storage,
                &key,
                message.value(),
                field.as_ref().map(HtmlInputElement::value),
            );
        }
    })
}

pub(super) fn start(document: &Document, shell: &Element) -> Result<(), JsValue> {
    let storage = web_sys::window().and_then(|w| w.session_storage().ok().flatten());
    if let Some(cache) = storage.clone() {
        bind(document, "submit", move |event| {
            if event
                .target()
                .and_then(|target| target.dyn_into::<HtmlFormElement>().ok())
                .is_some_and(|f| f.get_attribute("action").as_deref() == Some("/logout"))
            {
                let length = cache.length().unwrap_or_default();
                for i in (0..length).rev() {
                    if let Ok(Some(slot)) = cache.key(i)
                        && slot.starts_with(PREFIX)
                    {
                        let _ = cache.remove_item(&slot);
                    }
                }
            }
        })?;
    }
    let Some(form) = query::<HtmlFormElement>(shell, "form[data-atelier-session]") else {
        return Ok(());
    };
    let Some(input) =
        query::<HtmlTextAreaElement>(&form, "textarea[name=input],textarea[name=message]")
    else {
        return Ok(());
    };
    let composing = Rc::new(Cell::new(false));
    let started = composing.clone();
    bind(&input, "compositionstart", move |_| started.set(true))?;
    let finished = composing.clone();
    let last_end = Rc::new(Cell::new(f64::NEG_INFINITY));
    let timestamp = last_end.clone();
    bind(&input, "compositionend", move |event| {
        finished.set(false);
        timestamp.set(event.time_stamp());
    })?;
    let submit = form.clone();
    bind(&input, "keydown", move |event| {
        let Some(key) = event.dyn_ref::<KeyboardEvent>() else {
            return;
        };
        if key.key() != "Enter"
            || key.shift_key()
            || key.ctrl_key()
            || key.alt_key()
            || key.meta_key()
            || key.default_prevented()
            || key.is_composing()
            || key.key_code() == 229
            || composing.get()
            || (0.0..32.0).contains(&(key.time_stamp() - last_end.get()))
        {
            return;
        }
        key.prevent_default();
        if !key.repeat() {
            let _ = submit.request_submit();
        }
    })?;
    if let (Some(cache), Some(id)) = (storage, form.get_attribute("data-atelier-session"))
        && id.parse::<tenon_core::SessionId>().is_ok()
    {
        bind_storage(shell, &form, &input, cache, format!("{PREFIX}{id}"))?;
    }
    Ok(())
}
