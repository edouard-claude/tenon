use super::{PROTOCOL, SESSION};
use crate::{Error, Limits, RunService, Server, VERSION, server::Phase, wire};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use reqwest::Url;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tenon_core::PrincipalId;
use tokio::{
    sync::{Mutex as AsyncMutex, Semaphore, oneshot},
    time::Instant,
};

/// The operator retains this handle for revocation. The table stores only token digests.
#[derive(Clone, Default)]
pub struct HttpCredentials(Arc<RwLock<BTreeMap<[u8; 32], PrincipalId>>>);
impl HttpCredentials {
    pub fn grant(&self, token: &str, principal: PrincipalId) -> Result<(), Error> {
        if !(22..=512).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::InvalidConfig);
        }
        self.0
            .write()
            .map_err(|_| Error::Closed)?
            .insert(Sha256::digest(token.as_bytes()).into(), principal);
        Ok(())
    }
    pub fn revoke(&self, token: &str) -> Result<(), Error> {
        let key: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        self.0.write().map_err(|_| Error::Closed)?.remove(&key);
        Ok(())
    }
    fn principal(&self, key: &[u8; 32]) -> Option<PrincipalId> {
        self.0.read().ok()?.get(key).cloned()
    }
}

pub struct HttpConfig {
    pub public_origin: String,
    pub session_ttl: Duration,
    pub max_sessions: usize,
    pub max_concurrent_requests: usize,
    pub limits: Limits,
}

/// Supplied by the host authentication middleware on every request. Never deserialize this
/// extension from a transport field. Sessions bind to both the principal and credential.
#[derive(Clone)]
pub struct HostIdentity {
    pub principal: PrincipalId,
    pub credential: [u8; 32],
    pub can_write: bool,
}
struct Active {
    id: Value,
    stop: oneshot::Sender<()>,
}
struct Session<S> {
    credential: [u8; 32],
    owner: PrincipalId,
    expires: Instant,
    engine: Arc<AsyncMutex<(Phase, Server<S>)>>,
    used: Mutex<BTreeSet<[u8; 32]>>,
    active: Mutex<Option<Active>>,
}

struct Endpoint<S, F> {
    origin: String,
    host: String,
    credentials: Option<HttpCredentials>,
    factory: F,
    limits: Limits,
    ttl: Duration,
    max_sessions: usize,
    sessions: Mutex<BTreeMap<String, Arc<Session<S>>>>,
    capacity: Arc<Semaphore>,
    dispatch: Arc<Semaphore>,
}

/// Mount behind an authenticated TLS termination boundary when using a public HTTPS origin.
/// Plain HTTP origins are accepted only for explicit loopback service.
pub fn http_router<S, F>(
    config: HttpConfig,
    credentials: HttpCredentials,
    factory: F,
) -> Result<Router, Error>
where
    S: RunService + Send + 'static,
    F: Fn(&PrincipalId) -> Result<Server<S>, Error> + Send + Sync + 'static,
{
    endpoint(config, Some(credentials), move |id: &HostIdentity| {
        factory(&id.principal)
    })
}

/// Mount beneath the host's bearer/origin guard. A missing verified extension denies the request.
pub fn hosted_router<S, F>(config: HttpConfig, factory: F) -> Result<Router, Error>
where
    S: RunService + Send + 'static,
    F: Fn(&HostIdentity) -> Result<Server<S>, Error> + Send + Sync + 'static,
{
    endpoint(config, None, factory)
}
fn endpoint<S, F>(
    config: HttpConfig,
    credentials: Option<HttpCredentials>,
    factory: F,
) -> Result<Router, Error>
where
    S: RunService + Send + 'static,
    F: Fn(&HostIdentity) -> Result<Server<S>, Error> + Send + Sync + 'static,
{
    let origin = Url::parse(&config.public_origin).map_err(|_| Error::InvalidConfig)?;
    if !origin.username().is_empty()
        || origin.password().is_some()
        || origin.query().is_some()
        || origin.fragment().is_some()
        || origin.path() != "/"
        || (origin.scheme() != "https"
            && (origin.scheme() != "http"
                || !origin.host_str().is_some_and(tenon_network::loopback_host)))
        || config.max_sessions == 0
        || config.max_concurrent_requests == 0
        || config.max_concurrent_requests > Semaphore::MAX_PERMITS
        || config.session_ttl.is_zero()
        || Instant::now().checked_add(config.session_ttl).is_none()
    {
        return Err(Error::InvalidConfig);
    }
    let host = origin.host_str().ok_or(Error::InvalidConfig)?;
    let host = origin
        .port()
        .map(|p| format!("{host}:{p}"))
        .unwrap_or_else(|| host.into());
    let methods = if credentials.is_some() {
        any(route::<S, F>)
    } else {
        axum::routing::post(route::<S, F>).delete(route::<S, F>)
    };
    let state = Endpoint {
        origin: origin.origin().ascii_serialization(),
        host,
        credentials,
        factory,
        limits: config.limits.validate()?,
        ttl: config.session_ttl,
        max_sessions: config.max_sessions,
        sessions: Mutex::new(BTreeMap::new()),
        capacity: Arc::new(Semaphore::new(config.max_concurrent_requests)),
        dispatch: Arc::new(Semaphore::new(config.max_concurrent_requests)),
    };
    Ok(Router::new()
        .route("/mcp", methods)
        .with_state(Arc::new(state)))
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, StatusCode> {
    let mut values = headers.get_all(name).iter();
    let first = values
        .next()
        .map(|v| v.to_str().map_err(|_| StatusCode::BAD_REQUEST))
        .transpose()?;
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(first)
}
fn accepts(headers: &HeaderMap, media: &str) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|item| {
            let mut parts = item.split(';');
            parts
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case(media))
                && parts
                    .filter_map(|par| par.trim().strip_prefix("q="))
                    .all(|q| q.parse::<f32>().is_ok_and(|n| n > 0.0 && n <= 1.0))
        })
}

