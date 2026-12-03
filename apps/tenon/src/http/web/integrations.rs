use super::{
    After, Api, ApiError, Index, Page, Result, Row, Session, form, html, invalid, not_found, page,
    unavailable, workflows::check_name,
};
use crate::http::operator;
use askama::Template;
use axum::{
    Extension, Router,
    extract::{Path, Query, Request, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::Value;
use tenon_store::{Error, mcp::Definition, plugins::PluginStatus};

#[derive(Clone, Copy)]
enum Registry {
    Plugins,
    Mcp,
}
impl Registry {
    fn area(self) -> &'static str {
        match self {
            Self::Plugins => "plugins",
            Self::Mcp => "mcp",
        }
    }
    fn path(self) -> &'static str {
        match self {
            Self::Plugins => "/plugins",
            Self::Mcp => "/mcp-connections",
        }
    }
}

pub(super) fn routes() -> Router<Api> {
    let panels = |registry| {
        Router::new()
            .route("/", get(index))
            .route("/{id}", get(show).post(change))
            .layer(Extension(registry))
    };
    Router::new()
        .nest(Registry::Plugins.path(), panels(Registry::Plugins))
        .nest(Registry::Mcp.path(), panels(Registry::Mcp))
        .route("/v1/plugins", get(plugin_list))
        .route("/v1/plugins/{id}", get(plugin_json).put(put_plugin))
        .route(
            "/v1/plugins/{id}/activation",
            axum::routing::post(activate_plugin),
        )
        .route("/v1/mcp", get(mcp_list))
        .route("/v1/mcp/{id}", get(mcp_json).put(put_mcp))
}

fn failure(error: Error) -> ApiError {
    match error {
        Error::Stale => ApiError(
            StatusCode::CONFLICT,
            "stale_revision",
            "This integration changed. Reload its current status.",
        ),
        Error::UnknownPlugin | Error::Invalid => not_found(),
        _ => unavailable(),
    }
}

async fn index(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Extension(reg): Extension<Registry>,
    Query(query): Query<After>,
) -> Result<Response> {
    if let Some(id) = &query.after {
        check_name(id)?;
    }
    let locale = session.navigation.locale;
    let mut rows = api
        .operator(Some(Extension(session.clone())), move |db| {
            let row = |id: String, detail: &'static str| Row {
                url: format!("{}/{id}", reg.path()),
                name: id,
                detail: detail.to_string(),
            };
            match reg {
                Registry::Plugins => db
                    .plugin_ids(query.after.as_deref().unwrap_or(""), 51)
                    .map_err(failure)?
                    .into_iter()
                    .map(|id| {
                        let status = db.plugin_status(&id).map_err(failure)?;
                        let (en, fr) = plugin_status(&status);
                        Ok(row(id, locale.text(en, fr)))
                    })
                    .collect::<Result<Vec<_>>>(),
                Registry::Mcp => Ok(db
                    .mcp_list(query.after.as_deref(), 51)
                    .map_err(failure)?
                    .into_iter()
                    .map(|c| {
                        row(
                            c.name,
                            if c.enabled {
                                locale.text("Enabled", "Activée")
                            } else {
                                locale.text("Revoked", "Révoquée")
                            },
                        )
                    })
                    .collect()),
            }
        })
        .await?;
    let next = if rows.len() > 50 {
        rows.pop();
        format!("{}?after={}", reg.path(), rows[49].name)
    } else {
        String::new()
    };
    let (title, empty) = match reg {
        Registry::Plugins => (
            locale.text("Plugins", "Extensions"),
            locale.text("No plugins installed.", "Aucune extension installée."),
        ),
        Registry::Mcp => (
            locale.text("MCP connections", "Connexions MCP"),
            locale.text(
                "No MCP connections registered.",
                "Aucune connexion MCP enregistrée.",
            ),
        ),
    };
    html(&Index {
        page: page(title, reg.area(), &session),
        items: rows,
        empty,
        next,
    })
}

