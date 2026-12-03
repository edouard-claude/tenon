use super::{
    After, Api, ApiError, Index, Page, Result, Row, Session, form, html, invalid, page, unavailable,
};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{Path, Query, Request, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde::Deserialize;
use tenon_core::ScheduleId;
use tenon_store::schedules::{DateTime, ScheduleDefinition, ScheduleStoreError, Utc};

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/schedules", get(index))
        .route("/schedules/-/new", get(new_schedule))
        .route("/schedules/{id}", get(detail).post(save))
}

pub(in crate::http) fn failure(err: ScheduleStoreError) -> ApiError {
    match err {
        ScheduleStoreError::Request(e) => crate::http::runs::failure(e),
        ScheduleStoreError::Precondition => ApiError(
            StatusCode::CONFLICT,
            "stale_revision",
            "The schedule changed. Reload it before saving.",
        ),
        ScheduleStoreError::NotFound => ApiError(
            StatusCode::NOT_FOUND,
            "not_found",
            "Schedule or workflow revision not found",
        ),
        ScheduleStoreError::Unavailable => ApiError(
            StatusCode::CONFLICT,
            "workspace_unavailable",
            "The registered workspace is unavailable",
        ),
        ScheduleStoreError::Invalid(_)
        | ScheduleStoreError::Trigger(_)
        | ScheduleStoreError::Json(_) => ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_schedule",
            "Check the schedule definition, trigger and pinned workflow revision",
        ),
        ScheduleStoreError::Size => super::workflows::too_large(),
        _ => unavailable(),
    }
}

async fn index(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Query(params): Query<After>,
) -> Result<Response> {
    let after = params
        .after
        .map(|s| s.parse::<ScheduleId>().map_err(|_| invalid()))
        .transpose()?;
    let result = api
        .query(move |db| {
            db.schedules(after.as_ref().map(ScheduleId::as_str), 32)
                .map_err(failure)
        })
        .await?;
    let items = result
        .items
        .into_iter()
        .map(|s| Row {
            url: format!("/schedules/{}", s.id.as_str()),
            name: s.id.as_str().to_string(),
            detail: format!("{} · {}", s.status, s.definition.workspace_id.as_str()),
        })
        .collect();
    html(&Index {
        page: page(
            session
                .navigation
                .locale
                .text("Schedules", "Planifications"),
            "schedules",
            &session,
        ),
        empty: session.navigation.locale.text(
            "No schedules registered.",
            "Aucune planification enregistrée.",
        ),
        items,
        next: result
            .next_cursor
            .map_or_else(String::new, |c| format!("/schedules?after={c}")),
    })
}

#[derive(Template)]
#[template(path = "schedule.html")]
struct Editor<'a> {
    page: Page<'a>,
    id: String,
    revision: String,
    document: String,
    enabled: bool,
    fires: Vec<Fire>,
    next: String,
}
struct Fire {
    time: String,
    disposition: String,
    run: String,
}

async fn new_schedule(Extension(session): Extension<Session>) -> Result<Response> {
    let initial = serde_json::json!({"workflow_revision":"","workspace_id":"","trigger":{"cron":"0 9 * * 1-5","timezone":"UTC"},"inputs":{},"misfire":"latest","lookback_seconds":300,"enabled":false});
    html(&Editor {
        page: page(
            session
                .navigation
                .locale
                .text("New schedule", "Nouvelle planification"),
            "schedules",
            &session,
        ),
        id: format!("sch_{}", ulid::Ulid::new()),
        revision: String::new(),
        document: serde_json::to_string_pretty(&initial).map_err(|_| unavailable())?,
        enabled: false,
        fires: Vec::new(),
        next: String::new(),
    })
}

async fn detail(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
    Query(params): Query<After>,
) -> Result<Response> {
    let id: ScheduleId = id.parse().map_err(|_| invalid())?;
    let after = params
        .after
        .map(|v| v.parse::<DateTime<Utc>>().map_err(|_| invalid()))
        .transpose()?;
    let (view, mut records) = api
        .query(move |db| {
            Ok((
                db.schedule(&id).map_err(failure)?,
                db.schedule_fires(&id, after, 33).map_err(failure)?,
            ))
        })
        .await?;
    let next = if records.len() > 32 {
        records.pop();
        format!(
            "/schedules/{}?after={}",
            view.id.as_str(),
            records[31]
                .scheduled_utc
                .to_rfc3339()
                .replace("+00:00", "Z")
        )
    } else {
        String::new()
    };
    let fires = records
        .into_iter()
        .map(|r| Fire {
            time: r.scheduled_utc.to_rfc3339(),
            disposition: r.status.as_str().to_owned(),
            run: r
                .run_id
                .map_or_else(String::new, |id| id.as_str().to_owned()),
        })
        .collect();
    html(&Editor {
        page: page(
            session.navigation.locale.text("Schedule", "Planification"),
            "schedules",
            &session,
        ),
        id: view.id.as_str().to_owned(),
        revision: view.revision,
        document: serde_json::to_string_pretty(&view.definition).map_err(|_| unavailable())?,
        enabled: view.definition.enabled,
        fires,
        next,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Changes {
    csrf: String,
    revision: String,
    action: String,
    document: Option<String>,
}

async fn save(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response> {
    let id: ScheduleId = id.parse().map_err(|_| invalid())?;
    let changes: Changes = form(request, api.0.body_limit * 3 + 2048).await?;
    api.require_current(&session, &changes.csrf)?;
    let parsed = match (changes.action.as_str(), changes.document.as_deref()) {
        ("save", Some(doc)) if doc.len() <= api.0.body_limit => {
            Some(ScheduleDefinition::parse(doc.as_bytes()).map_err(failure)?)
        }
        ("enable" | "disable", None) if !changes.revision.is_empty() => None,
        _ => return Err(invalid()),
    };
    let auth = api.clone();
    let url = format!("/schedules/{}", id.as_str());
    api.query(move |db| {
        auth.require_current(&session, &changes.csrf)?;
        let now = std::time::SystemTime::now().into();
        let definition = match parsed {
            Some(value) => value,
            None => {
                let mut def = db.schedule(&id).map_err(failure)?.definition;
                def.enabled = changes.action == "enable";
                def
            }
        };
        if changes.revision.is_empty() {
            db.create_schedule_once(&id, &definition, &auth.0.principal, now)
                .map_err(failure)?;
        } else {
            db.replace_schedule(&id, &changes.revision, &definition, now)
                .map_err(failure)?;
        }
        Ok(())
    })
    .await?;
    Ok(Redirect::to(&url).into_response())
}
