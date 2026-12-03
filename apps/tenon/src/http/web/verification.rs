use super::{
    Api, ApiError, Page, Result, Session, form, html, invalid, not_found, page, unavailable,
};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{Path, Request, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use tenon_core::{Counter, RunId, SessionId};
use tenon_runtime::workflow::{
    Error,
    verify::{Check, decide, evidence},
};

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/runs/{id}/verification/decision", post(submit))
        .route("/runs/{id}/verification/evidence", get(report))
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Verify,
    Correct,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    csrf: String,
    generation: Counter,
    expected_seq: Counter,
    node: String,
    ordinal: u8,
    checkpoint: String,
    action: Action,
    candidate: Option<String>,
    session_id: Option<SessionId>,
}
fn stale() -> ApiError {
    ApiError(
        StatusCode::CONFLICT,
        "stale_verification",
        "This verification checkpoint changed. Reload the inspector.",
    )
}
fn failure(e: Error) -> ApiError {
    match e {
        Error::Stale => stale(),
        Error::Denied => super::super::denied(),
        Error::Limit => super::super::workflows::too_large(),
        _ => unavailable(),
    }
}
async fn submit(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<RunId>,
    req: Request,
) -> Result<Response> {
    let d: Decision = form(req, 3 * (64 << 10) + 4096).await?;
    api.require_current(&session, &d.csrf)?;
    super::super::workflows::check_name(&d.node)?;
    if d.checkpoint.len() != 64
        || !d
            .checkpoint
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return Err(invalid());
    }
    let candidate = match (d.action, d.candidate) {
        (Action::Verify, None) => None,
        (Action::Correct, Some(raw)) if raw.len() <= 64 << 10 => {
            Some(tenon_protocol::json::parse_strict(raw.as_bytes()).map_err(|_| invalid())?)
        }
        (Action::Correct, Some(_)) => return Err(super::super::workflows::too_large()),
        _ => return Err(invalid()),
    };
    let back = match &d.session_id {
        Some(sid) => format!("/sessions/{}?run={}", sid.as_str(), id.as_str()),
        None => format!("/runs/{}", id.as_str()),
    };
    let result = api
        .operator(Some(Extension(session.clone())), move |db| {
            if let Some(sid) = d.session_id {
                let auth = tenon_runtime::runs::Authority::local(db)
                    .map_err(super::super::runs::failure)?;
                if db
                    .run_view(&auth, &id)
                    .map_err(super::super::runs::failure)?
                    .session_id
                    != sid
                {
                    return Err(not_found());
                }
            }
            let p = db.run_projection(&id).map_err(|_| unavailable())?;
            if p.state.is_none() {
                return Err(not_found());
            }
            if p.last_seq != d.expected_seq {
                return Err(stale());
            }
            decide(
                db,
                Check {
                    run: &id,
                    node: &d.node,
                    generation: d.generation,
                    ordinal: d.ordinal,
                    checkpoint: &d.checkpoint,
                },
                candidate,
            )
            .map_err(failure)
        })
        .await;
    match result {
        Ok(()) => Ok(Redirect::to(&back).into_response()),
        Err(e) => super::live::present(e, &session, &back),
    }
}

#[derive(Template)]
#[template(path = "verification-evidence.html")]
struct Evidence<'a> {
    page: Page<'a>,
    run: String,
    report: String,
    proofs: String,
}
async fn report(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Path(id): Path<RunId>,
) -> Result<Response> {
    let run = id.as_str().to_owned();
    let data = api
        .operator(Some(Extension(session.clone())), move |db| {
            if !db.has_verification_report(&id).map_err(|_| unavailable())? {
                return Err(not_found());
            }
            evidence(db, &id).map_err(failure)
        })
        .await?;
    html(&Evidence {
        page: page(
            session
                .navigation
                .locale
                .text("Verification evidence", "Preuves de vérification"),
            "runs",
            &session,
        ),
        run,
        report: serde_json::to_string_pretty(&data["report"]).map_err(|_| unavailable())?,
        proofs: serde_json::to_string_pretty(&data["evidence"]).map_err(|_| unavailable())?,
    })
}