#[derive(Template)]
#[template(path = "integration.html")]
struct Detail<'a> {
    page: Page<'a>,
    status: &'static str,
    fields: Vec<(&'static str, String)>,
    epoch: String,
    actions: Vec<Action>,
}
struct Action {
    label: &'static str,
    verb: &'static str,
    revision: String,
}
fn plugin_status(plugin: &PluginStatus) -> (&'static str, &'static str) {
    if plugin.staged.active {
        ("Active", "Actif")
    } else if plugin.active.is_some() {
        ("Earlier revision active", "Révision antérieure active")
    } else {
        ("Inactive", "Inactif")
    }
}
async fn show(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Extension(reg): Extension<Registry>,
    Path(id): Path<String>,
) -> Result<Response> {
    check_name(&id)?;
    let name = id.clone();
    let locale = session.navigation.locale;
    let (status, fields, epoch, actions) = api
        .operator(Some(Extension(session.clone())), move |db| match reg {
            Registry::Plugins => {
                let plugin = db.plugin_status(&name).map_err(failure)?;
                let mut fields = vec![
                    (
                        locale.text("Staged version", "Version préparée"),
                        plugin.staged.version.clone(),
                    ),
                    (
                        locale.text("Staged manifest", "Manifeste préparé"),
                        plugin.staged.revision.clone(),
                    ),
                    (
                        locale.text("Staged component", "Composant préparé"),
                        plugin.staged.component_digest.clone(),
                    ),
                ];
                let mut actions = Vec::new();
                if let Some(active) = &plugin.active {
                    fields.push((
                        locale.text("Active manifest", "Manifeste actif"),
                        active.revision.clone(),
                    ));
                    actions.push(Action {
                        label: locale
                            .text("Disable active revision", "Désactiver la révision active"),
                        verb: "disable",
                        revision: active.revision.clone(),
                    });
                }
                if !plugin.staged.active {
                    actions.push(Action {
                        label: locale
                            .text("Activate staged revision", "Activer la révision préparée"),
                        verb: "activate",
                        revision: plugin.staged.revision.clone(),
                    });
                }
                Ok((
                    {
                        let (en, fr) = plugin_status(&plugin);
                        locale.text(en, fr)
                    },
                    fields,
                    plugin.epoch.to_string(),
                    actions,
                ))
            }
            Registry::Mcp => {
                let conn = db.mcp_connection(&name).map_err(failure)?;
                let transport = match conn.definition {
                    Definition::Stdio { .. } => {
                        locale.text("Standard input/output", "Entrée et sortie standard")
                    }
                    Definition::StreamableHttp { .. } => "Streamable HTTP",
                };
                let mut fields = vec![
                    ("Transport", transport.to_string()),
                    (
                        locale.text("Revision", "Révision"),
                        conn.info.revision.clone(),
                    ),
                    (
                        locale.text("Connection epoch", "Génération de la connexion"),
                        conn.info.epoch.clone(),
                    ),
                ];
                if let Some(catalog) = conn.info.catalog_ref {
                    fields.push((
                        locale.text("Catalog digest", "Empreinte du catalogue"),
                        catalog,
                    ));
                }
                let (status, label, verb) = if conn.info.enabled {
                    (
                        locale.text("Enabled", "Activée"),
                        locale.text("Revoke connection", "Révoquer la connexion"),
                        "revoke",
                    )
                } else {
                    (
                        locale.text("Revoked", "Révoquée"),
                        locale.text("Reactivate connection", "Réactiver la connexion"),
                        "activate",
                    )
                };
                Ok((
                    status,
                    fields,
                    conn.info.epoch,
                    vec![Action {
                        label,
                        verb,
                        revision: conn.info.revision,
                    }],
                ))
            }
        })
        .await?;
    html(&Detail {
        page: page(&id, reg.area(), &session),
        status,
        fields,
        epoch,
        actions,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mutation {
    csrf: String,
    id: String,
    revision: String,
    epoch: String,
    action: String,
}
async fn change(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Extension(reg): Extension<Registry>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response> {
    check_name(&id)?;
    let data: Mutation = form(request, 2048).await?;
    api.require_current(&session, &data.csrf)?;
    if data.id != id
        || data.revision.len() != 64
        || !data
            .revision
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(invalid());
    }
    let url = format!("{}/{id}", reg.path());
    api.operator(Some(Extension(session)), move |db| {
        match reg {
            Registry::Plugins => {
                let enabled = match data.action.as_str() {
                    "activate" => true,
                    "disable" => false,
                    _ => return Err(invalid()),
                };
                let epoch = data.epoch.parse::<i64>().map_err(|_| invalid())?;
                db.change_activation(&id, &data.revision, enabled, Some(epoch))
                    .map_err(failure)?;
            }
            Registry::Mcp => {
                let conn = db.mcp_connection(&id).map_err(failure)?;
                if conn.info.epoch != data.epoch || conn.info.revision != data.revision {
                    return Err(failure(Error::Stale));
                }
                match data.action.as_str() {
                    "revoke" if conn.info.enabled => {
                        db.mcp_revoke(&id, &data.epoch).map_err(failure)?;
                    }
                    "activate" if !conn.info.enabled => {
                        db.mcp_reactivate(&id, &data.epoch).map_err(failure)?;
                    }
                    "revoke" | "activate" => return Err(failure(Error::Stale)),
                    _ => return Err(invalid()),
                }
            }
        };
        Ok(())
    })
    .await?;
    Ok(Redirect::to(&url).into_response())
}

async fn plugin_list(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Query(q): Query<operator::Page>,
) -> Result<Response> {
    let (limit, after) = q.bounds(&api, "plugins")?;
    let items = api
        .operator(lease, move |db| {
            let mut out = Vec::new();
            let mut size = 0;
            for id in db
                .plugin_ids(after.as_deref().unwrap_or(""), (limit + 1) as u8)
                .map_err(failure)?
            {
                if out.len() == limit {
                    out.push(Value::Null);
                    break;
                }
                let view = db.public_plugin(&id).map_err(failure)?;
                size += serde_json::to_vec(&view).map_err(|_| unavailable())?.len();
                if size > 4 * 1024 * 1024 {
                    return Err(ApiError(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "page_limit",
                        "Request fewer plugin definitions per page",
                    ));
                }
                out.push(view);
            }
            Ok(out)
        })
        .await?;
    Ok((
        [("x-tenon-redacted", "operation-schemas")],
        operator::page(&api, "plugins", items, limit),
    )
        .into_response())
}
async fn plugin_json(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<String>,
) -> Result<Response> {
    read_integration(api, lease, id, Kind::Plugins).await
}
async fn mcp_json(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<String>,
) -> Result<Response> {
    read_integration(api, lease, id, Kind::Mcp).await
}

use crate::http::{browser_auth, contracts, json_mutation, workflows};
use axum::http::{HeaderMap, HeaderValue, header};
use tenon_store::integrations::{Change, IntegrationSnapshot, Registry as Kind};

async fn mcp_list(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    headers: HeaderMap,
    Query(q): Query<operator::Page>,
) -> Result<Response> {
    if browser_auth::mcp_stream_headers(&headers) {
        return Ok((
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "POST, DELETE")],
        )
            .into_response());
    }
    let (limit, after) = q.bounds(&api, "mcp")?;
    let items = api
        .operator(lease, move |db| {
            let mut items = Vec::new();
            for connection in db
                .mcp_list(after.as_deref(), limit as u8)
                .map_err(failure)?
            {
                items.push(db.public_mcp(&connection.name).map_err(failure)?);
            }
            if items.len() == limit
                && let Some(id) = items.last().and_then(|v| v["id"].as_str())
                && !db.mcp_list(Some(id), 1).map_err(failure)?.is_empty()
            {
                items.push(Value::Null);
            }
            Ok(items)
        })
        .await?;
    Ok((
        [("x-tenon-redacted", "connection-parameters")],
        operator::page(&api, "mcp", items, limit),
    )
        .into_response())
}
fn redacted(status: StatusCode, kind: Kind, data: IntegrationSnapshot) -> Result<Response> {
    let mut response = workflows::snapshot(status, &data.revision, data.body)?;
    response.headers_mut().insert(
        "x-tenon-redacted",
        HeaderValue::from_static(match kind {
            Kind::Mcp => "connection-parameters",
            Kind::Plugins => "operation-schemas",
        }),
    );
    Ok(response)
}
async fn read_integration(
    api: Api,
    lease: Option<Extension<Session>>,
    id: String,
    kind: Kind,
) -> Result<Response> {
    check_name(&id)?;
    let info = api
        .operator(lease, move |db| {
            db.integration_snapshot(kind, &id)
                .map_err(contracts::failure)
        })
        .await?;
    redacted(StatusCode::OK, kind, info)
}
enum ActionKind {
    Stage,
    Activate,
    Select,
}
async fn put_plugin(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response> {
    mutate(api, lease, id, request, ActionKind::Stage).await
}
async fn activate_plugin(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response> {
    mutate(api, lease, id, request, ActionKind::Activate).await
}
async fn put_mcp(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response> {
    mutate(api, lease, id, request, ActionKind::Select).await
}
async fn mutate(
    api: Api,
    lease: Option<Extension<Session>>,
    id: String,
    request: Request,
    action: ActionKind,
) -> Result<Response> {
    check_name(&id)?;
    let expected =
        workflows::precondition(request.headers(), matches!(action, ActionKind::Activate))?;
    let (key, bytes) = json_mutation(request, api.0.body_limit).await?;
    let body = tenon_protocol::json::parse_strict(&bytes).map_err(|_| invalid())?;
    let change = match action {
        ActionKind::Stage => {
            if body.get("id").and_then(Value::as_str) != Some(id.as_str()) {
                return Err(invalid());
            }
            Change::plugin_manifest(&body).map_err(crate::http::runs::failure)?
        }
        ActionKind::Activate => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Toggle {
                enabled: bool,
            }
            Change::PluginActivation(
                serde_json::from_value::<Toggle>(body)
                    .map_err(|_| invalid())?
                    .enabled,
            )
        }
        ActionKind::Select => {
            Change::McpProfile(serde_json::from_value(body).map_err(|_| invalid())?)
        }
    };
    let kind = change.registry();
    let status = if expected.is_none() {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let view = api
        .operator(lease, move |db| {
            db.mutate_integration(&id, &change, expected.as_deref(), &key)
                .map_err(contracts::failure)
        })
        .await?;
    redacted(status, kind, view)
}
