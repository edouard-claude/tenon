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
use serde::Deserialize;
use serde_json::Value;
use tenon_core::{RunId, WorkspaceId};
use tenon_runtime::{checkpoints, workspace_service as workspace};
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
fn problem(e: workspace::Problem) -> ApiError {
    ApiError(
        StatusCode::from_u16(e.0).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        e.1,
        e.2,
    )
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
                .map_err(|e| problem(e.into()))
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
async fn register(State(api): State<Api>, lease: Lease, req: Request) -> Result<Response> {
    let (key, body) = runs::body::<workspace::Register>(&api, req).await?;
    let state = api.0.clone();
    let view = api
        .operator(lease, move |db| {
            workspace::register(db, &body, &key, &state.workspace_roots).map_err(problem)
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
        .operator(lease, move |db| workspace::show(db, &id).map_err(problem))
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
        workspace::diff(db, &id, q.source_run)
            .map(Json)
            .map_err(problem)
    })
    .await
}
async fn checkpoint(
    State(api): State<Api>,
    lease: Lease,
    Path(id): Path<WorkspaceId>,
    req: Request,
) -> Result<Response> {
    let (key, body) = runs::body::<workspace::Snapshot>(&api, req).await?;
    let result = api
        .operator(lease, move |db| {
            workspace::checkpoint(db, &id, &body, &key).map_err(problem)
        })
        .await?;
    Ok((StatusCode::CREATED, Json(result)).into_response())
}
async fn restore(
    State(api): State<Api>,
    lease: Lease,
    Path(id): Path<WorkspaceId>,
    req: Request,
) -> Result<Json<checkpoints::Preview>> {
    let (key, body) = runs::body::<workspace::Restore>(&api, req).await?;
    api.operator(lease, move |db| {
        workspace::restore(db, &id, &body, &key)
            .map(Json)
            .map_err(problem)
    })
    .await
}
