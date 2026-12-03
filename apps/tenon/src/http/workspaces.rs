use super::{
    Api, ApiError,
    browser_auth::Session,
    invalid,
    operator::{self, Page},
    runs, unavailable,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use tenon_core::{RunId, WorkspaceId};
use tenon_runtime::{checkpoints, runs::RunError};
use tenon_store::Error;
type Lease = Option<Extension<Session>>;
type Result<T> = std::result::Result<T, ApiError>;

pub(super) fn router() -> Router<Api> {
    Router::new()
        .route("/v1/workspaces", get(list).post(register))
        .route("/v1/workspaces/{id}", get(show))
        .route("/v1/workspaces/{id}/diff", get(diff))
        .route("/v1/workspaces/{id}/checkpoint", post(checkpoint))
        .route("/v1/workspaces/{id}/restore", post(restore))
}
fn failure(error: Error) -> ApiError {
    match error {
        Error::Workspace("unknown workspace") => missing(),
        Error::Workspace(
            "registered workspace directory has changed"
            | "workspace has an unresolved dispatch"
            | "directory is already registered",
        ) => ApiError(
            StatusCode::CONFLICT,
            "workspace_conflict",
            "Workspace identity or writer state changed",
        ),
        Error::Workspace(_) | Error::Io(_) => ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "workspace_unavailable",
            "The workspace root is invalid or unavailable",
        ),
        _ => unavailable(),
    }
}
fn missing() -> ApiError {
    ApiError(
        StatusCode::NOT_FOUND,
        "not_found",
        "Workspace or checkpoint was not found",
    )
}
fn request_error(e: RunError) -> ApiError {
    match e {
        RunError::Store(e) => failure(e),
        other => runs::failure(other),
    }
}
fn snapshot_error(e: checkpoints::Error) -> ApiError {
    use checkpoints::Error as E;
    match e {
        E::Store(err) => failure(err),
        E::Conflict => ApiError(
            StatusCode::CONFLICT,
            "stale_revision",
            "The workspace or approved plan changed",
        ),
        E::Unknown(_) => ApiError(
            StatusCode::CONFLICT,
            "outcome_unknown",
            "Inspect the restore run before reconciliation",
        ),
        E::Partial(_) => ApiError(
            StatusCode::CONFLICT,
            "partial_restore",
            "Inspect the restore run for completed file receipts",
        ),
        E::File(checkpoints::WorkspaceError::TooLarge) => super::workflows::too_large(),
        E::File(_) => ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "file_unavailable",
            "Workspace contains an inaccessible or unsupported entry",
        ),
        E::Invalid("checkpoint not found in workspace" | "source run has no checkpoint") => {
            missing()
        }
        E::Invalid(m) => ApiError(StatusCode::UNPROCESSABLE_ENTITY, "invalid_checkpoint", m),
        _ => unavailable(),
    }
}
async fn list(State(api): State<Api>, lease: Lease, Query(q): Query<Page>) -> Result<Json<Value>> {
    let (limit, cursor) = q.bounds(&api, "workspaces")?;
    let after = cursor
        .map(|v| v.parse::<WorkspaceId>())
        .transpose()
        .map_err(|_| invalid())?;
    let items = api
        .operator(lease, move |db| {
            db.workspace_records(after.as_ref(), limit + 1)
                .map_err(failure)
        })
        .await?;
    Ok(operator::page(&api, "workspaces", items, limit))
}
fn record(status: StatusCode, value: Value) -> Result<Response> {
    let revision = value["revision"].as_str().ok_or_else(unavailable)?;
    Ok((
        status,
        [(header::ETAG, format!("\"{revision}\""))],
        Json(value),
    )
        .into_response())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Register {
    root: PathBuf,
    label: String,
}
async fn register(State(api): State<Api>, lease: Lease, req: Request) -> Result<Response> {
    let (key, body) = runs::body::<Register>(&api, req).await?;
    if !body.root.is_absolute() || body.root.to_str().is_none_or(|r| r.chars().count() > 512) {
        return Err(invalid());
    }
    let state = api.0.clone();
    let view = api
        .operator(lease, move |db| {
            db.register_workspace_keyed(&body.root, &body.label, &key, &state.workspace_roots)
                .map_err(request_error)
        })
        .await?;
    record(StatusCode::CREATED, view)
}
async fn show(
    State(api): State<Api>,
    lease: Lease,
    Path(id): Path<WorkspaceId>,
) -> Result<Response> {
    let view = api
        .operator(lease, move |db| {
            serde_json::to_value(db.open_workspace_root(&id).map_err(failure)?.0)
                .map_err(|_| unavailable())
        })
        .await?;
    record(StatusCode::OK, view)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    source_run: Option<RunId>,
}
async fn diff(
    State(api): State<Api>,
    lease: Lease,
    Path(id): Path<WorkspaceId>,
    Query(q): Query<Selection>,
) -> Result<Json<Value>> {
    api.operator(lease, move |db| {
        let revision = db.workspace_revision(&id).map_err(failure)?;
        let source = match q.source_run {
            Some(run) => run,
            None => db
                .checkpoint_source(&id, None)
                .map_err(failure)?
                .ok_or_else(missing)?,
        };
        let changes = checkpoints::diff(db, &id, &source).map_err(snapshot_error)?;
        Ok(Json(
            json!({"workspace":id,"revision":revision,"source_run":source,"changes":changes}),
        ))
    })
    .await
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    label: Option<String>,
}
async fn checkpoint(
    State(api): State<Api>,
    lease: Lease,
    Path(id): Path<WorkspaceId>,
    req: Request,
) -> Result<Response> {
    let (key, body) = runs::body::<Snapshot>(&api, req).await?;
    if body
        .label
        .as_ref()
        .is_some_and(|v| !(1..=512).contains(&v.chars().count()))
    {
        return Err(invalid());
    }
    let value=api.operator(lease,move|db|{
        let revision=db.open_workspace_root(&id).map_err(failure)?.0.revision;
        let run=db.workspace_request(&id,"checkpoint",&key,&body).map_err(request_error)?;
        let snapshot=checkpoints::checkpoint_registered(db,&id,run).map_err(snapshot_error)?;
        Ok(json!({"run":snapshot.run,"checkpoint":snapshot.checkpoint,"files":snapshot.files,"revision":revision,"label":body.label}))
    }).await?;
    Ok((StatusCode::CREATED, Json(value)).into_response())
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Preview,
    Execute,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Restore {
    checkpoint: String,
    mode: Mode,
    expected_revision: String,
}
async fn restore(
    State(api): State<Api>,
    lease: Lease,
    Path(id): Path<WorkspaceId>,
    req: Request,
) -> Result<Json<checkpoints::Preview>> {
    let (key, body) = runs::body::<Restore>(&api, req).await?;
    if [&body.checkpoint, &body.expected_revision].iter().any(|d| {
        d.len() != 64
            || !d
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }) {
        return Err(invalid());
    }
    api.operator(lease, move |db| {
        db.workspace_revision(&id).map_err(failure)?;
        let request = db
            .workspace_request(&id, "restore", &key, &body)
            .map_err(request_error)?;
        checkpoints::restore_registered(
            db,
            &id,
            &body.checkpoint,
            &body.expected_revision,
            matches!(body.mode, Mode::Execute),
            request,
        )
        .map(Json)
        .map_err(snapshot_error)
    })
    .await
}
