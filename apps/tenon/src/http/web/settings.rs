use super::super::{
    settings::{self, Target},
    workflows::check_name,
};
use super::{Api, ApiError, Page, Result, Session, form, html, invalid, page, random};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{Path, Request, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/settings", get(settings_page).post(save_settings))
        .route("/profiles/{group}/-/new", get(new_profile).post(create))
        .route("/profiles/{group}/{id}/edit", get(edit).post(update))
}
fn target(group: &str, id: &str) -> Result<Target> {
    check_name(id)?;
    match group {
        "agents" => Ok(Target::Agent(id.into())),
        "models" => Ok(Target::Model(id.into())),
        _ => Err(super::not_found()),
    }
}
#[derive(Template)]
#[template(path = "settings-editor.html")]
struct Editor<'a> {
    page: Page<'a>,
    action: String,
    group: String,
    new_name: bool,
    name: String,
    base: String,
    key: String,
    source: String,
    error: &'a str,
    quick: bool,
    models: Vec<String>,
    selected: String,
    instructions: String,
    quick_key: String,
}
fn render(
    api: &Api,
    session: &Session,
    editor: Form,
    group: &str,
    action: String,
    new_name: bool,
    error: Option<&ApiError>,
) -> Result<Response> {
    let title = match (group, new_name) {
        ("agents", true) => session
            .navigation
            .locale
            .text("New agent profile", "Créer un profil d’agent"),
        ("agents", false) => session
            .navigation
            .locale
            .text("Edit agent profile", "Modifier le profil d’agent"),
        ("models", true) => session
            .navigation
            .locale
            .text("New model profile", "Créer un profil de modèle"),
        ("models", false) => session
            .navigation
            .locale
            .text("Edit model profile", "Modifier le profil de modèle"),
        _ => session.navigation.locale.text("Settings", "Paramètres"),
    };
    let definition: Option<Value> = if !new_name && group != "settings" {
        serde_json::from_str(&editor.source).ok()
    } else {
        None
    };
    let quick = definition.is_some();
    let field = |key: &str| {
        definition
            .as_ref()
            .and_then(|v| v[key].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let mut response = html(&Editor {
        quick,
        selected: field("model"),
        instructions: field("instructions"),
        quick_key: random()?,
        models: api
            .config()
            .map(|c| c.config().models.keys().cloned().collect())
            .unwrap_or_default(),
        page: page(
            title,
            if group == "settings" {
                "settings"
            } else {
                "profiles"
            },
            session,
        ),
        action,
        group: group.into(),
        new_name,
        name: editor.name,
        base: editor.base,
        key: editor.key,
        source: editor.source,
        error: error.map_or("", |e| match e.0 {
            StatusCode::PRECONDITION_FAILED => session.navigation.locale.text(
                "The configuration changed after you opened this form.",
                "La configuration a changé depuis l’ouverture du formulaire.",
            ),
            StatusCode::CONFLICT => session.navigation.locale.text(
                "This key has already been used for a different change.",
                "Cette clé a déjà servi pour une autre modification.",
            ),
            StatusCode::PAYLOAD_TOO_LARGE => session.navigation.locale.text(
                "The definition exceeds the size limit.",
                "La définition dépasse la taille autorisée.",
            ),
            StatusCode::UNPROCESSABLE_ENTITY => session.navigation.locale.text(
                "Check the JSON, model references and service URLs.",
                "Vérifiez le JSON, les références de modèles et les adresses des services.",
            ),
            _ => session.navigation.locale.text(
                "Unable to save this change.",
                "Impossible d’enregistrer cette modification.",
            ),
        }),
    })?;
    if let Some(e) = error {
        *response.status_mut() = e.0;
    }
    Ok(response)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Form {
    csrf: String,
    base: String,
    key: String,
    #[serde(default)]
    name: String,
    source: String,
    instructions: Option<String>,
    profile_model: Option<String>,
}
fn initial(name: &str, base: String, body: &Value) -> Result<Form> {
    Ok(Form {
        csrf: String::new(),
        instructions: None,
        profile_model: None,
        name: name.into(),
        base,
        key: random()?,
        source: serde_json::to_string_pretty(body).map_err(|_| super::unavailable())?,
    })
}
async fn settings_page(
    State(api): State<Api>,
    Extension(s): Extension<Session>,
) -> Result<Response> {
    let v = settings::fresh(&api, Some(s.clone()), Target::Settings).await?;
    render(
        &api,
        &s,
        initial("", v.revision, &v.body)?,
        "settings",
        "/settings".into(),
        false,
        None,
    )
}
async fn new_profile(
    State(api): State<Api>,
    Extension(s): Extension<Session>,
    Path(group): Path<String>,
) -> Result<Response> {
    api.require_current(&s, &s.csrf)?;
    let default = match group.as_str() {
        "agents" => {
            let config = api.config().ok_or_else(super::unavailable)?;
            let model = config
                .config()
                .models
                .keys()
                .next()
                .cloned()
                .unwrap_or_default();
            json!({"model":model,"instructions":"","limits":{"max_turns":1,"max_tokens":8192,"wall_seconds":60}})
        }
        "models" => {
            json!({"kind":"mlx","model":"","endpoint":"http://127.0.0.1:8080/v1","tools":false})
        }
        _ => return Err(super::not_found()),
    };
    render(
        &api,
        &s,
        initial("", "*".into(), &default)?,
        &group,
        format!("/profiles/{group}/-/new"),
        true,
        None,
    )
}
async fn edit(
    State(api): State<Api>,
    Extension(s): Extension<Session>,
    Path((group, id)): Path<(String, String)>,
) -> Result<Response> {
    let v = settings::fresh(&api, Some(s.clone()), target(&group, &id)?).await?;
    render(
        &api,
        &s,
        initial(&id, v.revision, &v.body["definition"])?,
        &group,
        format!("/profiles/{group}/{id}/edit"),
        false,
        None,
    )
}
async fn save(
    api: Api,
    s: Session,
    group: String,
    id: Option<String>,
    request: Request,
) -> Result<Response> {
    let mut data: Form = form(request, 3 * (4 << 20) + 4096).await?;
    api.require_current(&s, &data.csrf)?;
    let create = id.is_none() && group != "settings";
    let name = id.as_deref().unwrap_or(&data.name);
    let (which, action, destination) = if group == "settings" {
        (Target::Settings, "/settings".into(), "/settings".into())
    } else {
        let which = target(&group, name)?;
        (
            which,
            if create {
                format!("/profiles/{group}/-/new")
            } else {
                format!("/profiles/{group}/{name}/edit")
            },
            format!("/{group}/{name}"),
        )
    };
    let expected = if create && data.base == "*" {
        None
    } else if !create
        && data.base.len() == 64
        && data
            .base
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        Some(data.base.clone())
    } else {
        return Err(invalid());
    };
    let outcome = match tenon_protocol::json::parse_strict(data.source.as_bytes()) {
        Ok(mut v) => {
            if data.instructions.is_some() || data.profile_model.is_some() {
                let fields = v.as_object_mut().ok_or_else(invalid)?;
                if create || group == "settings" {
                    return Err(invalid());
                }
                let model = data.profile_model.take().ok_or_else(invalid)?;
                match (group.as_str(), data.instructions.take()) {
                    ("agents", Some(text)) => {
                        fields.insert("instructions".into(), Value::String(text));
                    }
                    ("models", None) => {}
                    _ => return Err(invalid()),
                }
                fields.insert("model".into(), Value::String(model));
            }
            settings::save(&api, Some(s.clone()), which, expected, data.key.clone(), v).await
        }
        Err(_) => Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_json",
            "Enter a JSON object with unique property names",
        )),
    };
    match outcome {
        Ok(_) => Ok(Redirect::to(&destination).into_response()),
        Err(e) => {
            data.source.clear();
            render(&api, &s, data, &group, action, create, Some(&e))
        }
    }
}
async fn save_settings(
    State(api): State<Api>,
    Extension(s): Extension<Session>,
    req: Request,
) -> Result<Response> {
    save(api, s, "settings".into(), None, req).await
}
async fn create(
    State(api): State<Api>,
    Extension(s): Extension<Session>,
    Path(group): Path<String>,
    req: Request,
) -> Result<Response> {
    if !matches!(group.as_str(), "agents" | "models") {
        return Err(super::not_found());
    }
    save(api, s, group, None, req).await
}
async fn update(
    State(api): State<Api>,
    Extension(s): Extension<Session>,
    Path((group, id)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    if !matches!(group.as_str(), "agents" | "models") {
        return Err(super::not_found());
    }
    save(api, s, group, Some(id), req).await
}
