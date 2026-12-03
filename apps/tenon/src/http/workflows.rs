use super::{Api, ApiError, invalid, single, unavailable};
use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{Path, Query, Request, State, rejection::QueryRejection},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::error::Error;
use tenon_store::definitions::{DefinitionError, WorkflowResource};

type Result<T> = std::result::Result<T, ApiError>;

pub(super) fn failure(error: DefinitionError) -> ApiError {
    match error {
        DefinitionError::Size => too_large(),
        DefinitionError::IdempotencyConflict => ApiError(
            StatusCode::CONFLICT,
            "idempotency_conflict",
            "The key already identifies another request",
        ),
        DefinitionError::NotFound => ApiError(
            StatusCode::NOT_FOUND,
            "not_found",
            "Workflow or revision not found",
        ),
        DefinitionError::Precondition => ApiError(
            StatusCode::PRECONDITION_FAILED,
            "precondition_failed",
            "The resource has a different revision",
        ),
        DefinitionError::WorkflowChanged => ApiError(
            StatusCode::CONFLICT,
            "workflow_changed",
            "The layout references a different workflow revision",
        ),
        DefinitionError::Json(_) | DefinitionError::Limit => invalid(),
        DefinitionError::Graph(_)
        | DefinitionError::Position(_)
        | DefinitionError::Schema(_)
        | DefinitionError::NameMismatch => ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_definition",
            "Definition violates the workflow or layout contract",
        ),
        DefinitionError::Sql(_) => ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "store_error",
            "The runtime could not complete the operation",
        ),
    }
}
pub(super) fn too_large() -> ApiError {
    ApiError(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
        "Request body exceeds the configured limit",
    )
}
fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}
pub(super) fn check_name(name: &str) -> Result<()> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(invalid())
    }
}
fn snapshot(status: StatusCode, etag: &str, body: impl Serialize) -> Result<Response> {
    let etag = HeaderValue::from_str(&format!("\"{etag}\"")).map_err(|_| unavailable())?;
    let mut response = (status, Json(body)).into_response();
    response.headers_mut().insert(header::ETAG, etag);
    Ok(response)
}
pub(super) async fn show(State(api): State<Api>, Path(name): Path<String>) -> Result<Response> {
    check_name(&name)?;
    api.query(move |db| {
        let view = db.workflow(&name, None).map_err(failure)?;
        snapshot(StatusCode::OK, &view.revision, &view)
    })
    .await
}
pub(super) async fn layout(State(api): State<Api>, Path(name): Path<String>) -> Result<Response> {
    check_name(&name)?;
    api.query(move |db| {
        let view = db.workflow_layout(&name).map_err(failure)?;
        snapshot(StatusCode::OK, &view.revision, view.definition)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListQuery {
    limit: Option<u8>,
    cursor: Option<String>,
}

fn cursor_mac(api: &Api, name: &str) -> Hmac<Sha256> {
    let mut mac = Hmac::new_from_slice(&api.0.token_hash).expect("HMAC accepts a 32-byte key");
    mac.update(b"tenon/workflows/cursor/v1\0");
    mac.update(api.0.principal.as_str().as_bytes());
    mac.update(&[0]);
    mac.update(name.as_bytes());
    mac
}
fn encode_cursor(api: &Api, name: &str) -> String {
    let mut bytes = name.as_bytes().to_vec();
    bytes.extend_from_slice(&cursor_mac(api, name).finalize().into_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}
fn decode_cursor(api: &Api, cursor: &str) -> Result<String> {
    if cursor.len() > 512 {
        return Err(invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
    let split = bytes.len().checked_sub(32).ok_or_else(invalid)?;
    let (data, tag) = bytes.split_at(split);
    let name = std::str::from_utf8(data).map_err(|_| invalid())?;
    check_name(name)?;
    cursor_mac(api, name)
        .verify_slice(tag)
        .map_err(|_| invalid())?;
    Ok(name.into())
}

pub(super) async fn list(
    State(api): State<Api>,
    query: std::result::Result<Query<ListQuery>, QueryRejection>,
) -> Result<Response> {
    let Query(query) = query.map_err(|_| invalid())?;
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(invalid());
    }
    let mut after = query
        .cursor
        .as_deref()
        .map(|cursor| decode_cursor(&api, cursor))
        .transpose()?;
    let signer = api.clone();
    api.query(move |db| {
        // Bound response size even for pages containing multi-megabyte definitions.
        let mut bytes = br#"{"items":["#.to_vec();
        let mut next = None;
        for i in 0..limit {
            let page = db.workflows(after.as_deref(), 1).map_err(failure)?;
            let Some(item) = page.items.first() else {
                break;
            };
            let item_bytes = serde_json::to_vec(item).map_err(|_| unavailable())?;
            if i > 0 && bytes.len() + item_bytes.len() > super::BODY_LIMIT {
                break;
            }
            if i > 0 {
                bytes.push(b',');
            }
            bytes.extend_from_slice(&item_bytes);
            after = page.next_cursor;
            next = after.as_deref().map(|name| encode_cursor(&signer, name));
            if after.is_none() {
                break;
            }
        }
        bytes.push(b']');
        if let Some(cursor) = next {
            bytes.extend_from_slice(br#","next_cursor":"#);
            serde_json::to_writer(&mut bytes, &cursor).map_err(|_| unavailable())?;
        }
        bytes.push(b'}');
        Ok((
            [(header::CONTENT_TYPE, "application/json")],
            Body::from(bytes),
        )
            .into_response())
    })
    .await
}

pub(super) async fn put_definition(
    State(api): State<Api>,
    Path(name): Path<String>,
    request: Request,
) -> Result<Response> {
    put(api, name, WorkflowResource::Definition, request).await
}
pub(super) async fn put_layout(
    State(api): State<Api>,
    Path(name): Path<String>,
    request: Request,
) -> Result<Response> {
    put(api, name, WorkflowResource::Layout, request).await
}
fn precondition(headers: &HeaderMap, layout: bool) -> Result<Option<String>> {
    let current = single(headers, &header::IF_MATCH)?;
    let absent = single(headers, &header::IF_NONE_MATCH)?;
    match (current, absent) {
        (None, None) => Err(ApiError(
            StatusCode::PRECONDITION_REQUIRED,
            "precondition_required",
            "Supply a resource revision or creation precondition",
        )),
        (None, Some("*")) if !layout => Ok(None),
        (Some(tag), None) => {
            let digest = tag
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .ok_or_else(invalid)?;
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            {
                return Err(invalid());
            }
            Ok(Some(digest.into()))
        }
        _ => Err(invalid()),
    }
}
async fn put(
    api: Api,
    name: String,
    resource: WorkflowResource,
    request: Request,
) -> Result<Response> {
    check_name(&name)?;
    let is_layout = matches!(resource, WorkflowResource::Layout);
    let expected = precondition(request.headers(), is_layout)?;
    let key = single(
        request.headers(),
        &HeaderName::from_static("idempotency-key"),
    )?
    .ok_or_else(invalid)?;
    if !(22..=128).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_graphic() && b != b',') {
        return Err(invalid());
    }
    let key = key.to_owned();
    let ty = single(request.headers(), &header::CONTENT_TYPE)?.unwrap_or("");
    if !ty
        .split(';')
        .next()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
    {
        return Err(ApiError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "content_type",
            "Use application/json",
        ));
    }
    let limit = api.0.body_limit;
    if single(request.headers(), &header::CONTENT_LENGTH)?
        .and_then(|s| s.parse::<u64>().ok())
        .is_some_and(|size| size > limit as u64)
    {
        return Err(too_large());
    }
    let lease = request
        .extensions()
        .get::<super::browser_auth::Session>()
        .cloned();
    let bytes = to_bytes(request.into_body(), limit)
        .await
        .map_err(|error| {
            if error
                .source()
                .is_some_and(|e| e.is::<http_body_util::LengthLimitError>())
            {
                too_large()
            } else {
                invalid()
            }
        })?;
    let principal = api.0.principal.clone();
    let auth = api.clone();
    api.query(move |db| {
        if let Some(lease) = lease {
            auth.require_current(&lease, &lease.csrf)?;
        }
        let reply = db
            .put_workflow_resource(
                &principal,
                &name,
                resource,
                &key,
                expected.as_deref(),
                &bytes,
            )
            .map_err(failure)?;
        let body = if is_layout {
            reply.body.get("definition").ok_or_else(unavailable)?
        } else {
            &reply.body
        };
        snapshot(
            StatusCode::from_u16(reply.status).map_err(|_| unavailable())?,
            &reply.etag,
            body,
        )
    })
    .await
}
