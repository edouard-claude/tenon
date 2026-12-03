use super::{Api, ApiError, browser_auth::Session, invalid, json_mutation, single};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, HeaderName, StatusCode, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event as Frame, KeepAlive},
    },
    routing::{get, post},
};
use futures_util::stream;
use serde::{Deserialize, de::DeserializeOwned};
use std::{collections::VecDeque, convert::Infallible, time::Duration};
use tenon_core::{Counter, RunId};
use tenon_protocol::{Event, RunState};
use tenon_runtime::runs::{Authority, Role, RunError, RunService, RunView, StartRun, StartSession};
use tokio::sync::OwnedSemaphorePermit;

type Result<T> = std::result::Result<T, ApiError>;

pub(super) fn router() -> Router<Api> {
    Router::new()
        .route("/v1/sessions", post(create_session))
        .route("/v1/runs", post(create_run))
        .route("/v1/runs/{id}", get(status))
        .route("/v1/runs/{id}/cancel", post(cancel))
        .route("/v1/runs/{id}/resume", post(resume))
        .route("/v1/runs/{id}/events", get(events))
}

fn failure(error: RunError) -> ApiError {
    let status =
        StatusCode::from_u16(error.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let message = match error {
        RunError::Conflict(reason) | RunError::Invalid(reason) => reason,
        RunError::Denied => "Run operation denied",
        RunError::NotFound => "Resource not found",
        RunError::TooLarge => "Input exceeds the configured limit",
        RunError::Capacity => "Run queue is full",
        RunError::Unknown => "External disposition requires reconciliation",
        RunError::Unavailable => "Run configuration is unavailable",
        _ => "Run service could not complete the request",
    };
    ApiError(status, error.code(), message)
}

impl Api {
    async fn run_service<T: Send + 'static>(
        &self,
        lease: Option<Extension<Session>>,
        op: impl FnOnce(&mut RunService<'_>) -> std::result::Result<T, RunError> + Send + 'static,
    ) -> Result<T> {
        let principal = self.0.principal.clone();
        let config = self.0.config.clone();
        let api = self.clone();
        self.query(move |db| {
            if let Some(Extension(lease)) = lease {
                api.require_current(&lease, &lease.csrf)?;
            }
            let scope = Authority {
                principal,
                role: Role::Operator,
                workspace: None,
            };
            op(&mut RunService::new(db, &scope, config.as_deref())).map_err(failure)
        })
        .await
    }
}

async fn body<T: DeserializeOwned>(api: &Api, request: Request) -> Result<(String, T)> {
    let (key, bytes) = json_mutation(request, api.0.body_limit).await?;
    let value = tenon_protocol::json::parse_strict(&bytes).map_err(|_| invalid())?;
    Ok((key, serde_json::from_value(value).map_err(|_| invalid())?))
}

async fn create_session(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    request: Request,
) -> Result<Response> {
    let (key, body) = body::<StartSession>(&api, request).await?;
    let view = api
        .run_service(lease, move |service| service.start_session(body, &key))
        .await?;
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

fn accepted(view: RunView) -> Response {
    let location = format!("/v1/runs/{}", view.id.as_str());
    (
        StatusCode::ACCEPTED,
        [(header::LOCATION, location)],
        Json(view),
    )
        .into_response()
}

async fn create_run(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    request: Request,
) -> Result<Response> {
    let (key, body) = body::<StartRun>(&api, request).await?;
    Ok(accepted(
        api.run_service(lease, move |s| s.start_run(body, &key))
            .await?,
    ))
}

async fn status(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<RunId>,
) -> Result<Json<RunView>> {
    Ok(Json(api.run_service(lease, move |s| s.status(&id)).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sequence {
    expected_seq: Counter,
}

async fn cancel(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<RunId>,
    request: Request,
) -> Result<Response> {
    let (key, body) = body::<Sequence>(&api, request).await?;
    Ok(accepted(
        api.run_service(lease, move |s| s.cancel(&id, body.expected_seq, &key))
            .await?,
    ))
}

async fn resume(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<RunId>,
    request: Request,
) -> Result<Response> {
    let (key, body) = body::<Sequence>(&api, request).await?;
    Ok(accepted(
        api.run_service(lease, move |s| s.resume(&id, body.expected_seq, &key))
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    after: Option<String>,
}

struct Subscription {
    lease: Option<Extension<Session>>,
    api: Api,
    id: RunId,
    cursor: Counter,
    pending: VecDeque<Event>,
    at_end: bool,
    _slot: OwnedSemaphorePermit,
}

impl Subscription {
    async fn refill(&mut self) -> Result<()> {
        let id = self.id.clone();
        let cursor = self.cursor;
        let lease = self.lease.clone();
        // Both reads share the exclusive journal owner. Polling the committed cursor closes
        // the catch-up/live race without a second unbounded per-subscriber channel.
        let (page, view) = self
            .api
            .run_service(lease, move |s| {
                Ok((s.events(&id, cursor, 16)?, s.status(&id)?))
            })
            .await?;
        self.at_end = page.last().map_or(cursor, |e| e.seq) == view.last_seq
            && matches!(
                view.state,
                RunState::Failed | RunState::Succeeded | RunState::Cancelled
            );
        self.pending = page.into();
        Ok(())
    }
}

async fn events(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<RunId>,
    Query(query): Query<Cursor>,
    headers: HeaderMap,
) -> Result<Response> {
    let after = single(&headers, &HeaderName::from_static("last-event-id"))?
        .filter(|s| !s.is_empty())
        .or(query.after.as_deref())
        .unwrap_or("0");
    let cursor = after.to_owned().try_into().map_err(|_| invalid())?;
    let slot = api
        .0
        .stream_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            ApiError(
                StatusCode::TOO_MANY_REQUESTS,
                "stream_limit",
                "Maximum active subscriptions reached",
            )
        })?;
    let mut subscription = Subscription {
        lease,
        api,
        id,
        cursor,
        pending: VecDeque::new(),
        at_end: false,
        _slot: slot,
    };
    subscription.refill().await?;
    let stream = stream::unfold(subscription, |mut sub| async move {
        loop {
            if let Some(Extension(lease)) = &sub.lease {
                sub.api.require_current(lease, &lease.csrf).ok()?;
            }
            if let Some(event) = sub.pending.pop_front() {
                let frame = Frame::default()
                    .event(&event.kind)
                    .id(event.seq.get().to_string())
                    .json_data(&event)
                    .ok()?;
                sub.cursor = event.seq;
                return Some((Ok::<_, Infallible>(frame), sub));
            }
            if sub.at_end {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            sub.refill().await.ok()?;
        }
    });
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}
