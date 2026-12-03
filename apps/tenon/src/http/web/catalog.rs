use super::{
    After, Api, ApiError, Index, Page, Result, Row, Session, form, html, invalid, not_found, page,
    random, unavailable,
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
use tenon_core::{RunId, WorkspaceId};
use tenon_runtime::{checkpoints, config::Provider};

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/workspaces", get(workspaces))
        .route("/workspaces/{id}", get(workspace))
        .route("/workspaces/{id}/checkpoints", axum::routing::post(capture))
        .route("/workspaces/{id}/checkpoints/{run}", get(diff))
        .route("/agents", get(agents))
        .route("/agents/{id}", get(agent))
        .route("/models", get(models))
        .route("/models/{id}", get(model))
}

async fn workspaces(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Query(q): Query<After>,
) -> Result<Response> {
    let after: Option<WorkspaceId> = q
        .after
        .map(|s| s.parse())
        .transpose()
        .map_err(|_| invalid())?;
    let mut records = api
        .operator(Some(Extension(session.clone())), move |db| {
            db.workspace_summaries(after.as_ref(), 51)
                .map_err(|_| unavailable())
        })
        .await?;
    let next = if records.len() == 51 {
        records.pop();
        format!("/workspaces?after={}", records[49].id.as_str())
    } else {
        String::new()
    };
    html(&Index {
        page: page(
            session
                .navigation
                .locale
                .text("Workspaces", "Espaces de travail"),
            "workspaces",
            &session,
        ),
        empty: session.navigation.locale.text(
            "No workspaces are registered.",
            "Aucun espace de travail enregistré.",
        ),
        items: records
            .into_iter()
            .map(|r| Row {
                url: format!("/workspaces/{}", r.id.as_str()),
                name: r.label,
                detail: r.id.as_str().to_owned(),
            })
            .collect(),
        next,
    })
}
#[derive(Template)]
#[template(path = "workspace.html")]
struct WorkspacePage<'a> {
    page: Page<'a>,
    id: &'a str,
    revision: &'a str,
    checkpoints: Vec<(RunId, String)>,
    key: String,
    next: String,
}
fn workspace_error(e: tenon_store::Error) -> ApiError {
    match e {
        tenon_store::Error::Workspace("unknown workspace") => not_found(),
        tenon_store::Error::Workspace(_) | tenon_store::Error::Io(_) => ApiError(
            StatusCode::CONFLICT,
            "workspace_unavailable",
            "Registered workspace is unavailable or has changed",
        ),
        _ => unavailable(),
    }
}
fn snapshot_error(e: checkpoints::Error) -> ApiError {
    match e {
        checkpoints::Error::Invalid("source run has no checkpoint") => not_found(),
        checkpoints::Error::Store(e) => workspace_error(e),
        checkpoints::Error::Conflict => ApiError(
            StatusCode::CONFLICT,
            "checkpoint_conflict",
            "Workspace revision or checkpoint request differs",
        ),
        checkpoints::Error::Invalid(m) => {
            ApiError(StatusCode::UNPROCESSABLE_ENTITY, "invalid_checkpoint", m)
        }
        checkpoints::Error::File(_) => ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "file_unavailable",
            "A selected regular file is unavailable or exceeds the limit",
        ),
        _ => unavailable(),
    }
}
async fn workspace(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<WorkspaceId>,
    Query(q): Query<After>,
) -> Result<Response> {
    let before: Option<RunId> = q
        .after
        .map(|s| s.parse())
        .transpose()
        .map_err(|_| invalid())?;
    let (row, mut checkpoints) = api
        .operator(Some(Extension(session.clone())), move |db| {
            let row = db.open_workspace_root(&id).map_err(workspace_error)?.0;
            let checkpoints = db
                .workspace_checkpoints(&id, before.as_ref(), 51)
                .map_err(|_| unavailable())?;
            Ok((row, checkpoints))
        })
        .await?;
    let next = if checkpoints.len() == 51 {
        checkpoints.pop();
        format!(
            "/workspaces/{}?after={}",
            row.id.as_str(),
            checkpoints[49].0.as_str()
        )
    } else {
        String::new()
    };
    html(&WorkspacePage {
        page: page(&row.definition.label, "workspaces", &session),
        id: row.id.as_str(),
        revision: &row.revision,
        checkpoints,
        key: random()?,
        next,
    })
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Capture {
    csrf: String,
    revision: String,
    key: String,
    paths: String,
}
#[derive(Template)]
#[template(path = "action-error.html")]
struct CaptureError<'a> {
    page: Page<'a>,
    message: &'a str,
    back: String,
}
async fn capture(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<WorkspaceId>,
    request: Request,
) -> Result<Response> {
    let data: Capture = form(request, 32 << 10).await?;
    api.require_current(&session, &data.csrf)?;
    let paths: Vec<String> = data
        .paths
        .lines()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if paths.is_empty() || paths.len() > 128 {
        return Err(invalid());
    }
    let resource = id.clone();
    let captured = api
        .operator(Some(Extension(session.clone())), move |db| {
            let row = db.open_workspace_root(&id).map_err(workspace_error)?.0;
            if row.revision != data.revision {
                return Err(snapshot_error(checkpoints::Error::Conflict));
            }
            checkpoints::checkpoint_keyed(db, &id, &paths, &data.key).map_err(snapshot_error)
        })
        .await;
    let captured = match captured {
        Ok(value) => value,
        Err(error) => {
            let message=session.navigation.locale.text(error.2,match error.2 {
"Registered workspace is unavailable or has changed"=>"L’espace de travail enregistré a changé ou est indisponible.",
"Workspace revision or checkpoint request differs"=>"La révision de l’espace de travail ou la demande de point de contrôle a changé.",
"A selected regular file is unavailable or exceeds the limit"=>"Un fichier sélectionné est indisponible ou dépasse la limite.",
"invalid checkpoint request key"=>"La clé de la demande de point de contrôle est invalide.",
"invalid checkpoint identity"=>"L’identifiant du point de contrôle est invalide.",
"select between 1 and 128 regular files"=>"Sélectionnez entre 1 et 128 fichiers ordinaires.",
"path too long"=>"Le chemin est trop long.",
"selected file is missing"=>"Le fichier sélectionné est introuvable.",
"checkpoint exceeds 64 MiB"=>"Le point de contrôle dépasse 64 Mio.",
detail=>detail,});
            let mut response = html(&CaptureError {
                page: page(
                    session
                        .navigation
                        .locale
                        .text("Checkpoint unavailable", "Point de contrôle indisponible"),
                    "workspaces",
                    &session,
                ),
                message,
                back: format!("/workspaces/{}", resource.as_str()),
            })?;
            *response.status_mut() = error.0;
            return Ok(response);
        }
    };
    Ok(Redirect::to(&format!(
        "/workspaces/{}/checkpoints/{}",
        resource.as_str(),
        captured.run.as_str()
    ))
    .into_response())
}
#[derive(Template)]
#[template(path = "checkpoint-diff.html")]
struct Diff<'a> {
    page: Page<'a>,
    workspace: &'a str,
    label: &'a str,
    run: &'a str,
    changes: Vec<DiffRow>,
    selected: Option<(String, String)>,
}
struct DiffRow {
    change: checkpoints::Change,
    url: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiffQuery {
    file: Option<String>,
}
async fn diff(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path((id, run)): Path<(WorkspaceId, RunId)>,
    Query(q): Query<DiffQuery>,
) -> Result<Response> {
    if q.file.as_ref().is_some_and(|f| f.len() > 4096) {
        return Err(invalid());
    }
    let (row, run, changes, selected) = api
        .operator(Some(Extension(session.clone())), move |db| {
            let row = db.open_workspace_root(&id).map_err(workspace_error)?.0;
            let changes = checkpoints::diff(db, &id, &run).map_err(snapshot_error)?;
            let selected = q
                .file
                .map(|path| checkpoints::text_diff(db, &id, &run, &path).map(|v| (path, v)))
                .transpose()
                .map_err(snapshot_error)?;
            let changes = changes
                .into_iter()
                .map(|change| {
                    let query = url::form_urlencoded::Serializer::new(String::new())
                        .append_pair("file", &change.path)
                        .finish();
                    DiffRow {
                        change,
                        url: format!(
                            "/workspaces/{}/checkpoints/{}?{}",
                            id.as_str(),
                            run.as_str(),
                            query
                        ),
                    }
                })
                .collect();
            Ok((row, run, changes, selected))
        })
        .await?;
    html(&Diff {
        page: page(
            session
                .navigation
                .locale
                .text("Checkpoint diff", "Différences avec le point de contrôle"),
            "workspaces",
            &session,
        ),
        workspace: row.id.as_str(),
        label: &row.definition.label,
        run: run.as_str(),
        changes,
        selected,
    })
}
#[derive(Template)]
#[template(path = "profiles.html")]
struct Profiles<'a> {
    page: Page<'a>,
    group: &'static str,
    items: Vec<Row>,
    next: String,
}
fn provider(kind: Provider) -> &'static str {
    match kind {
        Provider::Mlx => "MLX",
        Provider::Openrouter => "OpenRouter",
        Provider::Codex => "Codex app-server",
    }
}
async fn agents(
    State(api): State<Api>,
    Extension(s): Extension<Session>,
    Query(q): Query<After>,
) -> Result<Response> {
    profiles(&api, &s, q, true)
}
async fn models(
    State(api): State<Api>,
    Extension(s): Extension<Session>,
    Query(q): Query<After>,
) -> Result<Response> {
    profiles(&api, &s, q, false)
}
fn profiles(api: &Api, s: &Session, q: After, agents: bool) -> Result<Response> {
    api.require_current(s, &s.csrf)?;
    let after = q.after.unwrap_or_default();
    if after.len() > 64 {
        return Err(invalid());
    }
    let (title, group) = if agents {
        (
            s.navigation
                .locale
                .text("Agent profiles", "Profils d’agents"),
            "agents",
        )
    } else {
        (
            s.navigation
                .locale
                .text("Model profiles", "Profils de modèles"),
            "models",
        )
    };
    let mut entries: Vec<(String, String)> = match api.config() {
        Some(revision) if agents => revision
            .config()
            .agents
            .range((std::ops::Bound::Excluded(after), std::ops::Bound::Unbounded))
            .take(51)
            .map(|(id, a)| (id.clone(), a.model.clone()))
            .collect(),
        Some(revision) => revision
            .config()
            .models
            .range((std::ops::Bound::Excluded(after), std::ops::Bound::Unbounded))
            .take(51)
            .map(|(id, m)| (id.clone(), provider(m.kind).into()))
            .collect(),
        None => Vec::new(),
    };
    let next = if entries.len() == 51 {
        entries.pop();
        format!("/{group}?after={}", entries[49].0)
    } else {
        String::new()
    };
    html(&Profiles {
        page: page(title, "profiles", s),
        group,
        items: entries
            .into_iter()
            .map(|(name, detail)| Row {
                url: format!("/{group}/{name}"),
                name,
                detail,
            })
            .collect(),
        next,
    })
}
#[derive(Template)]
#[template(path = "agent-profile.html")]
struct AgentProfile<'a> {
    page: Page<'a>,
    agent: &'a tenon_runtime::config::Agent,
    revision: &'a str,
}
async fn agent(
    State(api): State<Api>,
    Extension(s): Extension<Session>,
    Path(id): Path<String>,
) -> Result<Response> {
    api.require_current(&s, &s.csrf)?;
    let cfg = api.config().ok_or_else(not_found)?;
    let agent = cfg.config().agents.get(&id).ok_or_else(not_found)?;
    html(&AgentProfile {
        page: page(&id, "profiles", &s),
        agent,
        revision: cfg.revision(),
    })
}
#[derive(Template)]
#[template(path = "model-profile.html")]
struct ModelProfile<'a> {
    page: Page<'a>,
    provider: &'static str,
    model: &'a str,
    tools: bool,
    status: &'static str,
    action: &'static str,
    revision: &'a str,
}
fn model_action(action: &'static str) -> &'static str {
    match action {
        "use the verified Linux x86_64 Docker delegation profile" => {
            "Utilisez le profil de délégation Docker vérifié sur Linux x86_64."
        }
        "configure the review_isolation sandbox profile" => {
            "Configurez le profil de confinement review_isolation."
        }
        "install the pinned Linux Codex executable at the configured absolute path" => {
            "Installez la version épinglée de Codex au chemin absolu configuré."
        }
        "install Docker and start the local engine for the isolated companion" => {
            "Installez Docker et démarrez son moteur local pour le compagnon isolé."
        }
        "run models probe to verify the binary, then select an isolated companion with delegate prepare" => {
            "Vérifiez le binaire avec tenon models probe, puis choisissez un compagnon avec tenon delegate prepare."
        }
        "set the configured process secret" => {
            "Fournissez le secret configuré dans l’environnement du serveur."
        }
        "use a credential-free loopback MLX profile" => {
            "Utilisez un profil MLX sur la boucle locale sans identifiant."
        }
        "start the local MLX service with this model, then run models probe" => {
            "Démarrez le service MLX local avec ce modèle, puis lancez tenon models probe."
        }
        "run models probe for catalog availability" => {
            "Vérifiez le catalogue avec tenon models probe."
        }
        detail => detail,
    }
}
async fn model(
    State(api): State<Api>,
    Extension(s): Extension<Session>,
    Path(id): Path<String>,
) -> Result<Response> {
    api.require_current(&s, &s.csrf)?;
    let cfg = api.config().ok_or_else(not_found)?;
    let m = cfg.config().models.get(&id).ok_or_else(not_found)?;
    let (status, action) = tenon_runtime::diagnostics::model_status(m);
    html(&ModelProfile {
        page: page(&id, "profiles", &s),
        provider: provider(m.kind),
        model: &m.model,
        tools: m.tools,
        status,
        action: s.navigation.locale.text(action, model_action(action)),
        revision: cfg.revision(),
    })
}
