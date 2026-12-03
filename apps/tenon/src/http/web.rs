use super::{
    Api, ApiError,
    browser_auth::{Session, random},
    invalid, single, unavailable, workflows,
};
use askama::Template;
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
use tenon_core::{Counter, RunId, SessionId};
use tenon_i18n::Locale;
use tenon_runtime::chat::{self, ChatError};
use tenon_store::definitions::{DefinitionError, WorkflowResource};

mod audit;
mod catalog;
mod contracts;
mod integrations;
mod live;
pub(super) mod schedules;
mod settings;
mod verification;
use live::LiveRun;

type Result<T> = std::result::Result<T, ApiError>;
include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

pub(super) fn asset_path(path: &str) -> bool {
    path == css_path() || EMBEDDED.iter().any(|(p, _, _)| *p == path)
}
const CSS: &str = concat!(
    include_str!("console.css"),
    "\n",
    include_str!("atelier.css")
);
pub(super) fn css_path() -> &'static str {
    static PATH: LazyLock<String> =
        LazyLock::new(|| format!("/assets/console-{:x}.css", Sha256::digest(CSS)));
    &PATH
}
pub(super) fn routes() -> Router<Api> {
    let mut routes = Router::new();
    for &(path, mime, asset) in EMBEDDED {
        routes = routes.route(
            path,
            get(move || async move { ([(header::CONTENT_TYPE, mime)], asset) }),
        );
    }
    routes
        .merge(catalog::routes())
        .merge(audit::routes())
        .merge(contracts::routes())
        .merge(settings::routes())
        .merge(verification::routes())
        .merge(schedules::routes())
        .merge(integrations::routes())
        .route("/", get(|| async { Redirect::to("/sessions") }))
        .route(
            css_path(),
            get(|| async { ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], CSS) }),
        )
        .route("/login", get(sign_in).post(exchange))
        .route("/logout", post(sign_out))
        .route("/sessions", get(sessions))
        .route("/sessions/-/new", get(live::new_session).post(live::create))
        .route(
            "/sessions/{id}/messages",
            post(live::send).layer(DefaultBodyLimit::max(super::BODY_LIMIT + 65536)),
        )
        .route("/runs/{id}/cancel", post(live::cancel))
        .route(
            "/runs/{id}/workflow-decision",
            post(live::workflow_decision),
        )
        .route("/runs/{id}/approve", post(live::decide))
        .route("/runs/{id}/review-diff/{seal}", get(live::review_diff))
        .route("/runs/{id}/recent-activity", get(live::activity_view))
        .route("/sessions/{id}", get(history))
        .route("/runs", get(lookup))
        .route("/runs/{id}", get(inspect))
        .route("/workflows", get(workflow_index))
        .route("/workflows/-/import", get(import).post(create))
        .route(
            "/workflows/-/upload",
            post(upload).layer(DefaultBodyLimit::max(super::BODY_LIMIT + 8192)),
        )
        .route("/workflows/{name}", get(editor).post(edit))
        .route("/workflows/{name}/export", get(export))
}
struct Page<'a> {
    locale: Locale,
    title: &'a str,
    area: &'static str,
    csrf: &'a str,
    css: &'static str,
    bootstrap: &'static str,
    nav: Navigation,
}
#[derive(Clone, Default)]
pub(super) struct Navigation {
    pub(super) locale: Locale,
    history: Vec<tenon_store::atelier::AtelierSession>,
    workspace: String,
    current: String,
}

pub(super) async fn load_navigation(api: &Api, req: &mut Request) -> Result<()> {
    if req.extensions().get::<Session>().is_none() {
        return Ok(());
    }
    let locale = request_locale(req.headers());
    let selected = req
        .uri()
        .path()
        .strip_prefix("/sessions/")
        .and_then(|s| s.split('/').next())
        .and_then(|s| s.parse::<SessionId>().ok());
    let nav = api
        .query(move |store| {
            let history = store.recent_atelier_sessions().map_err(|_| unavailable())?;
            let workspace = if let Some(ref id) = selected {
                store
                    .atelier_session(id)
                    .map_err(|_| unavailable())?
                    .map(|s| s.workspace)
            } else {
                None
            };
            Ok(Navigation {
                locale,
                history,
                workspace: workspace
                    .unwrap_or_else(|| locale.text("Workspaces", "Espaces de travail").into()),
                current: selected.map_or_else(String::new, |v| v.as_str().to_owned()),
            })
        })
        .await?;
    if let Some(lease) = req.extensions_mut().get_mut::<Session>() {
        lease.navigation = nav;
    }
    Ok(())
}

