use axum::{
    Json, Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use tenon_core::PrincipalId;
use tenon_runtime::config::ConfigRevision;
use tenon_store::Store;
use tokio::{
    net::TcpListener,
    sync::{Semaphore, watch},
    task::JoinSet,
};

mod artifacts;
mod browser_auth;
mod contracts;
mod management;
mod mcp;
mod metrics;
mod operator;
mod runs;
mod scheduler;
mod settings;
mod socket;
mod tls;
mod web;
mod workflows;
mod workspaces;

const BODY_LIMIT: usize = 4 * 1024 * 1024;
const CONNECTION_LIMIT: usize = 32;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
struct Api(Arc<ServerState>);
struct ServerState {
    workspace_roots: Vec<tenon_store::workspaces::RemoteWorkspaceRoot>,
    live: tenon_runtime::worker::LiveText,
    home: std::path::PathBuf,
    store: Arc<Mutex<Store>>,
    port: u16,
    sessions: Mutex<browser_auth::Sessions>,
    principal: PrincipalId,
    token_hash: [u8; 32],
    scheme: &'static str,
    authority: String,
    localhost: Option<String>,
    body_limit: usize,
    db_slots: Arc<Semaphore>,
    stream_slots: Arc<Semaphore>,
    config: std::sync::RwLock<Option<Arc<ConfigRevision>>>,
}

struct ApiError(StatusCode, &'static str, &'static str);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response=(self.0,Json(json!({"code":self.1,"message":self.2,"request_id":format!("req_{}",ulid::Ulid::new())}))).into_response();
        if self.0 == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"tenon\""),
            );
        }
        if matches!(
            self.0,
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
        ) {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        }
        response
    }
}
fn invalid() -> ApiError {
    ApiError(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "Malformed request",
    )
}
fn unavailable() -> ApiError {
    ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "The runtime is busy or unavailable",
    )
}
fn unauthenticated() -> ApiError {
    ApiError(
        StatusCode::UNAUTHORIZED,
        "unauthenticated",
        "Authentication is required",
    )
}
fn denied() -> ApiError {
    ApiError(
        StatusCode::FORBIDDEN,
        "denied",
        "Host or Origin is outside the local service boundary",
    )
}

/// Reject ambiguous duplicates before using any authority or conditional header.
fn single<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Result<Option<&'a str>, ApiError> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .map(|v| v.to_str().map_err(|_| invalid()))
        .transpose()?;
    if values.next().is_some() {
        return Err(invalid());
    }
    Ok(value)
}

impl Api {
    fn config(&self) -> Option<Arc<ConfigRevision>> {
        self.0
            .config
            .read()
            .unwrap_or_else(|lock| lock.into_inner())
            .clone()
    }
    fn check_origin(&self, request: &Request) -> Result<(), ApiError> {
        let headers = request.headers();
        let host = single(headers, &header::HOST)?.ok_or_else(denied)?;
        if !host.eq_ignore_ascii_case(&self.0.authority)
            && !self
                .0
                .localhost
                .as_deref()
                .is_some_and(|local| host.eq_ignore_ascii_case(local))
        {
            return Err(denied());
        }
        if request
            .uri()
            .authority()
            .is_some_and(|a| !a.as_str().eq_ignore_ascii_case(host))
            || request
                .uri()
                .scheme_str()
                .is_some_and(|s| s != self.0.scheme)
        {
            return Err(denied());
        }
        if single(headers, &header::ORIGIN)?.is_some_and(|origin| {
            !origin.eq_ignore_ascii_case(&format!("{}://{host}", self.0.scheme))
        }) {
            return Err(denied());
        }
        Ok(())
    }
    async fn query<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Store) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        let permit = self
            .0
            .db_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| unavailable())?;
        let api = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut session = api.0.store.lock().map_err(|_| unavailable())?;
            op(&mut session)
        })
        .await
        .map_err(|_| unavailable())?
    }
}

async fn guard(State(api): State<Api>, mut req: Request, next: Next) -> Response {
    let api_path = req.uri().path().starts_with("/v1/");
    let asset = web::asset_path(req.uri().path());
    let path = req.uri().path();
    let localized_projection = path.starts_with("/runs/")
        && (path.ends_with("/recent-activity") || path.contains("/review-diff/"));
    let locale = web::request_locale(req.headers());
    let mut response = match api.authenticate(&mut req).await {
        Err(error) => error.into_response(),
        Ok(Some(redirect)) => redirect,
        Ok(None) => match tokio::time::timeout(REQUEST_TIMEOUT, async {
            if !api_path
                && !asset
                && let Err(err) = web::load_navigation(&api, &mut req).await
            {
                return err.into_response();
            }
            next.run(req).await
        })
        .await
        {
            Ok(response) => response,
            Err(_) => ApiError(
                StatusCode::REQUEST_TIMEOUT,
                "timeout",
                "Request exceeded its deadline",
            )
            .into_response(),
        },
    };
    // Axum path decoding and extractor failures can precede the handler.
    if api_path
        && response.status().is_client_error()
        && !response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/json")
    {
        let allow = response.headers().get(header::ALLOW).cloned();
        response = ApiError(
            response.status(),
            "invalid_request",
            "Request is not supported",
        )
        .into_response();
        if let Some(allow) = allow {
            response.headers_mut().insert(header::ALLOW, allow);
        }
    }
    if response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| {
            v.to_str().is_ok_and(|mime| {
                mime.starts_with("text/html")
                    || (localized_projection
                        && mime.starts_with("application/json")
                        && response.status().is_success())
            })
        })
    {
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_LANGUAGE,
            HeaderValue::from_static(locale.tag()),
        );
        headers.append(header::VARY, HeaderValue::from_static("Accept-Language"));
    }
    let immutable = asset && response.status().is_success();
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if immutable {
            "public, max-age=31536000, immutable"
        } else {
            "no-store"
        }),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'; style-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'"),
    );
    response
}

