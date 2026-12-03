use super::{
    Api, ApiError,
    browser_auth::Session,
    json_mutation,
    operator::{Page, encode_cursor},
    unavailable,
    workflows::{check_name, precondition, snapshot},
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::StatusCode,
    response::Response,
    routing::get,
};
use serde_json::{Value, json};
use tenon_store::resources::ResourceError;
type Result<T> = std::result::Result<T, ApiError>;

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/v1/contracts", get(list))
        .route("/v1/contracts/{name}", get(show).put(put))
}
pub(super) fn failure(e: ResourceError) -> ApiError {
    match e {
        ResourceError::Precondition => ApiError(
            StatusCode::PRECONDITION_FAILED,
            "precondition_failed",
            "The resource revision changed",
        ),
        ResourceError::Run(e) => super::runs::failure(e),
        _ => unavailable(),
    }
}
async fn list(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Query(q): Query<Page>,
) -> Result<Json<Value>> {
    let (limit, after) = q.bounds(&api, "contracts")?;
    let signer = api.clone();
    api.operator(lease, move |db| {
        let names = db
            .contract_names(after.as_deref().unwrap_or(""), (limit + 1) as u8)
            .map_err(failure)?;
        let mut bytes = 0;
        let mut items = Vec::new();
        let mut last = None;
        for name in &names {
            let v = db.named_contract(name).map_err(failure)?;
            let n = serde_json::to_vec(&v).map_err(|_| unavailable())?.len();
            if items.len() == limit || (!items.is_empty() && bytes + n > super::BODY_LIMIT) {
                break;
            }
            items.push(v);
            bytes += n;
            last = Some(name);
        }
        let more = items.len() < names.len();
        let mut reply = json!({"items":items});
        if more && let Some(last) = last {
            reply["next_cursor"] = json!(encode_cursor(&signer, "contracts", last));
        }
        Ok(Json(reply))
    })
    .await
}
async fn show(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path(name): Path<String>,
) -> Result<Response> {
    check_name(&name)?;
    api.operator(lease, move |db| {
        let v = db.named_contract(&name).map_err(failure)?;
        snapshot(
            StatusCode::OK,
            v["revision"].as_str().ok_or_else(unavailable)?,
            &v,
        )
    })
    .await
}
async fn put(State(api): State<Api>, Path(name): Path<String>, req: Request) -> Result<Response> {
    check_name(&name)?;
    let lease = req.extensions().get::<Session>().cloned().map(Extension);
    let expected = precondition(req.headers(), false)?;
    let (key, bytes) = json_mutation(req, api.0.body_limit).await?;
    api.operator(lease, move |db| {
        let rev = tenon_runtime::contracts::publish_with_registered_rules(db, &bytes)
            .map_err(verifier_failure)?;
        let v = db
            .bind_contract(&name, &rev, expected.as_deref(), &key)
            .map_err(failure)?;
        snapshot(StatusCode::OK, &rev, &v)
    })
    .await
}
pub(super) fn verifier_failure(error: tenon_runtime::contracts::Error) -> ApiError {
    use tenon_runtime::contracts::Error;
    match error {
        Error::Store(tenon_store::Error::ArtifactNotFound) => ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "verifier_unavailable",
            "Install the pinned verifier rules first",
        ),
        Error::Store(_) => unavailable(),
        _ => ApiError(
            StatusCode::BAD_REQUEST,
            "invalid_contract",
            "Check the contract fields, criteria and pinned verifier revision.",
        ),
    }
}
