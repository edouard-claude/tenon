use super::{Api, ApiError, browser_auth::Session, invalid, unavailable};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tenon_core::{Counter, RunId, SessionId};
use tenon_runtime::{chat, plugin_tools};
use tenon_store::Store;
type Result<T> = std::result::Result<T, ApiError>;
pub(super) fn router() -> Router<Api> {
    Router::new()
        .route("/v1/sessions", get(sessions))
        .route("/v1/sessions/{id}", get(show))
        .route("/v1/sessions/{id}/export", get(show))
        .route("/v1/sessions/{id}/fork", post(fork))
        .route("/v1/models", get(models))
        .route("/v1/agents", get(agents))
        .route("/v1/agents/{name}", get(agent))
        .route("/v1/models/{name}", get(model))
        .route("/v1/runs/{id}/reconcile", post(adjudicate))
        .route("/v1/runs/{id}/approval", get(approval))
        .route("/v1/runs/{id}/approve", post(decide))
        .route("/v1/runs/{id}/preview", get(preview))
}
impl Api {
    pub(super) async fn operator<T: Send + 'static>(
        &self,
        lease: Option<Extension<Session>>,
        action: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        // These endpoints admit the authenticated home owner only. The auth middleware excludes scoped tokens.
        let api = self.clone();
        self.query(move |db| {
            if let Some(Extension(session)) = lease {
                api.require_current(&session, &session.csrf)?;
            }
            action(db)
        })
        .await
    }
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    limit: Option<u8>,
    cursor: Option<String>,
}
fn cursor_mac(api: &Api, scope: &str, last: &str) -> Hmac<Sha256> {
    let mut sig = Hmac::new_from_slice(&api.0.token_hash).expect("SHA256 key");
    for item in ["tenon/list/v1", api.0.principal.as_str(), scope, last] {
        sig.update(item.as_bytes());
        sig.update(&[0]);
    }
    sig
}
impl Page {
    pub(super) fn bounds(&self, api: &Api, scope: &str) -> Result<(usize, Option<String>)> {
        let n = self.limit.unwrap_or(50);
        if !(1..=100).contains(&n) {
            return Err(invalid());
        }
        let Some(cursor) = &self.cursor else {
            return Ok((n.into(), None));
        };
        if cursor.len() > 512 {
            return Err(invalid());
        }
        let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
        let (name, tag) = bytes.split_at(bytes.len().checked_sub(32).ok_or_else(invalid)?);
        let last = std::str::from_utf8(name).map_err(|_| invalid())?;
        cursor_mac(api, scope, last)
            .verify_slice(tag)
            .map_err(|_| invalid())?;
        Ok((n.into(), Some(last.into())))
    }
}
pub(super) fn encode_cursor(api: &Api, scope: &str, last: &str) -> String {
    let mut bytes = last.as_bytes().to_vec();
    bytes.extend_from_slice(&cursor_mac(api, scope, last).finalize().into_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}
pub(super) fn page(api: &Api, scope: &str, mut items: Vec<Value>, limit: usize) -> Json<Value> {
    let has_next = items.len() > limit;
    items.truncate(limit);
    let mut v = json!({"items":items});
    if has_next
        && let Some(last) = v["items"]
            .as_array()
            .and_then(|a| a.last())
            .and_then(|i| i["id"].as_str())
    {
        v["next_cursor"] = json!(encode_cursor(api, scope, last));
    }
    Json(v)
}
async fn sessions(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Query(q): Query<Page>,
) -> Result<Json<Value>> {
    let (limit, after) = q.bounds(&api, "sessions")?;
    let after: Option<SessionId> = after
        .map(|s| s.parse())
        .transpose()
        .map_err(|_| invalid())?;
    let items = api
        .operator(lease, move |db| {
            let ids = db
                .session_ids_after(after.as_ref(), limit as u16 + 1)
                .map_err(|_| unavailable())?;
            Ok(ids.into_iter().map(|id| json!({"id":id})).collect())
        })
        .await?;
    Ok(page(&api, "sessions", items, limit))
}
fn chat_error(err: chat::ChatError) -> ApiError {
    match err {
        chat::ChatError::Input("unknown chat session") => {
            ApiError(StatusCode::NOT_FOUND, "not_found", "Unknown session")
        }
        chat::ChatError::Conflict(s) => ApiError(StatusCode::CONFLICT, "conflict", s),
        chat::ChatError::Input(s) => {
            ApiError(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request", s)
        }
        _ => unavailable(),
    }
}
async fn show(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<SessionId>,
) -> Result<Json<Value>> {
    api.operator(lease, move |db| {
        let export = chat::export(db, &id).map_err(chat_error)?;
        let mut v = serde_json::to_value(export).map_err(|_| unavailable())?;
        v["managed"] = json!(db.managed_session_exists(&id).map_err(|_| unavailable())?);
        Ok(Json(v))
    })
    .await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fork {
    source_run: RunId,
    source_seq: Counter,
}
async fn fork(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<SessionId>,
    request: Request,
) -> Result<Response> {
    let (key, body) = super::runs::body::<Fork>(&api, request).await?;
    let result = api
        .operator(lease, move |db| {
            chat::fork_keyed(db, &id, &body.source_run, body.source_seq, &key).map_err(chat_error)
        })
        .await?;
    Ok((StatusCode::CREATED, Json(result)).into_response())
}
fn profile(id: &str, def: &impl Serialize) -> Result<Value> {
    let mut v = serde_json::to_value(def).map_err(|_| unavailable())?;
    for key in ["limits", ""] {
        let object = if key.is_empty() {
            v.as_object_mut()
        } else {
            v.get_mut(key).and_then(Value::as_object_mut)
        };
        if let Some(object) = object {
            object.retain(|_, value| !value.is_null());
        }
    }
    let revision = format!(
        "{:x}",
        Sha256::digest(serde_jcs::to_vec(&v).map_err(|_| unavailable())?)
    );
    Ok(json!({"id":id,"revision":revision,"definition":v,"status":"configured"}))
}
fn profiles(api: &Api, q: Page, kind: &str) -> Result<Json<Value>> {
    let (limit, after) = q.bounds(api, kind)?;
    let cfg = api.0.config.as_ref().ok_or_else(unavailable)?.config();
    let after = after.as_deref().unwrap_or("");
    let items = if kind == "agents" {
        cfg.agents
            .iter()
            .filter(|(k, _)| k.as_str() > after)
            .take(limit + 1)
            .map(|(k, v)| profile(k, v))
            .collect::<Result<Vec<_>>>()?
    } else {
        cfg.models
            .iter()
            .filter(|(k, _)| k.as_str() > after)
            .take(limit + 1)
            .map(|(k, v)| profile(k, v))
            .collect::<Result<Vec<_>>>()?
    };
    Ok(page(api, kind, items, limit))
}
async fn models(State(api): State<Api>, Query(q): Query<Page>) -> Result<Json<Value>> {
    profiles(&api, q, "models")
}
async fn agents(State(api): State<Api>, Query(q): Query<Page>) -> Result<Json<Value>> {
    profiles(&api, q, "agents")
}
async fn preview(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<RunId>,
) -> Result<Json<Value>> {
    let live = api.0.live.clone();
    api.operator(lease, move |db| {
        let auth = tenon_runtime::runs::Authority::local(db).map_err(super::runs::failure)?;
        let view = db.run_view(&auth, &id).map_err(super::runs::failure)?;
        let current = live.preview(&id).filter(|p| {
            p.generation == view.generation && view.state == tenon_protocol::RunState::Running
        });
        Ok(Json(json!({"preview":current})))
    })
    .await
}
async fn approval(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<RunId>,
) -> Result<Json<Value>> {
    api.operator(lease,move|db|Ok(Json(json!({"pending":plugin_tools::pending_approval(db,&id).map_err(super::runs::failure)?})))).await
}
async fn decide(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<RunId>,
    request: Request,
) -> Result<Response> {
    let (key, body) = super::runs::body::<plugin_tools::ApproveRequest>(&api, request).await?;
    let result = api
        .operator(lease, move |db| {
            plugin_tools::decide_run(db, &id, &body, &key).map_err(super::runs::failure)
        })
        .await?;
    Ok(super::runs::accepted(result))
}

async fn agent(State(api): State<Api>, Path(name): Path<String>) -> Result<Json<Value>> {
    let cfg = api.0.config.as_ref().ok_or_else(unavailable)?.config();
    let entry = cfg.agents.get(&name).ok_or(ApiError(
        StatusCode::NOT_FOUND,
        "not_found",
        "No such agent",
    ))?;
    Ok(Json(profile(&name, entry)?))
}
async fn model(State(api): State<Api>, Path(name): Path<String>) -> Result<Json<Value>> {
    let cfg = api.0.config.as_ref().ok_or_else(unavailable)?.config();
    let entry = cfg.models.get(&name).ok_or(ApiError(
        StatusCode::NOT_FOUND,
        "not_found",
        "No such model",
    ))?;
    Ok(Json(profile(&name, entry)?))
}

async fn adjudicate(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<RunId>,
    request: Request,
) -> Result<Response> {
    let (key, body) =
        super::runs::body::<tenon_store::adjudication::Adjudication>(&api, request).await?;
    let result = api
        .operator(lease, move |db| {
            let auth = tenon_runtime::runs::Authority::local(db).map_err(super::runs::failure)?;
            db.adjudicate(&auth, &id, &body, &key)
                .map_err(super::runs::failure)
        })
        .await?;
    Ok((StatusCode::OK, Json(result)).into_response())
}
