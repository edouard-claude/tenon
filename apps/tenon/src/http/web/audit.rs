use super::{
    After, Api, Extension, Index, Query, Response, Result, Router, Row, RunId, Session, State, get,
    html, invalid, page, unavailable,
};

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/audit", get(audit))
        .route("/approvals", get(approvals))
}
async fn audit(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Query(q): Query<After>,
) -> Result<Response> {
    let cursor = q
        .after
        .map(|s| s.parse::<u64>())
        .transpose()
        .map_err(|_| invalid())?
        .unwrap_or(0);
    if cursor > i64::MAX as u64 {
        return Err(invalid());
    }
    let mut events = api
        .operator(Some(Extension(session.clone())), move |db| {
            db.audit_page(cursor, 51).map_err(|_| unavailable())
        })
        .await?;
    let next = if events.len() == 51 {
        events.pop();
        format!(
            "/audit?after={}",
            events[49]["id"].as_str().ok_or_else(unavailable)?
        )
    } else {
        String::new()
    };
    let items = events
        .into_iter()
        .map(|event| {
            let field = |key: &str| event[key].as_str().ok_or_else(unavailable);
            let id = field("run_id")?;
            let seq: u64 = field("seq")?.parse().map_err(|_| unavailable())?;
            Ok(Row {
                name: format!("{} · {}", field("kind")?, id),
                detail: format!("{} · sequence {}", field("at")?, seq),
                url: format!("/runs/{id}?after={}", seq.saturating_sub(1)),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    html(&Index {
        page: page("Audit log", "audit", &session.csrf),
        empty: "No journal events.",
        items,
        next,
    })
}
async fn approvals(
    State(api): State<Api>,
    Extension(session): Extension<Session>,
    Query(q): Query<After>,
) -> Result<Response> {
    let after = q
        .after
        .map(|s| s.parse::<RunId>())
        .transpose()
        .map_err(|_| invalid())?;
    let mut ids = api
        .operator(Some(Extension(session.clone())), move |db| {
            db.runs_awaiting_approval(after.as_ref(), 51)
                .map_err(|_| unavailable())
        })
        .await?;
    let next = if ids.len() == 51 {
        ids.pop();
        format!("/approvals?after={}", ids[49].as_str())
    } else {
        String::new()
    };
    let items = ids
        .into_iter()
        .map(|id| Row {
            name: id.as_str().to_owned(),
            url: format!("/runs/{}", id.as_str()),
            detail: String::new(),
        })
        .collect();
    html(&Index {
        page: page("Pending approvals", "approvals", &session.csrf),
        empty: "No runs are awaiting approval.",
        items,
        next,
    })
}
