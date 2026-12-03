use super::{Api, ApiError, browser_auth::Session, invalid, json_mutation, single};
use axum::{
    Json, Router,
    extract::{FromRequestParts, Path, Query, Request, State},
    http::{HeaderMap, HeaderName, Method, StatusCode, header, request::Parts},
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
        .route("/v1/runs", get(list_runs).post(create_run))
        .route("/v1/runs/{id}", get(status))
        .route("/v1/runs/{id}/cancel", post(cancel))
        .route("/v1/runs/{id}/resume", post(resume))
        .route("/v1/runs/{id}/events", get(events))
}

pub(super) fn scope_allows(method: &Method, path: &str, role: Role) -> bool {
    let parts: Vec<_> = path.split('/').collect();
    match parts.as_slice() {
        ["", "v1", "runs"] if *method == Method::GET => true,
        ["", "v1", "runs", id] | ["", "v1", "runs", id, "events" | "inspect"]
            if *method == Method::GET =>
        {
            id.parse::<RunId>().is_ok()
        }
        ["", "v1", "sessions" | "runs"] if *method == Method::POST => role == Role::Operator,
        ["", "v1", "runs", id, "cancel" | "resume"] if *method == Method::POST => {
            role == Role::Operator && id.parse::<RunId>().is_ok()
        }
        _ => false,
    }
}
#[derive(Clone)]
pub(super) struct Caller {
    session: Option<Session>,
    credential: Option<crate::auth::tokens::Credential>,
}
impl FromRequestParts<Api> for Caller {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(
        parts: &mut Parts,
        _: &Api,
    ) -> std::result::Result<Self, Self::Rejection> {
        Ok(Self {
            session: parts.extensions.get().cloned(),
            credential: parts.extensions.get().cloned(),
        })
    }
}
impl Caller {
    pub(super) fn browser(session: Session) -> Self {
        Self {
            session: Some(session),
            credential: None,
        }
    }
    fn scope(&self, api: &Api) -> Result<Authority> {
        if let Some(session) = &self.session {
            api.require_current(session, &session.csrf)?;
        }
        if let Some(cred) = &self.credential {
            return cred
                .authority(&api.0.home, &api.0.principal)
                .map_err(|_| super::unavailable())?
                .ok_or_else(super::unauthenticated);
        }
        Ok(Authority {
            principal: api.0.principal.clone(),
            role: Role::Operator,
            workspace: None,
        })
    }
}
pub(super) fn failure(error: RunError) -> ApiError {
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
    pub(super) async fn run_service<T: Send + 'static>(
        &self,
        lease: Caller,
        op: impl FnOnce(&mut RunService<'_>) -> std::result::Result<T, RunError> + Send + 'static,
    ) -> Result<T> {
        let api = self.clone();
        self.query(move |db| {
            let scope = lease.scope(&api)?;
            let config = api.config();
            op(&mut RunService::new(db, &scope, config.as_deref())).map_err(failure)
        })
        .await
    }
}

pub(super) async fn body<T: DeserializeOwned>(api: &Api, request: Request) -> Result<(String, T)> {
    let (key, bytes) = json_mutation(request, api.0.body_limit).await?;
    let value = tenon_protocol::json::parse_strict(&bytes).map_err(|_| invalid())?;
    Ok((key, serde_json::from_value(value).map_err(|_| invalid())?))
}

async fn create_session(
    State(api): State<Api>,
    lease: Caller,
    request: Request,
) -> Result<Response> {
    let (key, body) = body::<StartSession>(&api, request).await?;
    let view = api
        .run_service(lease, move |service| service.start_session(body, &key))
        .await?;
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

pub(super) fn accepted(view: RunView) -> Response {
    let location = format!("/v1/runs/{}", view.id.as_str());
    (
        StatusCode::ACCEPTED,
        [(header::LOCATION, location)],
        Json(view),
    )
        .into_response()
}

async fn create_run(State(api): State<Api>, lease: Caller, request: Request) -> Result<Response> {
    let (key, body) = body::<StartRun>(&api, request).await?;
    Ok(accepted(
        api.run_service(lease, move |s| s.start_run(body, &key))
            .await?,
    ))
}

async fn list_runs(
    State(api): State<Api>,
    caller: Caller,
    Query(page): Query<super::operator::Page>,
) -> Result<Json<serde_json::Value>> {
    let signer = api.clone();
    api.query(move |db| {
        let auth = caller.scope(&signer)?;
        let scope = format!(
            "runs/{:?}/{}",
            auth.role,
            auth.workspace.as_ref().map_or("*", |w| w.as_str())
        );
        let (limit, cursor) = page.bounds(&signer, &scope)?;
        let after = cursor
            .map(|s| s.parse())
            .transpose()
            .map_err(|_| invalid())?;
        let items = db
            .list_runs(&auth, after.as_ref(), limit + 1)
            .map_err(failure)?
            .into_iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| super::unavailable())?;
        Ok(super::operator::page(&signer, &scope, items, limit))
    })
    .await
}

