use super::{KEY_A, Server, hidden, provider_reply, provider_request};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs,
    net::TcpListener,
    time::{Duration, Instant},
};

fn wait_state(server: &Server, run: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let current = server.get(&format!("/v1/runs/{run}")).body;
        if current["state"] == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected {expected}, got {current}"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn session_approval_redirects_to_the_reviewed_run_and_only_grants_the_displayed_write() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("note.txt");
    fs::write(&file, "original\n").unwrap();
    let ws = tenon_store::Store::open(home.path())
        .unwrap()
        .register_workspace(root.path(), "Atelier")
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = home.path().join("chat.toml");
    fs::write(
        &config,
        format!(
            r#"version=1
[models.local]
kind="mlx"
endpoint="http://{}/v1"
model="fixture"
tools=true
[agents.writer]
model="local"
instructions="Propose the requested edit."
tools=["workspace_write"]
capabilities=["workspace_write","inference_request"]
[agents.writer.limits]
max_turns=2
max_effects=3
max_tokens=65536
wall_seconds=120
"#,
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let server = Server::start_config(home, Some(config));
    let cookie = server.browser_session();
    let get = |path: &str| server.browse("GET", path, &cookie, &[]);
    let new = get("/sessions/-/new");
    let created = server.browse(
        "POST",
        "/sessions/-/new",
        &cookie,
        &[
            ("csrf", hidden(&new, "csrf")),
            ("key", KEY_A),
            ("title", "Revue"),
            ("agent", "writer"),
            ("model", "local"),
            ("workspace_id", ws.id.as_str()),
        ],
    );
    assert_eq!(created.status, 303);
    let session = &created.headers["location"];
    let mut wrong_seal = "0".repeat(64);
    for choice in ["deny", "grant"] {
        let replacement = format!("reviewed {choice}\n");
        let args = json!({"path":"note.txt","content":replacement,"expected_digest":format!("{:x}",Sha256::digest(b"original\n"))});
        let provider = provider_reply(
            listener.try_clone().unwrap(),
            json!({"role":"assistant","tool_calls":[{"index":0,"id":"edit","type":"function","function":{"name":"workspace_write","arguments":args.to_string()}}]}),
            "tool_calls",
        );
        let composer = get(session);
        let admitted = server.browse(
            "POST",
            &format!("{session}/messages"),
            &cookie,
            &[
                ("csrf", hidden(&composer, "csrf")),
                ("key", &tenon_runtime::runs::request_key()),
                ("agent", "writer"),
                ("input", "Review note.txt"),
            ],
        );
        assert_eq!(admitted.status, 303);
        let conversation = &admitted.headers["location"];
        let run = conversation
            .split_once("?run=")
            .unwrap()
            .1
            .split('&')
            .next()
            .unwrap();
        wait_state(&server, run, "awaiting_approval");
        assert_eq!(
            provider.join().unwrap()["tools"][0]["function"]["name"],
            "workspace_write"
        );
        let review = get(conversation);
        let seal = hidden(&review, "seal");
        assert_eq!(
            hidden(&review, "session_id"),
            session.trim_start_matches("/sessions/")
        );
        let page = review.body.as_str().unwrap();
        assert!(page.contains(&format!("id=\"approval-digest\">{seal}</code>")));
        assert!(page.contains("-original") && page.contains(&format!("+reviewed {choice}")));
        let diff_path = format!("/runs/{run}/review-diff");
        let diff = get(&format!("{diff_path}/{seal}"));
        assert_eq!(diff.status, 200);
        assert_eq!(diff.body["path"], "note.txt");
        assert_eq!(diff.body["seal"], seal);
        assert_eq!(diff.body["stale"], false);
        assert!(
            diff.body["lines"]
                .as_array()
                .unwrap()
                .contains(&json!({"class":"plus","text":format!("+reviewed {choice}")}))
        );
        assert_eq!(get(&format!("{diff_path}/{wrong_seal}")).status, 404);
        let decide = |sid: &str, candidate: &str, decision: &str| {
            server.browse(
                "POST",
                &format!("/runs/{run}/approve"),
                &cookie,
                &[
                    ("csrf", hidden(&review, "csrf")),
                    ("key", hidden(&review, "key")),
                    ("session_id", sid),
                    ("approval_id", hidden(&review, "approval_id")),
                    ("expected_seq", hidden(&review, "expected_seq")),
                    ("seal", candidate),
                    ("decision", decision),
                ],
            )
        };
        let sid = hidden(&review, "session_id");
        assert_eq!(
            decide("ses_00000000000000000000000000", seal, "grant").status,
            404
        );
        assert_eq!(decide(sid, &wrong_seal, "grant").status, 403);
        assert_eq!(fs::read_to_string(&file).unwrap(), "original\n");
        let follow = (choice == "grant").then(|| provider_request(listener.try_clone().unwrap()));
        let decided = decide(sid, seal, choice);
        assert_eq!(decided.status, 303);
        assert_eq!(decided.headers["location"], format!("{session}?run={run}"));
        wait_state(
            &server,
            run,
            if choice == "grant" {
                "succeeded"
            } else {
                "failed"
            },
        );
        assert_eq!(get(&decided.headers["location"]).status, 200);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            if choice == "grant" {
                replacement.as_str()
            } else {
                "original\n"
            }
        );
        if let Some(follow) = follow {
            follow.join().unwrap();
        }
        wrong_seal = seal.to_owned();
    }
}
