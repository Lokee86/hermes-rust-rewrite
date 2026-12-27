//! Run desktop fixtures in a child process with its own temporary profile.
use super::{Config, isolated_command};

/// Desktop startup selects its profile from the process environment.
/// Reruns the calling test alone in a child process with a new empty profile, because the desktop
/// profile is process-wide. Returns `true` in the child, where the test body runs, and `false` in the
/// parent once the child passed. The test is found by its thread name, so call it on the test thread.
pub(crate) fn in_isolated_profile() -> bool {
    in_profile_with(&[])
}

pub(crate) fn in_profile_with(vars: &[(&str, &str)]) -> bool {
    const CHILD: &str = "MERCURY_ISOLATED_UI_TEST";
    let current = std::thread::current();
    let name = current.name().unwrap();
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return true;
    }
    let scratch = tempfile::tempdir().unwrap();
    let profile = scratch.path().join("native");
    std::fs::create_dir(&profile).unwrap();
    let result = isolated_command()
        .args(["--exact", name, "--include-ignored", "--nocapture"])
        .env(CHILD, name)
        .env("MERCURY_DATA_DIR", &profile)
        .env("HERMES_HOME", scratch.path().join("stock"))
        .env("TZ", "America/New_York")
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    // A filter that matches nothing also exits 0, so require the one test to have run.
    assert!(
        result.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{name} failed in its isolated profile:\n{stdout}\n{}",
        String::from_utf8_lossy(&result.stderr),
    );
    false
}


pub(crate) fn isolated_ui_test(run: impl FnOnce()) {
    if in_isolated_profile() {
        run();
    }
}

/// Use the regular local gateway in the isolated child's profile. Keep its
/// owner connection alive until the test closes the window.
pub(crate) async fn start_local_profile(
    config: mercury_engine::Config,
) -> (
    mercury_gateway::GatewayHost,
    mercury_gateway::owner::OwnerConnection,
) {
    let root = std::path::PathBuf::from(std::env::var_os("MERCURY_DATA_DIR").unwrap());
    crate::Preferences::save(&config, None).unwrap();
    let gateway = mercury_gateway::GatewayHost::bind(([127, 0, 0, 1], 0).into())
        .await
        .unwrap();
    let owner = gateway
        .start_profile(mercury_gateway::GatewayConfig::new(&root, config))
        .await
        .unwrap();
    (gateway, owner)
}

pub(super) async fn clock_provider(root: &std::path::Path) -> (Config, tokio::task::JoinHandle<()>) {
    use axum::{Json, Router, http::header, routing::post};
    use serde_json::{Value, json};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let provider = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions",post(|Json(body):Json<Value>| async move {
            let message = body["messages"].as_array().unwrap().last().unwrap();
            if message["content"] == "provider-error" {
                return ([(header::CONTENT_TYPE,"text/event-stream")], "data: {\"error\":{\"message\":\"fixture rejected\"}}\n\n".to_owned());
            }
            let (delta, finish) = if message["role"] == "tool" { (json!({"content":"Clock read."}), "stop") }
                else { (json!({"tool_calls":[{"index":0,"id":"clock","function":{"name":"get_current_time","arguments":"{}"}}]}), "tool_calls") };
            let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            ([(header::CONTENT_TYPE,"text/event-stream")], format!("data: {frame}\n\ndata: [DONE]\n\n"))
        }))).await.unwrap();
    });
    let mut changes = serde_json::Map::new();
    changes.insert("approval_mode".into(), json!("manual"));
    mercury_engine::settings::ProfileSettings::update(root, &changes).unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("http://{addr}/v1"),
        model: "fixture-model".into(),
        api_key: String::new(),
    };
    (config, provider)
}
