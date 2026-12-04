use super::*;
use axum::body::{Body, to_bytes};
use axum::http::Method;
use std::path::PathBuf;
use tenon_runtime::plugin_tools::{self, Proposal};
use tower::ServiceExt;

const HOST: &str = "127.0.0.1:7337";
const ORIGIN: &str = "http://127.0.0.1:7337";
async fn send(
    app: &Router,
    method: Method,
    path: &str,
    cookie: &str,
    data: &[(&str, &str)],
) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(serde_urlencoded::to_string(data).unwrap()))
        .unwrap();
    let (parts, body) = app.clone().oneshot(request).await.unwrap().into_parts();
    let bytes = to_bytes(body, BODY_LIMIT).await.unwrap();
    (
        parts.status,
        parts.headers,
        String::from_utf8(bytes.to_vec()).unwrap(),
    )
}
fn field<'a>(page: &'a str, name: &str) -> &'a str {
    page.split_once(&format!("name=\"{name}\" value=\""))
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
}
#[tokio::test]
async fn pending_plugin_decisions_bind_the_visible_seal_and_sequence() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let principal = store.owner_id().unwrap();
    crate::auth::initialize(home.path(), &principal).unwrap();
    let workspace = store.register_workspace(workspace.path(), "form").unwrap();
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/echo");
    crate::plugins::execute(&mut store, crate::plugins::Command::Install { directory }).unwrap();
    let revision = store.plugin_revision("echo", None).unwrap().revision;
    store.set_plugin_active("echo", &revision, true).unwrap();
    let proposal = plugin_tools::prepare(
        &mut store,
        Proposal {
            workspace: &workspace.id,
            plugin: "echo",
            revision: &revision,
            operation: "echo",
            input: br#"{"message":"<test>"}"#,
            ttl_seconds: 120,
        },
    )
    .unwrap();
    let id = proposal["effect"]["run_id"].as_str().unwrap();
    let path = format!("/runs/{id}");
    let api = Api(Arc::new(ServerState {
        workspace_roots: vec![],
        live: Default::default(),
        home: home.path().into(),
        store: Arc::new(Mutex::new(store)),
        port: 7337,
        sessions: Mutex::default(),
        principal,
        token_hash: [0; 32],
        authority: HOST.into(),
        scheme: "http",
        localhost: Some("localhost:7337".into()),
        body_limit: BODY_LIMIT,
        db_slots: Arc::new(Semaphore::new(8)),
        stream_slots: Arc::new(Semaphore::new(2)),
        config: Default::default(),
    }));
    let app = router(api, axum::Router::new());
    let (_, headers, login) = send(&app, Method::GET, "/login", "", &[]).await;
    let pending = headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let token = crate::auth::issue(home.path(), ORIGIN).unwrap();
    let (status, headers, _) = send(
        &app,
        Method::POST,
        "/login",
        pending,
        &[("csrf", field(&login, "csrf")), ("token", &token)],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .next_back()
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let (status, _, page) = send(&app, Method::GET, &path, cookie, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let section = page
        .split_once("id=\"approval-form\"")
        .unwrap()
        .1
        .split_once("</form>")
        .unwrap()
        .0;
    for choice in ["grant", "deny"] {
        assert!(section.contains(&format!("name=\"decision\" value=\"{choice}\"")));
    }
    assert!(!page.contains("<test>"));
    assert_eq!(field(section, "seal"), proposal["seal"].as_str().unwrap());
    let url = format!("{path}/approve");
    let mut form = [
        ("csrf", field(section, "csrf")),
        ("key", field(section, "key")),
        ("approval_id", field(section, "approval_id")),
        ("seal", field(section, "seal")),
        ("expected_seq", "0"),
        ("decision", "deny"),
    ];
    assert_eq!(
        send(&app, Method::POST, &url, cookie, &form).await.0,
        StatusCode::CONFLICT
    );
    form[4].1 = field(section, "expected_seq");
    assert_eq!(
        send(&app, Method::POST, &url, cookie, &form).await.0,
        StatusCode::SEE_OTHER
    );
    let (_, _, reply) = send(
        &app,
        Method::GET,
        &format!("/v1/runs/{id}/approval"),
        cookie,
        &[],
    )
    .await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&reply).unwrap()["pending"],
        serde_json::Value::Null
    );
}
