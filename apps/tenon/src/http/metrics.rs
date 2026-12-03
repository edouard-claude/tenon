use super::{
    Api, ApiError,
    browser_auth::Session,
    invalid,
    operator::{Page, encode_cursor},
    unavailable,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    routing::get,
};
use serde_json::{Value, json};
use tenon_core::RunId;
use tenon_runtime::{runs::Authority, telemetry};

pub(super) fn routes() -> Router<Api> {
    Router::new().route("/v1/runs/{id}/metrics", get(show))
}
async fn show(
    State(api): State<Api>,
    Path(id): Path<RunId>,
    lease: Option<Extension<Session>>,
    scoped: Option<Extension<crate::auth::tokens::Credential>>,
    Query(q): Query<Page>,
) -> Result<Json<Value>, ApiError> {
    if scoped.is_some() {
        return Err(super::denied());
    }
    let scope = format!("run-metrics/{}", id.as_str());
    let (limit, after) = q.bounds(&api, &scope)?;
    let cursor = after
        .as_deref()
        .map(serde_json::from_str::<telemetry::Cursor>)
        .transpose()
        .map_err(|_| invalid())?
        .unwrap_or_default();
    let signer = api.clone();
    api.operator(lease,move|db|{
        let auth=Authority::local(db).map_err(super::runs::failure)?;
        let run=db.run_view(&auth,&id).map_err(super::runs::failure)?;
        let page=telemetry::page(db,&id,cursor,limit as u8).map_err(|_|unavailable())?;
        let payload=serde_json::to_string(&page.cursor).map_err(|_|unavailable())?;
        let resume=encode_cursor(&signer,&scope,&payload);
        Ok(Json(json!({"schema_version":1,"run_id":id,"session_id":run.session_id,"through_seq":page.cursor.after,
            "items":page.items,"resume_cursor":resume,"next_cursor":page.more.then_some(&resume)})))
    }).await
}
