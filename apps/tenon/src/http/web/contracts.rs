use super::{
    After, Api, Extension, Index, Page, Path, Query, Request, Response, Result, Router, Row,
    Session, State, Template, form, get, html, invalid, page, random, unavailable, workflows,
};
use crate::http::contracts::{failure, verifier_failure};
use axum::response::{IntoResponse, Redirect};
use serde::Deserialize;

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/contracts", get(list))
        .route("/contracts/-/new", get(new).post(create))
        .route("/contracts/{name}", get(show).post(edit))
}

async fn list(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Query(q): Query<After>,
) -> Result<Response> {
    let after = q.after.unwrap_or_default();
    if !after.is_empty() {
        workflows::check_name(&after)?;
    }
    let mut names = api
        .operator(Some(Extension(session.clone())), move |db| {
            db.contract_names(&after, 51).map_err(failure)
        })
        .await?;
    let next = if names.len() == 51 {
        names.pop();
        format!("/contracts?after={}", names[49])
    } else {
        String::new()
    };
    html(&Index {
        page: page(
            session.navigation.locale.text("Contracts", "Contrats"),
            "contracts",
            &session,
        ),
        empty: session
            .navigation
            .locale
            .text("No contracts have been published.", "Aucun contrat publié."),
        items: names
            .into_iter()
            .map(|name| Row {
                url: format!("/contracts/{name}"),
                name,
                detail: String::new(),
            })
            .collect(),
        next,
    })
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Changes {
    #[serde(default)]
    csrf: String,
    name: String,
    revision: String,
    definition: String,
    rules: String,
    key: String,
}

#[derive(Template)]
#[template(path = "contract.html")]
struct Editor<'a> {
    page: Page<'a>,
    data: &'a Changes,
    error: &'a str,
}
fn editor(session: &Session, data: &Changes, error: &str) -> Result<Response> {
    html(&Editor {
        page: page(
            session
                .navigation
                .locale
                .text("Execution contract", "Contrat d’exécution"),
            "contracts",
            session,
        ),
        data,
        error,
    })
}

async fn new(Extension(session): Extension<Session>) -> Result<Response> {
    editor(
        &session,
        &Changes {
            key: random()?,
            ..Default::default()
        },
        "",
    )
}
async fn show(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(name): Path<String>,
) -> Result<Response> {
    workflows::check_name(&name)?;
    let data = api
        .operator(Some(Extension(session.clone())), move |db| {
            let view = db.named_contract(&name).map_err(failure)?;
            Ok(Changes {
                key: random()?,
                name,
                revision: view["revision"]
                    .as_str()
                    .ok_or_else(unavailable)?
                    .to_owned(),
                definition: serde_json::to_string_pretty(&view["definition"])
                    .map_err(|_| unavailable())?,
                ..Default::default()
            })
        })
        .await?;
    editor(&session, &data, "")
}
async fn create(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    req: Request,
) -> Result<Response> {
    save(api, session, None, req).await
}
async fn edit(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(name): Path<String>,
    req: Request,
) -> Result<Response> {
    save(api, session, Some(name), req).await
}
async fn save(api: Api, session: Session, name: Option<String>, req: Request) -> Result<Response> {
    let data: Changes = form(req, 3 * api.0.body_limit + 2048).await?;
    api.require_current(&session, &data.csrf)?;
    workflows::check_name(&data.name)?;
    if data.definition.len() > api.0.body_limit || data.rules.len() > api.0.body_limit {
        return Err(workflows::too_large());
    }
    if name.as_ref().is_some_and(|n| n != &data.name) || name.is_some() == data.revision.is_empty()
    {
        return Err(invalid());
    }
    let (data, outcome) = api
        .operator(Some(Extension(session.clone())), move |db| {
            let published = if data.rules.trim().is_empty() {
                tenon_runtime::contracts::publish_with_registered_rules(
                    db,
                    data.definition.as_bytes(),
                )
                .map_err(verifier_failure)
            } else {
                tenon_runtime::contracts::publish(
                    db,
                    data.definition.as_bytes(),
                    data.rules.as_bytes(),
                )
                .map_err(verifier_failure)
                .and_then(|v| {
                    v["contract_revision"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(unavailable)
                })
            };
            let outcome = published.and_then(|rev| {
                let expected = (!data.revision.is_empty()).then_some(data.revision.as_str());
                db.bind_contract(&data.name, &rev, expected, &data.key)
                    .map_err(failure)
            });
            Ok((data, outcome))
        })
        .await?;
    match outcome {
        Ok(_) => Ok(Redirect::to(&format!("/contracts/{}", data.name)).into_response()),
        Err(error) => {
            let localized = match error.1 {
                "invalid_contract" => {
                    "Vérifiez les champs du contrat, ses critères et la révision du vérificateur."
                }
                "verifier_unavailable" => {
                    "Installez d’abord les règles de la révision du vérificateur."
                }
                "precondition_failed" => "La révision de la ressource a changé.",
                "conflict" => "La demande est en conflit avec une modification déjà enregistrée.",
                "unavailable" => "Le service est indisponible.",
                _ => error.2,
            };
            let mut response = editor(
                &session,
                &data,
                session.navigation.locale.text(error.2, localized),
            )?;
            *response.status_mut() = error.0;
            Ok(response)
        }
    }
}
