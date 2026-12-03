use super::{
    After, Api, ApiError, Index, Page, Result, Row, Session, form, html, invalid, not_found, page,
    unavailable, workflows::check_name,
};
use crate::http::operator;
use askama::Template;
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tenon_store::{
    Error, Store,
    mcp::{Definition, Registered},
    plugins::PluginStatus,
};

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
        .route("/v1/plugins/{id}", get(plugin_json))
        .route("/v1/mcp/{id}", get(mcp_json))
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
                        Ok(row(id, plugin_status(&status)))
                    })
                    .collect::<Result<Vec<_>>>(),
                Registry::Mcp => Ok(db
                    .mcp_list(query.after.as_deref(), 51)
                    .map_err(failure)?
                    .into_iter()
                    .map(|c| row(c.name, if c.enabled { "Enabled" } else { "Revoked" }))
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
        Registry::Plugins => ("Plugins", "No plugins installed."),
        Registry::Mcp => ("MCP connections", "No MCP connections registered."),
    };
    html(&Index {
        page: page(title, reg.area(), &session.csrf),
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
fn plugin_status(plugin: &PluginStatus) -> &'static str {
    if plugin.staged.active {
        "Active"
    } else if plugin.active.is_some() {
        "Earlier revision active"
    } else {
        "Inactive"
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
    let (status, fields, epoch, actions) = api
        .operator(Some(Extension(session.clone())), move |db| match reg {
            Registry::Plugins => {
                let plugin = db.plugin_status(&name).map_err(failure)?;
                let mut fields = vec![
                    ("Staged version", plugin.staged.version.clone()),
                    ("Staged manifest", plugin.staged.revision.clone()),
                    ("Staged component", plugin.staged.component_digest.clone()),
                ];
                let mut actions = Vec::new();
                if let Some(active) = &plugin.active {
                    fields.push(("Active manifest", active.revision.clone()));
                    actions.push(Action {
                        label: "Disable active revision",
                        verb: "disable",
                        revision: active.revision.clone(),
                    });
                }
                if !plugin.staged.active {
                    actions.push(Action {
                        label: "Activate staged revision",
                        verb: "activate",
                        revision: plugin.staged.revision.clone(),
                    });
                }
                Ok((
                    plugin_status(&plugin),
                    fields,
                    plugin.epoch.to_string(),
                    actions,
                ))
            }
            Registry::Mcp => {
                let conn = db.mcp_connection(&name).map_err(failure)?;
                let transport = match conn.definition {
                    Definition::Stdio { .. } => "Standard input/output",
                    Definition::StreamableHttp { .. } => "Streamable HTTP",
                };
                let mut fields = vec![
                    ("Transport", transport.to_string()),
                    ("Revision", conn.info.revision.clone()),
                    ("Connection epoch", conn.info.epoch.clone()),
                ];
                if let Some(catalog) = conn.info.catalog_ref {
                    fields.push(("Catalog digest", catalog));
                }
                let (status, label, verb) = if conn.info.enabled {
                    ("Enabled", "Revoke connection", "revoke")
                } else {
                    ("Revoked", "Reactivate connection", "activate")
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
        page: page(&id, reg.area(), &session.csrf),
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
                        db.mcp_register(&id, &conn.definition, Some(&data.epoch))
                            .map_err(failure)?;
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

// A status response is an inspection projection. Operation schema literals,
// command arguments, endpoint paths and secret references never leave the store.
fn plugin_view(db: &Store, id: &str) -> Result<Value> {
    let status = db.plugin_status(id).map_err(failure)?;
    let bytes = db.read_artifact(&status.staged.revision).map_err(failure)?;
    let mut def: Value = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    for op in def["operations"].as_array_mut().ok_or_else(unavailable)? {
        op["input_schema"] = json!({});
        op["output_schema"] = json!({});
    }
    Ok(
        json!({"id":id,"revision":status.staged.revision,"status":if status.staged.active {"active"} else if status.active.is_some() {"previous_active"} else {"inactive"},"definition":def}),
    )
}
fn mcp_view(conn: Registered) -> Result<Value> {
    let def = match conn.definition {
        Definition::Stdio { .. } => json!({"transport":"stdio","command":"[redacted]"}),
        Definition::StreamableHttp { url, .. } => {
            let origin = url::Url::parse(&url)
                .map(|u| u.origin().ascii_serialization())
                .map_err(|_| unavailable())?;
            json!({"transport":"streamable_http","url":origin})
        }
    };
    Ok(
        json!({"id":conn.info.name,"revision":conn.info.revision,"status":if conn.info.enabled {"enabled"} else {"revoked"},"definition":def}),
    )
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
                let view = plugin_view(db, &id)?;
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
    check_name(&id)?;
    let view = api.operator(lease, move |db| plugin_view(db, &id)).await?;
    Ok(([("x-tenon-redacted", "operation-schemas")], Json(view)).into_response())
}
async fn mcp_json(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<String>,
) -> Result<Response> {
    check_name(&id)?;
    let view = api
        .operator(lease, move |db| {
            mcp_view(db.mcp_connection(&id).map_err(failure)?)
        })
        .await?;
    Ok(([("x-tenon-redacted", "connection-parameters")], Json(view)).into_response())
}