pub(super) fn serve(
    home: &Path,
    bind: Option<SocketAddr>,
    revision: Option<ConfigRevision>,
    mcp_tools: Vec<crate::runs::Enabled>,
    workspace_roots: Vec<std::path::PathBuf>,
) -> Result<(), (u8, String)> {
    let workspace_roots = workspace_roots
        .iter()
        .map(|path| tenon_store::workspaces::RemoteWorkspaceRoot::pin(path))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            (
                2,
                "workspace-root must identify an existing absolute directory".to_owned(),
            )
        })?;
    let path = match revision {
        Some(cfg) => cfg.path().to_owned(),
        None => tenon_runtime::settings::ensure_default(home).map_err(|e| (4, e.to_string()))?,
    };
    let mut store = Store::open(home).map_err(|e| (4, e.to_string()))?;
    tenon_runtime::settings::recover(&mut store, &path).map_err(|e| (4, e.to_string()))?;
    let revision = Some(Arc::new(
        ConfigRevision::load(&path).map_err(|e| (2, e.to_string()))?,
    ));
    let config = revision.as_ref().map(|r| r.config());
    let server = config.map(|c| &c.server);
    let tls = tls::load(server)?;
    let bind = match bind {
        Some(address) => address,
        None => server
            .and_then(|s| s.bind.as_deref())
            .unwrap_or("127.0.0.1:7337")
            .parse()
            .map_err(|_| (2, "invalid bind address".into()))?,
    };
    if tls.is_none() && !bind.ip().is_loopback() {
        return Err((2, "select a loopback bind address".into()));
    }
    let token = match std::env::var("TENON_API_TOKEN") {
        Ok(token) => token,
        Err(std::env::VarError::NotPresent) if home.join("auth/owner.token").is_file() => {
            crate::auth::owner(home)?
        }
        _ => {
            return Err((
                2,
                "run tenon init or set TENON_API_TOKEN to a random bearer credential".into(),
            ));
        }
    };
    if !(22..=512).contains(&token.len())
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
    {
        return Err((
            2,
            "TENON_API_TOKEN must contain 22 to 512 bearer-token characters".into(),
        ));
    }
    let token_hash = Sha256::digest(token.as_bytes()).into();
    drop(token);
    let body_limit = config
        .and_then(|c| c.limits.max_input_bytes)
        .map(|limit| BODY_LIMIT.min(limit as usize))
        .unwrap_or(BODY_LIMIT);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| (4, e.to_string()))?;
    runtime.block_on(async {
        let listener = TcpListener::bind(bind)
            .await
            .map_err(|e| (4, e.to_string()))?;
        let bound = listener.local_addr().map_err(|e| (4, e.to_string()))?;
        let (authority, localhost, scheme, origin) = if let Some(tls) = &tls {
            (tls.authority.clone(), None, "https", tls.origin.clone())
        } else {
            let authority = bound.to_string();
            let localhost = format!("localhost:{}", bound.port());
            let origin = server
                .and_then(|s| s.public_origin.as_deref())
                .map_or_else(|| format!("http://{authority}"), str::to_owned);
            if origin != format!("http://{authority}") && origin != format!("http://{localhost}") {
                return Err((
                    2,
                    "public_origin must correspond to the loopback listener".into(),
                ));
            }
            (authority, Some(localhost), "http", origin)
        };
        store.recover_now().map_err(|e| (4, e.to_string()))?;
        let principal = store.owner_id().map_err(|e| (4, e.to_string()))?;
        crate::auth::initialize(home, &principal)?;
        let store = Arc::new(Mutex::new(store));
        let api = Api(Arc::new(ServerState {
            workspace_roots,
            home: home.to_owned(),
            store,
            port: bound.port(),
            sessions: Mutex::default(),
            principal,
            token_hash,
            scheme,
            authority,
            localhost,
            body_limit,
            db_slots: Arc::new(Semaphore::new(8)),
            stream_slots: Arc::new(Semaphore::new(
                config
                    .and_then(|c| c.limits.max_streams)
                    .unwrap_or(8)
                    .clamp(1, 24) as usize,
            )),
            live: Default::default(),
            config: std::sync::RwLock::new(revision.clone()),
        }));
        let worker = revision.as_ref().map(|r| {
            tenon_runtime::worker::spawn_worker_with_updates(
                api.0.store.clone(),
                r.path().to_owned(),
                api.0.live.clone(),
            )
        });
        let mcp = mcp::routes(&api, &origin, mcp_tools)?;
        let (stop_scheduler, stopped) = watch::channel(false);
        let workflow_host = api.clone();
        let workflows = tenon_runtime::workflow_driver::spawn(
            api.0.store.clone(),
            move || workflow_host.config(),
            stopped.clone(),
        );
        let scheduler = scheduler::spawn(api.clone(), stopped);
        let journal = api.0.store.clone();
        let app = router(api, mcp);
        eprintln!("Listening on {origin}");
        let result = listen(listener, app, tls.map(|profile| profile.acceptor)).await;
        stop_scheduler.send_replace(true);
        let _ = scheduler.await;
        let _ = workflows.await;
        if let Some(worker) = worker {
            worker.abort();
            let _ = worker.await;
        }
        // Every worker is stopped. Fence outstanding attempts before releasing
        // the home so an observer never has to infer quiescence from process exit.
        tokio::task::spawn_blocking(move || {
            journal
                .lock()
                .map_err(|_| (4, "journal lock unavailable during shutdown".to_owned()))?
                .recover_now()
                .map_err(|e| (4, e.to_string()))
        })
        .await
        .map_err(|e| (4, e.to_string()))??;
        result.map_err(|e| (4, e.to_string()))
    })
}

