use super::{Api, ApiError, browser_auth::Session, invalid, unavailable, workflows};
use axum::{
    Extension, Router,
    extract::{Path, Request, State},
    http::{HeaderValue, StatusCode},
    response::Response,
    routing::get,
};
use serde_json::Value;
use std::sync::Arc;
use tenon_runtime::{
    config::ConfigRevision,
    settings::{self, Resource, View},
};
type Result<T> = std::result::Result<T, ApiError>;

pub(super) enum Target {
    Settings,
    Agent(String),
    Model(String),
}
impl Target {
    pub(super) fn resource(&self) -> Resource<'_> {
        match self {
            Self::Settings => Resource::Settings,
            Self::Agent(id) => Resource::Agent(id),
            Self::Model(id) => Resource::Model(id),
        }
    }
}
pub(super) fn error(e: settings::Error) -> ApiError {
    match e {
        settings::Error::Invalid => ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_config",
            "Check the configuration schema, model references and endpoint URLs",
        ),
        settings::Error::Size => workflows::too_large(),
        settings::Error::NotFound => ApiError(
            StatusCode::NOT_FOUND,
            "not_found",
            "No matching configuration resource",
        ),
        settings::Error::Conflict => ApiError(
            StatusCode::CONFLICT,
            "conflict",
            "Request key conflict or external configuration change",
        ),
        settings::Error::Precondition => ApiError(
            StatusCode::PRECONDITION_FAILED,
            "precondition_failed",
            "Reload the resource before saving this change",
        ),
        _ => unavailable(),
    }
}
pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/v1/settings", get(get_settings).put(put_settings))
        .route("/v1/agents/{name}", get(get_agent).put(put_agent))
        .route("/v1/models/{name}", get(get_model).put(put_model))
}
fn response(view: View) -> Result<Response> {
    let mut response = workflows::snapshot(StatusCode::OK, &view.revision, view.body)?;
    response.headers_mut().insert(
        "x-tenon-reload",
        HeaderValue::from_static(
            "profiles=live; listener,tls,home,request-and-stream-limits,scheduler-capacity=restart",
        ),
    );
    Ok(response)
}
pub(super) async fn fresh(api: &Api, lease: Option<Session>, target: Target) -> Result<View> {
    let host = api.clone();
    api.operator(lease.map(Extension), move |_| {
        let config = host.config().ok_or_else(unavailable)?;
        let loaded = ConfigRevision::load(config.path()).map_err(|_| unavailable())?;
        let view = settings::active_view(&loaded, target.resource()).map_err(error)?;
        if config.revision() != loaded.revision() {
            *host
                .0
                .config
                .write()
                .unwrap_or_else(|lock| lock.into_inner()) = Some(Arc::new(loaded));
        }
        Ok(view)
    })
    .await
}
pub(super) async fn save(
    api: &Api,
    lease: Option<Session>,
    target: Target,
    expected: Option<String>,
    key: String,
    value: Value,
) -> Result<View> {
    let host = api.clone();
    api.operator(lease.map(Extension), move |db| {
        let config = host.config().ok_or_else(unavailable)?;
        let view = settings::put(
            db,
            config.path(),
            target.resource(),
            expected.as_deref(),
            &key,
            value,
        )
        .map_err(error)?;
        let fresh = ConfigRevision::load(config.path()).map_err(|_| unavailable())?;
        *host
            .0
            .config
            .write()
            .unwrap_or_else(|lock| lock.into_inner()) = Some(Arc::new(fresh));
        Ok(view)
    })
    .await
}
async fn put(api: Api, target: Target, req: Request) -> Result<Response> {
    let pre = workflows::precondition(req.headers(), matches!(target, Target::Settings))?;
    let browser = req.extensions().get::<Session>().cloned();
    let (key, bytes) = super::json_mutation(req, super::BODY_LIMIT).await?;
    let body = tenon_protocol::json::parse_strict(&bytes).map_err(|_| invalid())?;
    response(save(&api, browser, target, pre, key, body).await?)
}
async fn get_settings(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
) -> Result<Response> {
    response(fresh(&api, lease.map(|v| v.0), Target::Settings).await?)
}
async fn get_agent(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<String>,
) -> Result<Response> {
    workflows::check_name(&id)?;
    response(fresh(&api, lease.map(|v| v.0), Target::Agent(id)).await?)
}
async fn get_model(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<String>,
) -> Result<Response> {
    workflows::check_name(&id)?;
    response(fresh(&api, lease.map(|v| v.0), Target::Model(id)).await?)
}
async fn put_settings(State(api): State<Api>, req: Request) -> Result<Response> {
    put(api, Target::Settings, req).await
}
async fn put_agent(
    State(api): State<Api>,
    Path(id): Path<String>,
    req: Request,
) -> Result<Response> {
    workflows::check_name(&id)?;
    put(api, Target::Agent(id), req).await
}
async fn put_model(
    State(api): State<Api>,
    Path(id): Path<String>,
    req: Request,
) -> Result<Response> {
    workflows::check_name(&id)?;
    put(api, Target::Model(id), req).await
}