async fn route<S, F>(State(state): State<Arc<Endpoint<S, F>>>, request: Request) -> Response
where
    S: RunService + Send + 'static,
    F: Fn(&HostIdentity) -> Result<Server<S>, Error> + Send + Sync + 'static,
{
    let mut result = match handle(state, request).await {
        Ok(reply) => reply,
        Err(status) => status.into_response(),
    };
    result
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    result
        .headers_mut()
        .insert("x-content-type-options", "nosniff".parse().unwrap());
    if result.status() == StatusCode::UNAUTHORIZED {
        result
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
    }
    if result.status() == StatusCode::METHOD_NOT_ALLOWED {
        result
            .headers_mut()
            .insert(header::ALLOW, "POST, DELETE".parse().unwrap());
    }
    result
}

fn response(msg: Option<Value>, limits: Limits) -> Result<Response, StatusCode> {
    match msg {
        Some(value) => {
            let bytes = wire::encode(&value, limits.frame_bytes)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
        }
        None => Ok(StatusCode::ACCEPTED.into_response()),
    }
}

async fn handle<S, F>(
    state: Arc<Endpoint<S, F>>,
    request: Request<Body>,
) -> Result<Response, StatusCode>
where
    S: RunService + Send + 'static,
    F: Fn(&HostIdentity) -> Result<Server<S>, Error> + Send + Sync + 'static,
{
    let headers = request.headers();
    if !single(headers, "host")?.is_some_and(|host| host.eq_ignore_ascii_case(&state.host))
        || single(headers, "origin")?.is_some_and(|origin| origin != state.origin)
        || headers.contains_key(header::COOKIE)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let auth = single(headers, "authorization")?
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && !token.is_empty())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let key = Sha256::digest(auth.1.as_bytes()).into();
    let identity = match &state.credentials {
        Some(credentials) => HostIdentity {
            principal: credentials
                .principal(&key)
                .ok_or(StatusCode::UNAUTHORIZED)?,
            credential: key,
            can_write: true,
        },
        None => request
            .extensions()
            .get::<HostIdentity>()
            .filter(|id| id.credential == key)
            .cloned()
            .ok_or(StatusCode::UNAUTHORIZED)?,
    };
    let owner = identity.principal.clone();
    let session_id = single(headers, SESSION)?.map(str::to_owned);
    let version = single(headers, PROTOCOL)?;
    if version.is_some_and(|v| v != VERSION) || (session_id.is_some() && version != Some(VERSION)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let session = if let Some(id) = session_id.as_ref() {
        let mut sessions = state
            .sessions
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        sessions.retain(|_, s| s.expires > Instant::now());
        Some(
            sessions
                .get(id)
                .filter(|s| s.owner == owner && s.credential == key)
                .cloned()
                .ok_or(StatusCode::NOT_FOUND)?,
        )
    } else {
        None
    };
    if request.method() == Method::DELETE {
        let id = session_id.ok_or(StatusCode::BAD_REQUEST)?;
        state
            .sessions
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .remove(&id);
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    if request.method() != Method::POST {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    if !accepts(headers, "application/json") || !accepts(headers, "text/event-stream") {
        return Err(StatusCode::NOT_ACCEPTABLE);
    }
    if !single(headers, "content-type")?.is_some_and(|v| {
        v.split(';')
            .next()
            .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
    }) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let permit = state
        .capacity
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let bytes = tokio::time::timeout(
        state.limits.timeout,
        to_bytes(request.into_body(), state.limits.frame_bytes),
    )
    .await
    .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
    .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let msg = tenon_protocol::json::parse_strict(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    let method = msg["method"].as_str().ok_or(StatusCode::BAD_REQUEST)?;
    if msg["jsonrpc"] != "2.0"
        || msg.as_object().is_none_or(|o| {
            o.keys()
                .any(|k| !matches!(k.as_str(), "jsonrpc" | "id" | "method" | "params"))
        })
        || msg.get("params").is_some_and(|p| !p.is_object())
        || msg
            .get("id")
            .is_some_and(|id| !id.is_string() && !id.is_i64())
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    if state
        .credentials
        .as_ref()
        .is_some_and(|creds| creds.principal(&key).as_ref() != Some(&owner))
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if method == "initialize" {
        if session.is_some() || msg.get("id").is_none() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut server = (state.factory)(&identity).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let mut phase = Phase::Initial;
        let init_id: [u8; 32] = Sha256::digest(msg["id"].to_string().as_bytes()).into();
        let reply = server.handle(&mut phase, msg).await;
        let mut result = response(reply, state.limits)?;
        if matches!(phase, Phase::Negotiated) {
            let mut random = [0u8; 32];
            getrandom::fill(&mut random).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let id = format!("{:x}", Sha256::digest(random));
            let mut sessions = state
                .sessions
                .lock()
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            sessions.retain(|_, s| s.expires > Instant::now());
            if sessions.len() >= state.max_sessions {
                return Err(StatusCode::TOO_MANY_REQUESTS);
            }
            sessions.insert(
                id.clone(),
                Arc::new(Session {
                    owner,
                    credential: key,
                    expires: Instant::now() + state.ttl,
                    engine: Arc::new(AsyncMutex::new((phase, server))),
                    used: Mutex::new(BTreeSet::from([init_id])),
                    active: Mutex::new(None),
                }),
            );
            result.headers_mut().insert(
                SESSION,
                id.parse().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
            );
        }
        return Ok(result);
    }
    let session = session.ok_or(StatusCode::BAD_REQUEST)?;
    if session.expires <= Instant::now()
        || !state
            .sessions
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .get(session_id.as_ref().ok_or(StatusCode::BAD_REQUEST)?)
            .is_some_and(|s| Arc::ptr_eq(s, &session))
    {
        return Err(StatusCode::NOT_FOUND);
    }
    if method == "notifications/cancelled" && msg.get("id").is_none() {
        let mut active = session
            .active
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if active
            .as_ref()
            .is_some_and(|p| p.id == msg["params"]["requestId"])
            && let Some(pending) = active.take()
        {
            let _ = pending.stop.send(());
        }
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    let dispatch = state
        .dispatch
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let mut engine = session
        .engine
        .clone()
        .try_lock_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    if let Some(id) = msg.get("id") {
        let digest = Sha256::digest(id.to_string().as_bytes()).into();
        let mut used = session
            .used
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if used.len() >= state.limits.max_requests {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        if !used.insert(digest) {
            return response(
                Some(wire::fault(id.clone(), -32600, "Request id already used")),
                state.limits,
            );
        }
    }
    let (stop, cancel) = oneshot::channel();
    let cancellable = method == "tools/call" && msg.get("id").is_some();
    if cancellable {
        *session
            .active
            .lock()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)? = Some(Active {
            id: msg["id"].clone(),
            stop,
        });
    }
    let session_for_work = session.clone();
    // Detach operation lifetime from the caller's HTTP socket, including a client
    // disconnect after dispatch. Only explicit cancellation/expiry drops the wait.
    let timeout = state.limits.timeout;
    drop(permit);
    let task = tokio::spawn(async move {
        let _dispatch = dispatch;
        let (phase, server) = &mut *engine;
        let reply = tokio::select! {
            result=server.handle(phase,msg)=>Ok(result),
            _=tokio::time::sleep(timeout)=>Err(StatusCode::REQUEST_TIMEOUT),
            _=cancel, if cancellable=>Err(StatusCode::REQUEST_TIMEOUT),
            _=tokio::time::sleep_until(session_for_work.expires)=>Err(StatusCode::NOT_FOUND),
        };
        if cancellable {
            session_for_work
                .active
                .lock()
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .take();
        }
        reply
    });
    let reply = task
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    if state
        .credentials
        .as_ref()
        .is_some_and(|creds| creds.principal(&key).as_ref() != Some(&owner))
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let still_open = state
        .sessions
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .get(session_id.as_ref().unwrap())
        .is_some_and(|s| Arc::ptr_eq(s, &session) && s.expires > Instant::now());
    if !still_open {
        return Err(StatusCode::NOT_FOUND);
    }
    response(reply, state.limits)
}