#[cfg(test)]
mod approval_test;
#[cfg(test)]
mod sse_test;

fn router(api: Api, mcp: Router<Api>) -> Router {
    Router::new()
        .nest("/v1", mcp)
        .merge(web::routes())
        .merge(runs::router())
        .merge(operator::router())
        .merge(management::router())
        .merge(metrics::routes())
        .merge(contracts::routes())
        .merge(artifacts::routes())
        .merge(workspaces::router())
        .merge(settings::routes())
        .route("/v1/workflows", get(workflows::list))
        .route(
            "/v1/workflows/{name}",
            get(workflows::show).put(workflows::put_definition),
        )
        .route(
            "/v1/workflows/{name}/layout",
            get(workflows::layout).put(workflows::put_layout),
        )
        .fallback(|| async { ApiError(StatusCode::NOT_FOUND, "not_found", "Unknown resource") })
        .layer(middleware::from_fn_with_state(api.clone(), guard))
        .with_state(api)
}

async fn listen(
    listener: TcpListener,
    app: Router,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> std::io::Result<()> {
    let (shutdown, stop) = watch::channel(false);
    let mut tasks = JoinSet::new();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    loop {
        tokio::select! {
            _=&mut interrupt=>break,
            _=term.recv()=>break,
            Some(_)=tasks.join_next(),if !tasks.is_empty()=>{},
            result=listener.accept(),if tasks.len()<CONNECTION_LIMIT=>{
                let (socket,_)=result?;
                let stop=stop.clone();
                let app=app.clone();let tls=tls.clone();
                tasks.spawn(async move{
                    if let Some(tls)=tls{
                        if let Ok(Ok(socket))=tokio::time::timeout(Duration::from_secs(5),tls.accept(socket)).await {
                            serve_socket(socket,app,stop).await;
                        }
                    }else{ serve_socket(socket,app,stop).await; }
                });
            }
        }
    }
    drop(listener);
    let _ = shutdown.send(true);
    while tasks.join_next().await.is_some() {}
    Ok(())
}

async fn json_mutation(
    request: Request,
    limit: usize,
) -> Result<(String, axum::body::Bytes), ApiError> {
    use axum::body::to_bytes;
    use std::error::Error;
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

    if single(request.headers(), &header::CONTENT_LENGTH)?
        .and_then(|s| s.parse::<u64>().ok())
        .is_some_and(|size| size > limit as u64)
    {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "Request body exceeds the configured limit",
        ));
    }
    let bytes = to_bytes(request.into_body(), limit)
        .await
        .map_err(|error| {
            if error
                .source()
                .is_some_and(|e| e.is::<http_body_util::LengthLimitError>())
            {
                ApiError(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "too_large",
                    "Request body exceeds the configured limit",
                )
            } else {
                invalid()
            }
        })?;
    Ok((key, bytes))
}

async fn serve_socket<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    socket: S,
    app: Router,
    mut stop: watch::Receiver<bool>,
) {
    let service = TowerToHyperService::new(app);
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10))
        .max_headers(64)
        .max_buf_size(32768);
    let connection =
        builder.serve_connection(TokioIo::new(socket::BoundedWriter::new(socket)), service);
    tokio::pin!(connection);
    tokio::select! {
        _=&mut connection=>{},
        _=tokio::time::sleep(Duration::from_secs(60))=>{},
        _=stop.changed()=>{
            connection.as_mut().graceful_shutdown();
            let _=tokio::time::timeout(REQUEST_TIMEOUT,&mut connection).await;
        }
    }
}