async fn status(
    State(api): State<Api>,
    lease: Caller,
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
    lease: Caller,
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
    lease: Caller,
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

// HTTP catch-up is bounded independently of the authoritative SQLite journal.
pub(super) const REPLAY_WINDOW: u64 = 256;
const PAGE_SIZE: u16 = 16;

struct Subscription {
    lease: Caller,
    api: Api,
    id: RunId,
    cursor: Counter,
    pending: VecDeque<Event>,
    preview: Option<tenon_runtime::worker::Preview>,
    delivered_preview: Option<(Counter, usize, bool)>,
    at_end: bool,
    caught_up: bool,
    _slot: OwnedSemaphorePermit,
}

impl Subscription {
    async fn refill(&mut self) -> Result<bool> {
        let id = self.id.clone();
        let cursor = self.cursor;
        let lease = self.lease.clone();
        // Both reads share the exclusive journal owner. Polling the committed cursor closes
        // the catch-up/live race without a second unbounded per-subscriber channel.
        let live = self.api.0.live.clone();
        let batch = self
            .api
            .run_service(lease, move |s| {
                let view = s.status(&id)?;
                if view.last_seq.get().saturating_sub(cursor.get()) > REPLAY_WINDOW {
                    return Ok(None);
                }
                let page = s.events(&id, cursor, PAGE_SIZE)?;
                let mut previous = cursor;
                for event in &page {
                    if previous.next() != Some(event.seq) {
                        return Ok(None);
                    }
                    previous = event.seq;
                }
                if page.len() < usize::from(PAGE_SIZE) && previous != view.last_seq {
                    return Ok(None);
                }
                let preview = if page.is_empty() && view.state == RunState::Running {
                    live.visible(&view).filter(|p| !p.text.is_empty())
                } else {
                    None
                };
                Ok(Some((page, view, preview)))
            })
            .await?;
        let Some((page, view, preview)) = batch else {
            return Ok(false);
        };
        self.caught_up = page.last().map_or(cursor, |e| e.seq) == view.last_seq;
        self.at_end = self.caught_up
            && matches!(
                view.state,
                RunState::Failed | RunState::Succeeded | RunState::Cancelled
            );
        self.preview = preview
            .filter(|p| Some((p.generation, p.text.len(), p.truncated)) != self.delivered_preview);
        self.pending = page.into();
        Ok(true)
    }
}

async fn events(
    State(api): State<Api>,
    lease: Caller,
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
        preview: None,
        delivered_preview: None,
        at_end: false,
        caught_up: false,
        _slot: slot,
    };
    if !subscription.refill().await? {
        let snapshot = format!("/v1/runs/{}", subscription.id.as_str());
        let link = axum::http::HeaderValue::from_str(&format!("<{snapshot}>; rel=\"snapshot\""))
            .map_err(|_| super::unavailable())?;
        return Ok((StatusCode::GONE, [(header::LINK, link)], Json(serde_json::json!({
            "code":"cursor_expired", "message":"Fetch the run snapshot and resume at its last_seq",
            "request_id":format!("req_{}",ulid::Ulid::new()), "details":{"snapshot": snapshot}
        }))).into_response());
    }
    let stream = stream::unfold(subscription, |mut sub| async move {
        loop {
            if let Some(lease) = &sub.lease.session {
                sub.api.require_current(lease, &lease.csrf).ok()?;
            }
            if (!sub.pending.is_empty() || sub.preview.is_some())
                && let Some(credential) = sub.lease.credential.clone()
            {
                let home = sub.api.0.home.clone();
                let owner = sub.api.0.principal.clone();
                tokio::task::spawn_blocking(move || credential.authority(&home, &owner))
                    .await
                    .ok()?
                    .ok()??;
            }
            if let Some(preview) = sub.preview.take() {
                // Reauthorize buffered transient output at publication. A subscriber can
                // stop polling between refill and delivery while the run loses its owner.
                let id = sub.id.clone();
                let generation = preview.generation;
                let message = preview.message_id.clone();
                let live = sub.api.0.live.clone();
                let current = sub
                    .api
                    .run_service(sub.lease.clone(), move |s| {
                        let view = s.status(&id)?;
                        Ok(live
                            .visible(&view)
                            .is_some_and(|p| p.generation == generation && p.message_id == message))
                    })
                    .await
                    .ok()?;
                if !current {
                    continue;
                }
                sub.delivered_preview =
                    Some((preview.generation, preview.text.len(), preview.truncated));
                let frame = Frame::default()
                    .event("message.preview")
                    .json_data(&preview)
                    .ok()?;
                return Some((Ok::<_, Infallible>(frame), sub));
            }
            if let Some(event) = sub.pending.pop_front() {
                #[cfg(test)]
                transport_tests::before_notification(&event);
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
            if sub.caught_up {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if !sub.refill().await.ok()? {
                return None;
            }
        }
    });
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}

#[cfg(test)]
mod transport_tests;
