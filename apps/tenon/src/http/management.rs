use super::{
    Api, ApiError,
    browser_auth::Session,
    invalid, json_mutation,
    operator::{Page, encode_cursor, page},
    unavailable,
    web::schedules::failure,
    workflows::{precondition, snapshot},
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::{StatusCode, header},
    response::Response,
    routing::get,
};
use serde_json::{Value, json};
use tenon_core::ScheduleId;
use tenon_store::schedules::ScheduleDefinition;

type Result<T> = std::result::Result<T, ApiError>;

pub(super) fn router() -> Router<Api> {
    Router::new()
        .route("/v1/workflows/{name}/run", axum::routing::post(launch))
        .route("/v1/runs/{id}/inspect", get(inspect))
        .route("/v1/doctor", get(doctor))
        .route("/v1/audit", get(audit))
        .route("/v1/schedules", get(list).post(create))
        .route("/v1/schedules/{id}", get(show).put(replace))
}
async fn doctor(State(api): State<Api>, lease: Option<Extension<Session>>) -> Result<Json<Value>> {
    let config = api.config();
    api.operator(lease, move |db| {
        db.verify_projections().map_err(|_| unavailable())?;
        Ok(Json(tenon_runtime::diagnostics::report(config.as_deref())))
    })
    .await
}

async fn audit(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Query(q): Query<Page>,
) -> Result<Json<Value>> {
    let (limit, cursor) = q.bounds(&api, "audit")?;
    let cursor = cursor
        .map(|v| v.parse::<u64>().map_err(|_| invalid()))
        .transpose()?
        .unwrap_or(0);
    let items = api
        .operator(lease, move |db| {
            db.audit_page(cursor, limit + 1).map_err(|_| unavailable())
        })
        .await?;
    Ok(page(&api, "audit", items, limit))
}

async fn list(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Query(q): Query<Page>,
) -> Result<Json<Value>> {
    let (limit, after) = q.bounds(&api, "schedules")?;
    let signer = api.clone();
    api.operator(lease, move |db| {
        let mut items = Vec::new();
        let mut cursor = after;
        let mut bytes = 0;
        while items.len() < limit {
            let mut batch = db.schedules(cursor.as_deref(), 1).map_err(failure)?;
            let Some(view) = batch.items.pop() else {
                cursor = None;
                break;
            };
            let body = serde_json::to_value(&view).map_err(|_| unavailable())?;
            let size = serde_json::to_vec(&body).map_err(|_| unavailable())?.len();
            if !items.is_empty() && bytes + size > super::BODY_LIMIT {
                break;
            }
            items.push(body);
            bytes += size;
            cursor = batch.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let mut reply = json!({"items":items});
        if let Some(last) = cursor {
            reply["next_cursor"] = json!(encode_cursor(&signer, "schedules", &last));
        }
        Ok(Json(reply))
    })
    .await
}

async fn show(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(id): Path<String>,
) -> Result<Response> {
    let id = id.parse::<ScheduleId>().map_err(|_| invalid())?;
    api.operator(lease, move |db| {
        let view = db.schedule(&id).map_err(failure)?;
        snapshot(StatusCode::OK, &view.revision, &view)
    })
    .await
}

async fn create(State(api): State<Api>, req: Request) -> Result<Response> {
    if req.headers().contains_key(header::IF_MATCH)
        || req.headers().contains_key(header::IF_NONE_MATCH)
    {
        return Err(invalid());
    }
    mutate(api, None, req).await
}
async fn replace(State(api): State<Api>, Path(id): Path<String>, req: Request) -> Result<Response> {
    let id = id.parse().map_err(|_| invalid())?;
    let expected = precondition(req.headers(), true)?.ok_or_else(invalid)?;
    mutate(api, Some((id, expected)), req).await
}
async fn mutate(api: Api, replace: Option<(ScheduleId, String)>, req: Request) -> Result<Response> {
    let lease = req.extensions().get::<Session>().cloned().map(Extension);
    let (key, bytes) = json_mutation(req, api.0.body_limit).await?;
    let definition = ScheduleDefinition::parse(&bytes).map_err(failure)?;
    api.operator(lease, move |db| {
        let status = if replace.is_some() {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        };
        let body = db
            .mutate_schedule(
                replace.as_ref().map(|(id, r)| (id, r.as_str())),
                &key,
                &definition,
                std::time::SystemTime::now().into(),
            )
            .map_err(|e| match e {
                tenon_store::schedules::ScheduleStoreError::Precondition => ApiError(
                    StatusCode::PRECONDITION_FAILED,
                    "precondition_failed",
                    "The schedule revision has changed",
                ),
                e => failure(e),
            })?;
        snapshot(
            status,
            body["revision"].as_str().ok_or_else(unavailable)?,
            &body,
        )
    })
    .await
}

async fn launch(
    State(api): State<Api>,
    Path(name): Path<String>,
    req: Request,
) -> Result<Response> {
    super::workflows::check_name(&name)?;
    let lease = req.extensions().get::<Session>().cloned().map(Extension);
    let (key, body) = json_mutation(req, api.0.body_limit).await?;
    let raw = tenon_protocol::json::parse_strict(&body).map_err(|_| invalid())?;
    let request = serde_json::from_value(raw).map_err(|_| invalid())?;
    let host = api.clone();
    let view = api
        .operator(lease, move |db| {
            tenon_runtime::workflow::admit_in_session(
                db,
                &name,
                request,
                &key,
                host.config().as_deref(),
            )
            .map_err(|e| match e {
                tenon_runtime::workflow::Error::Run(e) => super::runs::failure(e),
                tenon_runtime::workflow::Error::Definition(e) => super::workflows::failure(e),
                tenon_runtime::workflow::Error::Denied => super::denied(),
                tenon_runtime::workflow::Error::Store(_) => unavailable(),
                _ => invalid(),
            })
        })
        .await?;
    Ok(super::runs::accepted(view))
}

async fn inspect(
    State(api): State<Api>,
    Path(id): Path<tenon_core::RunId>,
    lease: Option<Extension<Session>>,
) -> Result<Json<Value>> {
    api.operator(lease,move|db|{
        let scope=tenon_runtime::runs::Authority::local(db).map_err(super::runs::failure)?;
        let view=db.run_view(&scope,&id).map_err(super::runs::failure)?;
        let admission=db.events_after(&id,tenon_core::Counter::default(),1).map_err(|_|unavailable())?.pop().ok_or_else(unavailable)?;
        Ok(Json(json!({"run":view,"pinned_revisions":admission.data.get("pinned_revisions"),"admitted_at":admission.at})))
    }).await
}