fn page<'a>(title: &'a str, area: &'static str, session: &'a Session) -> Page<'a> {
    Page {
        locale: session.navigation.locale,
        title,
        area,
        csrf: &session.csrf,
        css: css_path(),
        nav: session.navigation.clone(),
        bootstrap: BOOTSTRAP,
    }
}

fn html(template: &impl Template) -> Result<Response> {
    template
        .render()
        .map(|s| Html(s).into_response())
        .map_err(|_| unavailable())
}
async fn form<T: DeserializeOwned>(request: Request, limit: usize) -> Result<T> {
    let content_type = single(request.headers(), &header::CONTENT_TYPE)?.unwrap_or("");
    if !content_type.split(';').next().is_some_and(|v| {
        v.trim()
            .eq_ignore_ascii_case("application/x-www-form-urlencoded")
    }) {
        return Err(ApiError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "content_type",
            "Use the HTML form to submit this request",
        ));
    }
    let bytes = to_bytes(request.into_body(), limit)
        .await
        .map_err(|_| workflows::too_large())?;
    serde_urlencoded::from_bytes(&bytes).map_err(|_| invalid())
}
#[derive(Template)]
#[template(path = "login.html")]
struct Login<'a> {
    page: Page<'a>,
    nonce: String,
    error: &'a str,
}
pub(super) fn request_locale(headers: &HeaderMap) -> Locale {
    Locale::negotiate(
        headers
            .get_all(header::ACCEPT_LANGUAGE)
            .iter()
            .filter_map(|h| h.to_str().ok()),
    )
}
fn login_page(api: &Api, headers: &HeaderMap, status: StatusCode) -> Result<Response> {
    let locale = request_locale(headers);
    let (cookie, nonce) = api.login_form(headers)?;
    let mut response = html(&Login {
        page: Page {
            locale,
            title: locale.text("Sign in", "Connexion"),
            area: "login",
            csrf: "",
            css: css_path(),
            bootstrap: "",
            nav: Default::default(),
        },
        nonce,
        error: if status.is_success() {
            ""
        } else {
            locale.text(
                "Sign-in failed. Enter a new one-time code.",
                "Connexion refusée. Saisissez un nouveau code à usage unique.",
            )
        },
    })?;
    response.headers_mut().append(header::SET_COOKIE, cookie);
    *response.status_mut() = status;
    Ok(response)
}
async fn sign_in(State(api): State<Api>, headers: HeaderMap) -> Result<Response> {
    login_page(&api, &headers, StatusCode::OK)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    #[serde(default)]
    csrf: String,
    token: String,
}
async fn exchange(State(api): State<Api>, request: Request) -> Result<Response> {
    let headers = request.headers().clone();
    let data: Credentials = form(request, 4096).await?;
    match api.login(&headers, &data.csrf, &data.token).await {
        Err(e) if e.0 == StatusCode::UNAUTHORIZED || e.0 == StatusCode::FORBIDDEN => {
            login_page(&api, &headers, e.0)
        }
        other => other,
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignOut {
    #[serde(default)]
    csrf: String,
}
async fn sign_out(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    request: Request,
) -> Result<Response> {
    let data: SignOut = form(request, 2048).await?;
    api.logout(&session, &data.csrf)
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct After {
    after: Option<String>,
}
#[derive(Template)]
#[template(path = "index.html")]
struct Index<'a> {
    page: Page<'a>,
    empty: &'static str,
    items: Vec<Row>,
    next: String,
}
struct Row {
    url: String,
    name: String,
    detail: String,
}
async fn sessions(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Query(query): Query<After>,
) -> Result<Response> {
    let after = query
        .after
        .map(|s| s.parse::<SessionId>().map_err(|_| invalid()))
        .transpose()?;
    let (items, next) = api
        .query(move |store| {
            let mut ids = store
                .list_chat_sessions(after.as_ref(), 51)
                .map_err(|_| unavailable())?;
            let next = if ids.len() == 51 {
                ids.pop();
                format!("/sessions?after={}", ids[49].as_str())
            } else {
                String::new()
            };
            let items = ids
                .into_iter()
                .map(|id| {
                    let row = store.atelier_session(&id).map_err(|_| unavailable())?;
                    let (name, detail) = row.map_or_else(
                        || (id.as_str().to_owned(), String::new()),
                        |s| (s.title, s.workspace),
                    );
                    Ok(Row {
                        url: format!("/sessions/{}", id.as_str()),
                        name,
                        detail,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok((items, next))
        })
        .await?;
    html(&Index {
        page: page("Sessions", "sessions", &session),
        empty: session
            .navigation
            .locale
            .text("No sessions yet.", "Aucune session pour le moment."),
        items,
        next,
    })
}
#[derive(Template)]
#[template(path = "history.html")]
struct History<'a> {
    workspace: String,
    model: String,
    after: Vec<Turn>,
    sent: Option<String>,
    managed: bool,
    agents: Vec<String>,
    key: String,
    stream: Option<LiveRun>,
    page: Page<'a>,
    id: String,
    turns: Vec<Turn>,
}
struct Turn {
    attachments: Vec<tenon_store::uploads::FileInfo>,
    agent: String,
    run: String,
    user: String,
    assistant: Option<String>,
}
fn not_found() -> ApiError {
    ApiError(
        StatusCode::NOT_FOUND,
        "not_found",
        "No matching record was found",
    )
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryQuery {
    sent: Option<String>,
    run: Option<RunId>,
}
async fn history(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<SessionId>,
    Query(query): Query<HistoryQuery>,
) -> Result<Response> {
    let locale = session.navigation.locale;
    let sid = id.clone();
    let (mut turns, managed, mut stream, title, workspace, preferred, sent) = api
        .operator(Some(Extension(session.clone())), move |store| {
            let exported = chat::export(store, &sid).map_err(|e| match e {
                ChatError::Input("unknown chat session") => not_found(),
                ChatError::Input(msg) => {
                    ApiError(StatusCode::UNPROCESSABLE_ENTITY, "history_limit", msg)
                }
                _ => unavailable(),
            })?;
            let auth =
                tenon_runtime::runs::Authority::local(store).map_err(super::runs::failure)?;
            let summary = store.atelier_session(&sid).map_err(|_| unavailable())?;
            let managed = store
                .managed_session_exists(&sid)
                .map_err(|_| unavailable())?;
            let sent = match (query.run.as_ref(), query.sent) {
                (Some(run), Some(key))
                    if store
                        .confirms_message(&auth, &sid, run, &key)
                        .map_err(super::runs::failure)? =>
                {
                    Some(key)
                }
                _ => None,
            };
            let latest = store.latest_session_run(&sid).map_err(|_| unavailable())?;
            let run = query.run.or(latest).or_else(|| {
                exported
                    .turns
                    .last()
                    .filter(|t| t.source_session == sid)
                    .map(|t| t.run.clone())
            });
            let stream = run
                .map(|run| {
                    let view = store.run_view(&auth, &run).map_err(super::runs::failure)?;
                    if view.session_id != sid {
                        return Err(not_found());
                    }
                    let activity = live::activity(store, &run, view.last_seq, locale)?;
                    let mut stream = LiveRun::new(view, locale)?;
                    stream.activity = activity;
                    stream.load_verification(store, &run)?;
                    let (model, interim) = store
                        .chat_run_presentation(&run)
                        .map_err(|_| unavailable())?;
                    stream.model = model.unwrap_or_default();
                    stream.answer = interim.unwrap_or_default();
                    if let Some((agent, user)) = store
                        .session_request_text(&sid, &run)
                        .map_err(|_| unavailable())?
                    {
                        stream.agent = agent;
                        stream.user = user;
                    }
                    stream.attachments =
                        store.chat_uploads(&sid, &run).map_err(|_| unavailable())?;
                    if stream.state == "awaiting_approval" {
                        stream.approval = live::approval(store, &run, locale)?;
                    }
                    Ok(stream)
                })
                .transpose()?;
            let turns = exported
                .turns
                .into_iter()
                .map(|t| Turn {
                    attachments: t.attachments,
                    agent: t.agent,
                    run: t.run.as_str().into(),
                    user: t.user,
                    assistant: t.assistant,
                })
                .collect::<Vec<_>>();
            let (title, workspace) = summary
                .map(|s| (s.title, s.workspace))
                .unwrap_or_else(|| ("Conversation".into(), String::new()));
            let preferred = store.session_profile(&sid).map_err(super::runs::failure)?;
            Ok((turns, managed, stream, title, workspace, preferred, sent))
        })
        .await?;
    let mut after = Vec::new();
    if let Some(stream) = stream.as_mut()
        && let Some(i) = turns.iter().position(|t| t.run == stream.id)
    {
        after = turns.split_off(i + 1);
        let row = turns.pop().ok_or_else(unavailable)?;
        stream.attachments = row.attachments;
        stream.user = row.user;
        stream.agent = row.agent;
        if let Some(answer) = row.assistant {
            stream.answer = answer;
        }
    }
    let pinned_agent = turns.first().map(|t| t.agent.as_str()).or_else(|| {
        stream
            .as_ref()
            .map(|s| s.agent.as_str())
            .filter(|a| !a.is_empty())
    });
    let mut agents = live::session_agents(&api, preferred);
    if let Some(name) = pinned_agent {
        agents.retain(|a| a == name);
    }
    let pinned_model = stream
        .as_ref()
        .map(|s| s.model.clone())
        .filter(|m| !m.is_empty());
    let model = pinned_model
        .or_else(|| {
            api.config().and_then(|cfg| {
                let agent = cfg
                    .config()
                    .agents
                    .get(pinned_agent.or_else(|| agents.first().map(String::as_str))?)?;
                let model = cfg.config().models.get(&agent.model)?;
                Some(format!("{} · {}", agent.model, model.model))
            })
        })
        .unwrap_or_default();
    html(&History {
        sent,
        page: page(&title, "conversation", &session),
        id: id.as_str().into(),
        workspace,
        model,
        turns,
        after,
        managed,
        agents,
        key: random()?,
        stream,
    })
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    id: Option<String>,
}
#[derive(Template)]
#[template(path = "run.html")]
struct Inspector<'a> {
    stream: Option<LiveRun>,
    page: Page<'a>,
    id: String,
    state: String,
    generation: u64,
    sequence: u64,
    reviews: tenon_runtime::workflow::PendingReviews,
    has_report: bool,
    workflow_revision: String,
    kind: String,
    filters: &'static [(&'static str, &'static str, &'static str)],
    events: Vec<EventRow>,
    next: String,
}
impl Inspector<'_> {
    fn selected(&self, kind: &str) -> bool {
        self.kind == kind
    }
}
const FILTERS: &[(&str, &str, &str)] = &[
    ("", "All events", "Tous les événements"),
    ("run.transition", "Run", "Exécution"),
    ("attempt.transition", "Attempt", "Tentative"),
    ("node.transition", "Task", "Tâche"),
    ("effect.transition", "Operation", "Opération"),
    ("approval.decision", "Decision", "Décision"),
    ("verification.result", "Verification", "Vérification"),
    (
        "workspace.checkpoint",
        "Workspace checkpoint",
        "Checkpoint du workspace",
    ),
    ("message.finalized", "Message", "Message"),
];
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalQuery {
    after: Option<String>,
    #[serde(default)]
    kind: String,
}
struct EventRow {
    artifacts: Vec<(&'static str, String)>,
    sequence: u64,
    kind: String,
    at: String,
    data: String,
}
async fn lookup(
    Extension(session): Extension<Session>,
    Query(query): Query<Lookup>,
) -> Result<Response> {
    if let Some(id) = query.id {
        let run: RunId = id.parse().map_err(|_| invalid())?;
        return Ok(Redirect::to(&format!("/runs/{}", run.as_str())).into_response());
    }
    html(&Inspector {
        page: page(
            session
                .navigation
                .locale
                .text("Run inspector", "Inspecteur d’exécution"),
            "runs",
            &session,
        ),
        stream: None,
        id: String::new(),
        state: String::new(),
        generation: 0,
        sequence: 0,
        reviews: Default::default(),
        has_report: false,
        workflow_revision: String::new(),
        filters: FILTERS,
        kind: String::new(),
        events: vec![],
        next: String::new(),
    })
}
async fn inspect(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
    Query(query): Query<JournalQuery>,
) -> Result<Response> {
    let run: RunId = id.parse().map_err(|_| invalid())?;
    let locale = session.navigation.locale;
    let kind = FILTERS
        .iter()
        .map(|(k, _, _)| *k)
        .find(|k| *k == query.kind)
        .ok_or_else(invalid)?;
    let cursor =
        Counter::try_from(query.after.unwrap_or_else(|| "0".into())).map_err(|_| invalid())?;
    let (projection, state, events, next, stream, reviews, has_report, workflow_revision) = api
        .operator(Some(Extension(session.clone())), move |store| {
            let projection = store.run_projection(&run).map_err(|_| unavailable())?;
            let state = projection.state.ok_or_else(not_found)?;
            let mut cursor = cursor;
            let mut rows = Vec::new();
            let mut used = 0;
            for _ in 0..50 {
                let Some(event) = store
                    .events_after(&run, cursor, 1)
                    .map_err(|_| unavailable())?
                    .pop()
                else {
                    break;
                };
                if !kind.is_empty() && event.kind != kind {
                    cursor = event.seq;
                    continue;
                }
                let data = serde_json::to_string_pretty(&event.data).map_err(|_| unavailable())?;
                used += data.len();
                if !rows.is_empty() && used > super::BODY_LIMIT {
                    break;
                }
                cursor = event.seq;
                rows.push(EventRow {
                    artifacts: super::artifacts::references(&event),
                    sequence: cursor.get(),
                    kind: event.kind,
                    at: event.at,
                    data,
                });
            }
            let next = if cursor.get() < projection.last_seq.get() {
                let mut path = format!("/runs/{}?after={}", run.as_str(), cursor.get());
                if !kind.is_empty() {
                    path.push_str("&kind=");
                    path.push_str(kind);
                }
                path
            } else {
                String::new()
            };
            let state = serde_json::to_value(state)
                .ok()
                .and_then(|s| s.as_str().map(str::to_owned))
                .ok_or_else(unavailable)?;
            let stream = if next.is_empty() {
                let auth =
                    tenon_runtime::runs::Authority::local(store).map_err(super::runs::failure)?;
                let mut stream = LiveRun::new(
                    store.run_view(&auth, &run).map_err(super::runs::failure)?,
                    locale,
                )?;
                if stream.state == "awaiting_approval" {
                    stream.approval = live::approval(store, &run, locale)?;
                }
                Some(stream)
            } else {
                None
            };
            let reviews = if projection.attempt_active
                && !projection.cancel_requested
                && matches!(state.as_str(), "running" | "awaiting_approval")
            {
                tenon_runtime::workflow::pending_reviews(store, &run).map_err(|_| unavailable())?
            } else {
                Default::default()
            };

            let admission = store
                .events_after(&run, Counter::default(), 1)
                .map_err(|_| unavailable())?
                .pop()
                .ok_or_else(unavailable)?;
            let workflow_revision = admission.data["pinned_revisions"]["workflow"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let has_report = !workflow_revision.is_empty()
                && store
                    .has_verification_report(&run)
                    .map_err(|_| unavailable())?;
            Ok((
                projection,
                state,
                rows,
                next,
                stream,
                reviews,
                has_report,
                workflow_revision,
            ))
        })
        .await?;
    html(&Inspector {
        page: page(
            session
                .navigation
                .locale
                .text("Run inspector", "Inspecteur d’exécution"),
            "runs",
            &session,
        ),
        stream,
        id,
        state,
        generation: projection.generation.get(),
        sequence: projection.last_seq.get(),
        reviews,
        has_report,
        workflow_revision,
        filters: FILTERS,
        kind: kind.into(),
        events,
        next,
    })
}
async fn workflow_index(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Query(query): Query<After>,
) -> Result<Response> {
    if let Some(name) = &query.after {
        workflows::check_name(name)?;
    }
    let (items, next) = api
        .query(move |store| {
            let mut after = query.after;
            let mut rows = Vec::new();
            for _ in 0..50 {
                let mut page = store
                    .workflows(after.as_deref(), 1)
                    .map_err(workflows::failure)?;
                let Some(view) = page.items.pop() else {
                    break;
                };
                rows.push(Row {
                    url: format!("/workflows/{}", view.id),
                    name: view.id,
                    detail: view.revision,
                });
                after = page.next_cursor;
                if after.is_none() {
                    break;
                }
            }
            Ok((
                rows,
                after
                    .map(|id| format!("/workflows?after={id}"))
                    .unwrap_or_default(),
            ))
        })
        .await?;
    html(&Index {
        page: page("Workflows", "workflows", &session),
        items,
        next,
        empty: session.navigation.locale.text(
            "No workflow definitions have been imported.",
            "Aucune définition de workflow importée.",
        ),
    })
}
#[derive(Template)]
#[template(path = "editor.html")]
struct Editor<'a> {
    bootstrap: &'static str,
    page: Page<'a>,
    name: &'a str,
    revision: &'a str,
    definition: &'a str,
    key: String,
    action: String,
    error: &'a str,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Changes {
    #[serde(default)]
    csrf: String,
    name: String,
    revision: String,
    definition: String,
    key: String,
}
fn editor_page(session: &Session, changes: &Changes, error: &str) -> Result<Response> {
    let new = changes.revision.is_empty();
    let title = if new {
        session
            .navigation
            .locale
            .text("Import workflow", "Importer un workflow")
            .to_owned()
    } else {
        format!(
            "{} {}",
            session.navigation.locale.text("Edit", "Modifier"),
            changes.name
        )
    };
    let action = if new {
        "/workflows/-/import".into()
    } else {
        format!("/workflows/{}", changes.name)
    };
    html(&Editor {
        bootstrap: BOOTSTRAP,
        page: page(&title, "workflows", session),
        name: &changes.name,
        definition: &changes.definition,
        revision: &changes.revision,
        action,
        key: random()?,
        error,
    })
}
async fn import(Extension(session): Extension<Session>) -> Result<Response> {
    editor_page(&session, &Changes::default(), "")
}
async fn editor(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(name): Path<String>,
) -> Result<Response> {
    workflows::check_name(&name)?;
    let view = api
        .query(move |db| db.workflow(&name, None).map_err(workflows::failure))
        .await?;
    editor_page(
        &session,
        &Changes {
            name: view.id,
            revision: view.revision,
            definition: serde_json::to_string_pretty(&view.definition)
                .map_err(|_| unavailable())?,
            ..Changes::default()
        },
        "",
    )
}
async fn export(State(api): State<Api>, Path(name): Path<String>) -> Result<Response> {
    workflows::check_name(&name)?;
    let view = api
        .query(move |db| db.workflow(&name, None).map_err(workflows::failure))
        .await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/json".into()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}.json\"", view.id),
            ),
            (header::ETAG, format!("\"{}\"", view.revision)),
        ],
        axum::Json(view.definition),
    )
        .into_response())
}
async fn upload(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    request: Request,
) -> Result<Response> {
    // Bound the entire multipart envelope, including unrecognized fields and headers.
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, api.0.body_limit + 8192)
        .await
        .map_err(|_| workflows::too_large())?;
    let mut multipart =
        Multipart::from_request(Request::from_parts(parts, Body::from(bytes)), &api)
            .await
            .map_err(|_| invalid())?;
    let mut csrf = None;
    let mut definition = None;
    while let Some(field) = multipart.next_field().await.map_err(|_| invalid())? {
        match field.name() {
            Some("csrf") if csrf.is_none() => {
                let value = field.text().await.map_err(|_| invalid())?;
                api.require_current(&session, &value)?;
                csrf = Some(value);
            }
            Some("document") if definition.is_none() => {
                let bytes = field.bytes().await.map_err(|_| invalid())?;
                if bytes.len() > api.0.body_limit {
                    return Err(workflows::too_large());
                }
                definition = Some(String::from_utf8(bytes.to_vec()).map_err(|_| invalid())?);
            }
            _ => return Err(invalid()),
        }
    }
    api.require_current(&session, csrf.as_deref().unwrap_or(""))?;
    let definition = definition.ok_or_else(invalid)?;
    let parsed = tenon_protocol::json::parse_strict(definition.as_bytes());
    let name = parsed
        .as_ref()
        .ok()
        .and_then(|v| v.get("id")?.as_str())
        .unwrap_or_default()
        .to_owned();
    let error = if parsed.is_err() {
        session.navigation.locale.text(
            "Invalid JSON. Correct the definition before importing.",
            "JSON invalide. Corrigez la définition avant de l’importer.",
        )
    } else if name.is_empty() {
        session.navigation.locale.text(
            "Supply a workflow id in the definition and a matching name.",
            "Indiquez un identifiant de workflow dans la définition et le nom correspondant.",
        )
    } else {
        ""
    };
    let mut response = editor_page(
        &session,
        &Changes {
            definition,
            name,
            ..Changes::default()
        },
        error,
    )?;
    if !error.is_empty() {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(response)
}
async fn create(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    request: Request,
) -> Result<Response> {
    save(api, session, None, request).await
}
async fn edit(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(name): Path<String>,
    request: Request,
) -> Result<Response> {
    save(api, session, Some(name), request).await
}
async fn save(
    api: Api,
    session: Session,
    name: Option<String>,
    request: Request,
) -> Result<Response> {
    let changes: Changes = form(request, 3 * api.0.body_limit + 2048).await?;
    api.require_current(&session, &changes.csrf)?;
    workflows::check_name(&changes.name)?;
    if name.as_ref().is_some_and(|name| name != &changes.name)
        || name.is_some() == changes.revision.is_empty()
    {
        return Err(invalid());
    }
    if changes.key.len() != 43
        || !changes
            .key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(invalid());
    }
    if changes.definition.len() > api.0.body_limit {
        return Err(workflows::too_large());
    }
    let auth = api.clone();
    let lease = session.clone();
    let (changes, result) = api
        .query(move |db| {
            auth.require_current(&lease, &changes.csrf)?;
            let expected = (!changes.revision.is_empty()).then_some(changes.revision.as_str());
            let result = db.put_workflow_resource(
                &auth.0.principal,
                &changes.name,
                WorkflowResource::Definition,
                &changes.key,
                expected,
                changes.definition.as_bytes(),
            );
            Ok((changes, result))
        })
        .await?;
    match result {
        Ok(_) => Ok(Redirect::to(&format!("/workflows/{}", changes.name)).into_response()),
        Err(e) => {
            let locale = session.navigation.locale;
            let message = match &e {
                DefinitionError::Graph(graph) => locale.workflow_error(graph),
                DefinitionError::Schema(path) => format!("{} {path}", locale.text("Invalid workflow at", "Workflow invalide à l’emplacement")),
                DefinitionError::NameMismatch => locale.text("The name must match the workflow id.", "Le nom doit correspondre à l’identifiant du workflow.").into(),
                DefinitionError::Precondition if changes.revision.is_empty() => locale.text("A workflow with this name already exists. Open its editor to replace the definition.", "Un workflow porte déjà ce nom. Ouvrez son éditeur pour remplacer la définition.").into(),
                DefinitionError::Precondition => locale.text("A newer revision exists. Copy your edits before loading the current revision.", "Une révision plus récente existe. Copiez vos modifications avant de la charger.").into(),
                DefinitionError::Json(error) => format!("{} {}, {} {}. {}", locale.text("Invalid JSON at line", "JSON invalide à la ligne"), error.line(), locale.text("column", "colonne"), error.column(), locale.text("Check the syntax and remove duplicate keys.", "Vérifiez la syntaxe et supprimez les clés en double.")),
                _ => locale.text("Could not save the workflow.", "Impossible d’enregistrer le workflow.").into(),
            };
            let error = workflows::failure(e);
            let mut response = editor_page(&session, &changes, &message)?;
            *response.status_mut() = error.0;
            Ok(response)
        }
    }
}
