//! Use the document language negotiated by the server for all progressive enhancements.
use std::cell::Cell;
use tenon_i18n::Locale;

thread_local! { static LOCALE: Cell<Locale> = const { Cell::new(Locale::En) }; }

pub(crate) fn current() -> Locale {
    LOCALE.with(Cell::get)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn initialize(document: &web_sys::Document) {
    let lang = document
        .document_element()
        .and_then(|el| el.get_attribute("lang"))
        .unwrap_or_default();
    LOCALE.set(Locale::from_tag(&lang));
}

pub(crate) fn text(en: &'static str, fr: &'static str) -> &'static str {
    current().text(en, fr)
}

pub(crate) fn invalid_workflow(error: tenon_kernel::workflow::InvalidWorkflow) -> String {
    current().workflow_error(&error)
}

pub(crate) fn json_error(e: serde_json::Error) -> String {
    if current() == Locale::En {
        return e.to_string();
    }
    if e.line() == 0 {
        return "La structure ou les valeurs du document JSON sont invalides.".into();
    }
    format!(
        "Document JSON invalide à la ligne {}, colonne {}.",
        e.line(),
        e.column()
    )
}
