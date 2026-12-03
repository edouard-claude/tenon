//! Opt-in release probe. Never forwards session history and never executes a tool.
//! Select a concrete model profile and a private test configuration explicitly.
use std::path::Path;
use tenon_runtime::config::ConfigRevision;

#[test]
#[ignore = "requires an explicitly selected live inference profile"]
fn configured_provider_streams_text_and_one_complete_tool_call() {
    let path = std::env::var("TENON_CONFIG").expect("select a test config");
    let id = std::env::var("TENON_LIVE_MODEL").expect("select an explicit model profile");
    let config = ConfigRevision::load(Path::new(&path)).unwrap();
    let model = config
        .config()
        .models
        .get(&id)
        .expect("unknown model profile");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let report = runtime
        .block_on(tenon_runtime::diagnostics::live_probe(&id, model))
        .unwrap();
    println!("{report}");
}
