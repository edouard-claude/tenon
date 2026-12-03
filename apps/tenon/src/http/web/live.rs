use super::super::runs::Caller;
use super::{Api, ApiError, Page, Result, Session, form, html, invalid, page, random, unavailable};
use askama::Template;
use axum::{
    Extension,
    extract::{Path, Request, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use tenon_core::{Counter, RunId, SessionId, WorkspaceId};
use tenon_protocol::RunState;
use tenon_runtime::{
    config::Provider,
    runs::{RunView, StartRun, StartSession},
};

pub(super) struct LiveRun {
    pub id: String,
    pub session: String,
    pub state: String,
    pub seq: u64,
    pub generation: u64,
    pub key: String,
    pub can_cancel: bool,
    pub observe: bool,
    pub user: String,
    pub answer: String,
}
impl LiveRun {
    pub(super) fn new(view: RunView) -> Result<Self> {
        let state = serde_json::to_value(view.state).map_err(|_| unavailable())?;
        let can_cancel = matches!(
            view.state,
            RunState::Queued | RunState::Running | RunState::AwaitingApproval | RunState::Verifying
        );
        Ok(Self {
            id: view.id.as_str().into(),
            session: view.session_id.as_str().into(),
            state: state.as_str().ok_or_else(unavailable)?.into(),
            seq: view.last_seq.get(),
            generation: view.generation.get(),
            key: random()?,
            can_cancel,
            observe: !matches!(
                view.state,
                RunState::Succeeded | RunState::Cancelled | RunState::Failed
            ),
            user: String::new(),
            answer: String::new(),
        })
    }
}
pub(super) fn agents(api: &Api) -> Vec<String> {
    let Some(config) = api.0.config.as_ref() else {
        return Vec::new();
    };
    let cfg = config.config();
    cfg.agents
        .iter()
        .filter(|(_, agent)| {
            agent.tools.is_empty()
                && cfg
                    .models
                    .get(&agent.model)
                    .is_some_and(|m| matches!(m.kind, Provider::Mlx | Provider::Openrouter))
        })
        .map(|(name, _)| name.clone())
        .collect()
}
#[derive(Template)]
#[template(path = "new-session.html")]
struct NewSession<'a> {
    page: Page<'a>,
    workspaces: Vec<String>,
    key: String,
}
pub(super) async fn new_session(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
) -> Result<Response> {
    let ids = api
        .query(|db| db.workspace_ids(None, 100).map_err(|_| unavailable()))
        .await?;
    html(&NewSession {
        page: page("New session", "sessions", &session.csrf),
        workspaces: ids.into_iter().map(|id| id.as_str().into()).collect(),
        key: random()?,
    })
}
#[derive(Template)]
#[template(path = "action-error.html")]
struct ActionError<'a> {
    page: Page<'a>,
    message: &'a str,
    back: &'a str,
}
fn present(error: ApiError, session: &Session, back: &str) -> Result<Response> {
    let mut response = html(&ActionError {
        page: page("Action unavailable", "sessions", &session.csrf),
        message: error.2,
        back,
    })?;
    *response.status_mut() = error.0;
    Ok(response)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    #[serde(default)]
    csrf: String,
    key: String,
    workspace_id: WorkspaceId,
    title: String,
}
pub(super) async fn create(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    request: Request,
) -> Result<Response> {
    let data: Create = form(request, 8192).await?;
    api.require_current(&session, &data.csrf)?;
    let req = StartSession {
        workspace_id: data.workspace_id,
        title: (!data.title.trim().is_empty()).then_some(data.title),
    };
    match api
        .run_service(Caller::browser(session.clone()), move |s| {
            s.start_session(req, &data.key)
        })
        .await
    {
        Ok(view) => Ok(Redirect::to(&format!("/sessions/{}", view.id.as_str())).into_response()),
        Err(e) => present(e, &session, "/sessions/-/new"),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    #[serde(default)]
    csrf: String,
    key: String,
    agent: String,
    input: String,
}
pub(super) async fn send(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<SessionId>,
    request: Request,
) -> Result<Response> {
    let data: Message = form(request, api.0.body_limit * 3 + 2048).await?;
    api.require_current(&session, &data.csrf)?;
    let back = format!("/sessions/{}", id.as_str());
    if !agents(&api).contains(&data.agent) {
        return present(
            ApiError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "agent",
                "Choose a configured text agent.",
            ),
            &session,
            &back,
        );
    }
    let req = StartRun {
        session_id: id,
        agent: data.agent,
        input: data.input,
        contract_revision: None,
    };
    match api
        .run_service(Caller::browser(session.clone()), move |s| {
            s.start_run(req, &data.key)
        })
        .await
    {
        Ok(run) => Ok(Redirect::to(&format!("{back}?run={}", run.id.as_str())).into_response()),
        Err(e) => present(e, &session, &back),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    #[serde(default)]
    csrf: String,
    key: String,
    expected_seq: Counter,
}
pub(super) async fn cancel(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<RunId>,
    request: Request,
) -> Result<Response> {
    let data: Control = form(request, 4096).await?;
    api.require_current(&session, &data.csrf)?;
    let url = format!("/runs/{}", id.as_str());
    match api
        .run_service(Caller::browser(session.clone()), move |s| {
            s.cancel(&id, data.expected_seq, &data.key)
        })
        .await
    {
        Ok(_) => Ok(Redirect::to(&url).into_response()),
        Err(e) => present(e, &session, &url),
    }
}
