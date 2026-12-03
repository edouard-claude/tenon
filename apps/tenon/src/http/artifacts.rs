use super::{Api, ApiError, browser_auth::Session, invalid, unavailable};
use axum::{
    Extension, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use tenon_core::{Counter, RunId};
use tenon_protocol::Event;

pub(super) fn routes() -> Router<Api> {
    Router::new().route(
        "/v1/runs/{id}/events/{seq}/artifacts/{digest}",
        get(download),
    )
}

/// Only expose explicit artifact references in protocol records. User text and
/// arbitrary JSON fields containing a digest cannot grant access to another blob.
pub(super) fn references(event: &Event) -> Vec<(&'static str, String)> {
    let fields: &[&'static str] = match event.kind.as_str() {
        "effect.transition" => &["receipt_ref"],
        "message.finalized" => &["content_ref"],
        "node.transition" => &["output_ref"],
        "verification.result" => &["candidate_ref"],
        "workspace.checkpoint" => &["checkpoint", "source_checkpoint"],
        _ => &[],
    };
    fields
        .iter()
        .filter_map(|&field| {
            let digest = event.data.get(field)?.as_str()?;
            valid(digest).then(|| (field, digest.to_owned()))
        })
        .collect()
}
fn valid(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn missing() -> ApiError {
    ApiError(
        StatusCode::NOT_FOUND,
        "not_found",
        "No matching event artifact",
    )
}
async fn download(
    State(api): State<Api>,
    lease: Option<Extension<Session>>,
    Path((id, seq, digest)): Path<(RunId, Counter, String)>,
) -> Result<Response, ApiError> {
    if !valid(&digest) {
        return Err(invalid());
    }
    let after = seq.previous().ok_or_else(invalid)?;
    api.operator(lease, move |db| {
        let event = db
            .events_after(&id, after, 1)
            .map_err(|_| unavailable())?
            .pop()
            .ok_or_else(missing)?;
        if event.seq != seq || !references(&event).iter().any(|(_, r)| r == &digest) {
            return Err(missing());
        }
        let bytes = db
            .read_artifact_with_limit(&digest, 8 << 20)
            .map_err(|e| match e {
                tenon_store::Error::ArtifactNotFound => missing(),
                _ => unavailable(),
            })?
            .ok_or(ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "artifact_too_large",
                "Artifact exceeds the 8 MiB download limit",
            ))?;
        Ok((
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{digest}\""),
                ),
            ],
            bytes,
        )
            .into_response())
    })
    .await
}
