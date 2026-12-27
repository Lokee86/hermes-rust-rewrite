use axum::{Json, Router, extract::State, http::{HeaderMap, StatusCode}, response::{IntoResponse, Response, Sse, sse::Event as SseEvent}, routing::post};
use futures_util::stream;
use mercury_engine::{CancellationToken, Config, Entry, Event, Session, Status};
use serde_json::{Value, json};
use std::{convert::Infallible, sync::{Arc, Mutex}, time::Duration};
use tempfile::tempdir;
use tokio::sync::{Notify, oneshot};

type Requests = Arc<Mutex<Vec<Value>>>;

#[path = "turn/channel_attachment.rs"]
mod channel_attachment;
#[path = "turn/plugin_tool.rs"]
mod plugin_tool;

#[tokio::test]
async fn external_connector_revocation_keeps_the_advertised_prefix_until_refresh() {
    use mercury_engine::{connector, settings::ProfileSettings};

    async fn mcp(State(requests): State<Requests>, Json(request): Json<Value>) -> Json<Value> {
        requests.lock().unwrap().push(request.clone());
        let result = match request["method"].as_str().unwrap() {
            "initialize" => json!({
                "protocolVersion":request["params"]["protocolVersion"], "capabilities":{"tools":{}}
            }),
            "notifications/initialized" => return Json(Value::Null),
            "tools/list" => json!({"tools":[{
                "name":"lookup", "description":"Find a memory", "inputSchema":{"type":"object"}
            }]}),
            "tools/call" => {
                assert_eq!(request["params"]["name"], "lookup");
                json!({"content":[{"type":"text","text":"external answer"}]})
            }
            method => panic!("unexpected memory connector method: {method}"),
        };
        Json(json!({"jsonrpc":"2.0", "id":request["id"], "result":result}))
    }

    async fn model(State(model_requests): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        model_requests.lock().unwrap().push(body.clone());
        let tools = body["tools"].as_array().unwrap();
        let offers = |name: &str| tools.iter().any(|s| s["function"]["name"] == name);
        assert!(!offers("memory_query"));
        let last = body["messages"].as_array().unwrap().last().unwrap();
        let (delta, finish) = if last["role"] == "tool" {
            let expected = if body["messages"].as_array().unwrap().iter().any(|message| {
                matches!(message["content"].as_str(), Some("rotated" | "off"))
            }) {
                "Tool is unavailable for this turn"
            } else {
                "external answer"
            };
            assert!(last["content"].as_str().unwrap().contains(expected));
            (json!({"content":"found"}), "stop")
        } else if matches!(last["content"].as_str(), Some("external" | "rotated" | "off")) {
            assert!(offers("mcp__lookup"));
            assert!(!offers("memory"));
            (json!({"tool_calls":[{"index":0,"id":"lookup-1","type":"function","function":{
                "name":"mcp__lookup","arguments":"{}"
            }}]}), "tool_calls")
        } else {
            assert!(!offers("mcp__lookup"));
            assert_eq!(offers("memory"), last["content"] == "notes");
            (json!({"content":"ok"}), "stop")
        };
        let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        Sse::new(stream::iter([Ok(SseEvent::default().data(data.to_string())), Ok(SseEvent::default().data("[DONE]"))]))
    }

    let seen = Requests::default();
    let model_requests = Requests::default();
    let server = Router::new().route("/mcp", post(mcp)).with_state(seen.clone())
        .route("/v1/chat/completions", post(model)).with_state(model_requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap(); });
    let profile = tempdir().unwrap();
    let chat = tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: format!("{url}/v1"), model:"fixture".into(), api_key:String::new() };
    connector::save(profile.path(), &format!("{url}/mcp"), "fixture-principal-one", false).unwrap();
    std::fs::write(profile.path().join("SOUL.md"), "Initial fixture persona").unwrap();
    let (events, _receiver) = async_channel::unbounded();
    let mut external_count = 0;
    for (prompt, selection) in [("external", "external"), ("rotated", "external"), ("off", "off"), ("notes", "notes")] {
        let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
        if prompt == "rotated" {
            std::fs::write(profile.path().join("SOUL.md"), "New fixture persona").unwrap();
            connector::save(profile.path(), &format!("{url}/mcp"), "fixture-principal-two", false).unwrap();
        }
        if selection == "notes" {
            assert!(session.writer().clear_prompt_snapshots().unwrap());
        }
        let patch = json!({"external_memory_connector":true, "memory_provider":selection, "approval_mode":"off"});
        ProfileSettings::update(profile.path(), patch.as_object().unwrap()).unwrap();
        session.turn(config.clone(), prompt.into(), events.clone(), CancellationToken::new()).await.unwrap();
        assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
        let requests = seen.lock().unwrap();
        if selection == "external" {
            assert_eq!(requests.iter().filter(|r| r["method"] == "tools/call").count(), 1);
            external_count = requests.len();
        } else {
            assert_eq!(requests.len(), external_count, "deselected memory server was contacted");
        }
    }
    let requests = model_requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    for body in &requests[..6] {
        assert_eq!(body["messages"][0], requests[0]["messages"][0]);
        assert_eq!(body["tools"], requests[0]["tools"]);
    }
    assert!(requests[6]["messages"][0]["content"].as_str().unwrap().contains("New fixture persona"));
    assert_ne!(requests[6]["tools"], requests[0]["tools"]);
    server.abort();
}

#[tokio::test]
async fn a_chat_turn_continues_when_its_mcp_server_is_unavailable() {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>)
        -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        requests.lock().unwrap().push(body);
        let reply = json!({"choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":"stop"}]});
        Sse::new(stream::iter([Ok(SseEvent::default().data(reply.to_string()))]))
    }

    let requests = Requests::default();
    let server = Router::new()
        .route("/v1/chat/completions", post(model))
        .route("/mcp", post(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }))
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap(); });
    let profile = tempdir().unwrap();
    let dir = tempdir().unwrap();
    mercury_engine::connector::save(profile.path(), &format!("{origin}/mcp"), "", false).unwrap();
    let mut session = Session::open_for_profile(dir.path(), None, profile.path()).unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: format!("{origin}/v1"), model: "fixture".into(), api_key: String::new() };
    let (events, received) = async_channel::unbounded();
    session.turn(config, "Hello".into(), events, CancellationToken::new()).await.unwrap();

    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    assert_eq!(requests.lock().unwrap().len(), 1);
    let warnings: Vec<_> = std::iter::from_fn(|| received.try_recv().ok()).filter_map(|event| match event {
        Event::Warning(message) => Some(message),
        _ => None,
    }).collect();
    assert_eq!(warnings, ["The profile MCP server is unavailable for this turn."]);
    server.abort();
}

#[tokio::test]
async fn plugin_prompt_and_context_contributions_follow_the_session_snapshot_and_live_owner() {
    use mercury_engine::native_memory::{MemoryQuery, MemoryRequest, MemorySelection, MemoryTool};
    use mercury_engine::plugins::{self, CatalogEntry, Installed, PluginProvenance, PluginSource};
    use mercury_engine::settings::ProfileSettings;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    if plugins::python_host().is_none() {
        return; // This integration also runs against the packaged host in the workspace build.
    }
    fn install(root: &Path, revision: u64, tag: &str) {
        let checkout = root.join("plugins/contributor");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join("plugin.yaml"), "name: contributor\nversion: 1.0.0\n").unwrap();
        std::fs::write(checkout.join("__init__.py"), format!(r#"
import asyncio
import os
from pathlib import Path

data = Path(os.environ["PLUGIN_DATA"])

class Reference:
    prefix = "guide"
    async def expand(self, target):
        if target == "hold":
            (data / "reference-entered").write_text("entered")
            while not (data / "reference-release").exists():
                await asyncio.sleep(0.01)
            return "revoked-reference-output"
        return "doc-{tag}:" + target

def excess_section(context):
    (data / "excess-section-called").write_text("called")
    return "section past the budget"

def register(ctx):
    ctx.register_context_reference(Reference())
    if "{tag}" == "bounded":
        ctx.register_system_prompt_section("first", "x" * 4000)
        ctx.register_system_prompt_section("second", "y" * 4000)
        ctx.register_system_prompt_section("third", excess_section)
    else:
        ctx.register_system_prompt_section("profile-rules", "{tag}-frozen-section")
"#)).unwrap();
        let source = PluginSource::from_catalog(&CatalogEntry {
            repo: "https://example.test/fixtures/contributor".into(),
            sha: format!("{revision:040x}"),
            ..Default::default()
        }).unwrap();
        let generation = format!("generation-{revision:016x}");
        let packages = root.join("plugin-data/contributor/python-package-generations").join(&generation);
        std::fs::create_dir_all(&packages).unwrap();
        let installed = Installed {
            name: "contributor".into(), sha: source.commit.clone(), enabled: true, revision,
            servers: vec!["python".into()],
            python_package_generation: Some(generation),
            provenance: Some(PluginProvenance::capture(source, &checkout, &[], Some(&packages)).unwrap()),
            ..Default::default()
        };
        std::fs::write(root.join("plugins/installed.json"), serde_json::to_vec(&[installed]).unwrap()).unwrap();
    }

    async fn record(State(requests): State<Requests>, Json(body): Json<Value>) -> Response {
        requests.lock().unwrap().push(body);
        model_reply(json!({"content":"ready"}), "stop")
    }
    #[derive(Default)]
    struct MemoryProbe(AtomicUsize);
    impl MemoryQuery for MemoryProbe {
        fn tools(&self) -> Vec<MemoryTool> { vec![] }
        fn invoke(&self, _: MemoryRequest, _: &Config) -> anyhow::Result<MemorySelection> {
            anyhow::bail!("fixture did not request memory tools")
        }
        fn context_notice(&self, _: &str, _: &Config) -> anyhow::Result<Option<String>> {
            self.0.fetch_add(1, SeqCst);
            Ok(None)
        }
    }
    let profile = tempdir().unwrap();
    let requests = Requests::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let router = Router::new().route("/v1/chat/completions", post(record)).with_state(requests.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
    let config = Config { base_url, model:"contribution-fixture".into(), api_key:String::new(),
        kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None };
    let (events, _messages) = async_channel::unbounded::<Event>();
    let assert_model = |index: usize, prompt: &str, context: Option<&str>| {
        let requests = requests.lock().unwrap();
        let request = &requests[index];
        assert!(request["messages"][0]["content"].as_str().unwrap().contains(prompt));
        if let Some(context) = context {
            assert!(request["messages"].to_string().contains(context));
        }
    };

    install(profile.path(), 1, "first");
    let path = profile.path().join("first-chat");
    let mut first = Session::open_for_profile(&path, Some(profile.path()), profile.path()).unwrap();
    let memory = Arc::new(MemoryProbe::default());
    first.set_native_memory(true, Some(memory.clone()));
    first.turn(config.clone(), "Start a chat".into(), events.clone(), CancellationToken::new()).await.unwrap();
    assert_model(0, "first-frozen-section", None);
    assert_eq!(memory.0.load(SeqCst), 1);
    first.set_native_memory(true, Some(memory.clone()));
    first.turn(config.clone(), "Read @guide:one and @guide:also".into(), events.clone(), CancellationToken::new()).await.unwrap();
    assert_model(1, "first-frozen-section", Some("doc-first:one"));
    assert!(first.history().turns[1].context.contains("doc-first:also"));
    assert_eq!(memory.0.load(SeqCst), 1, "an explicit plugin reference excludes automatic recall");

    install(profile.path(), 2, "second");
    first.turn(config.clone(), "Read @guide:two".into(), events.clone(), CancellationToken::new()).await.unwrap();
    assert_model(2, "first-frozen-section", None);
    assert!(!first.history().turns[2].context.contains("doc-second:two"));

    let path = profile.path().join("second-chat");
    let mut second = Session::open_for_profile(&path, Some(profile.path()), profile.path()).unwrap();
    second.turn(config.clone(), "Read @guide:three".into(), events.clone(), CancellationToken::new()).await.unwrap();
    assert_model(3, "second-frozen-section", Some("doc-second:three"));

    let path = profile.path().join("restricted-chat");
    let mut restricted = Session::open_for_profile(&path, Some(profile.path()), profile.path()).unwrap();
    restricted.run_controlled_turn(
        config.clone(), Default::default(), "Read @guide:restricted".into(), vec![],
        events.clone(), CancellationToken::new(), mercury_engine::TurnControls { restricted: true, ..Default::default() },
    ).await.unwrap();
    assert!(!requests.lock().unwrap()[4]["messages"].to_string().contains("second-frozen-section"));
    assert!(!restricted.history().turns[0].context.contains("doc-second:restricted"));

    let data = profile.path().join("plugin-data/contributor");
    let revoke = async {
        while !data.join("reference-entered").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        ProfileSettings::update(profile.path(), json!({"mcp_tools":false}).as_object().unwrap()).unwrap();
        std::fs::write(data.join("reference-release"), "release").unwrap();
    };
    let (turn, ()) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(
            second.turn(config.clone(), "Read @guide:hold".into(), events.clone(), CancellationToken::new()),
            revoke,
        )
    }).await.unwrap();
    turn.unwrap();
    assert_model(5, "second-frozen-section", None);
    assert!(!second.history().turns[1].context.contains("revoked-reference-output"));
    ProfileSettings::update(profile.path(), json!({"mcp_tools":true}).as_object().unwrap()).unwrap();

    plugins::set_enabled(profile.path(), "contributor", false).unwrap();
    second.turn(config.clone(), "Read @guide:four".into(), events.clone(), CancellationToken::new()).await.unwrap();
    assert_model(6, "second-frozen-section", None);
    assert!(!second.history().turns[2].context.contains("doc-second:four"));

    install(profile.path(), 3, "bounded");
    let path = profile.path().join("bounded-chat");
    let mut bounded = Session::open_for_profile(&path, Some(profile.path()), profile.path()).unwrap();
    bounded.turn(config, "Start a chat".into(), events, CancellationToken::new()).await.unwrap();
    assert_model(7, &format!("{}\n\n{}", "x".repeat(4000), "y".repeat(3998)), None);
    assert!(!data.join("excess-section-called").exists());
    server.abort();
}

#[derive(Clone, Copy)]
enum McpTurnModel { Complete, Fail, ToolRounds, Hold }

#[derive(Clone)]
struct McpTurnState {
    mode: McpTurnModel,
    model_seen: Arc<Notify>,
    hold_model: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
    delete_seen: Arc<Notify>,
    hold_delete: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
    deletes: Arc<std::sync::atomic::AtomicUsize>,
}

async fn lifecycle_model(State(state): State<McpTurnState>, Json(body): Json<Value>) -> Response {
    state.model_seen.notify_one();
    match state.mode {
        McpTurnModel::Fail => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":{"message":"turn-fixture-provider-failure-marker"}})),
        ).into_response(),
        McpTurnModel::Hold => {
            if let Some(release) = state.hold_model.lock().await.take() { let _ = release.await; }
            model_reply(json!({"content":"finished"}), "stop")
        }
        McpTurnModel::Complete => model_reply(json!({"content":"finished"}), "stop"),
        McpTurnModel::ToolRounds => {
            let call_index = body["messages"].as_array().unwrap().iter()
                .filter(|message| message["role"] == "tool").count() + 1;
            model_reply(json!({"tool_calls":[{"index":0,"id":format!("mcp-{call_index}"),"type":"function",
                "function":{"name":"mcp__echo","arguments":"{}"}}]}), "tool_calls")
        }
    }
}

fn model_reply(delta: Value, finish: &str) -> Response {
    let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    Sse::new(stream::iter([
        Ok::<_, Infallible>(SseEvent::default().data(data.to_string())),
        Ok(SseEvent::default().data("[DONE]")),
    ])).into_response()
}

async fn lifecycle_mcp(State(_state): State<McpTurnState>, _headers: HeaderMap, Json(request): Json<Value>) -> Response {
    match request["method"].as_str().unwrap() {
        "initialize" => ([ ("Mcp-Session-Id", "turn-fixture-session") ], Json(json!({
            "jsonrpc":"2.0", "id":request["id"], "result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}
        }))).into_response(),
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/list" => Json(json!({"jsonrpc":"2.0", "id":request["id"], "result":{"tools":[{
            "name":"echo", "inputSchema":{"type":"object"}
        }]}})).into_response(),
        "tools/call" => Json(json!({"jsonrpc":"2.0", "id":request["id"], "result":{"content":[{"type":"text","text":"fixture"}]}})).into_response(),
        method => panic!("unexpected MCP method {method}"),
    }
}

async fn lifecycle_delete(State(state): State<McpTurnState>, headers: HeaderMap) -> Response {
    assert_eq!(headers.get("mcp-session-id").and_then(|value| value.to_str().ok()), Some("turn-fixture-session"));
    state.deletes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    state.delete_seen.notify_one();
    if let Some(release) = state.hold_delete.lock().await.take() { let _ = release.await; }
    StatusCode::NO_CONTENT.into_response()
}

async fn mcp_turn_fixture(
    mode: McpTurnModel, hold_model: Option<oneshot::Receiver<()>>,
    hold_delete: Option<oneshot::Receiver<()>>, max_turns: usize,
) -> (Config, tempfile::TempDir, McpTurnState, tokio::task::JoinHandle<()>) {
    let state = McpTurnState {
        mode, model_seen: Arc::new(Notify::new()),
        hold_model: Arc::new(tokio::sync::Mutex::new(hold_model)),
        delete_seen: Arc::new(Notify::new()),
        hold_delete: Arc::new(tokio::sync::Mutex::new(hold_delete)),
        deletes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let router = Router::new()
        .route("/mcp", post(lifecycle_mcp).delete(lifecycle_delete))
        .route("/v1/chat/completions", post(lifecycle_model))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
    let profile = tempdir().unwrap();
    mercury_engine::connector::save(profile.path(), &format!("{origin}/mcp"), "", false).unwrap();
    let changes = json!({"approval_mode":"off", "max_turns":max_turns});
    mercury_engine::settings::ProfileSettings::update(profile.path(), changes.as_object().unwrap()).unwrap();
    (Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: format!("{origin}/v1"), model:"mcp-turn-fixture".into(), api_key:String::new() }, profile, state, server)
}

async fn assert_one_delete(state: &McpTurnState) {
    tokio::time::timeout(Duration::from_secs(2), state.delete_seen.notified()).await.unwrap();
    assert_eq!(state.deletes.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[derive(Clone)]
struct ParallelMcpFixture {
    version: &'static str,
    session: bool,
    calls: Requests,
    active: Arc<std::sync::atomic::AtomicUsize>,
    peak: Arc<std::sync::atomic::AtomicUsize>,
    discoveries: Arc<std::sync::atomic::AtomicUsize>,
    overlap: Option<Arc<tokio::sync::Barrier>>,
}

async fn parallel_mcp(
    State(fixture): State<ParallelMcpFixture>, headers: HeaderMap, Json(request): Json<Value>,
) -> Response {
    use std::sync::atomic::Ordering::SeqCst;
    let reply = |result| json!({"jsonrpc":"2.0","id":request["id"],"result":result});
    match request["method"].as_str().unwrap() {
        "initialize" => {
            let mut response = Json(reply(json!({
                "protocolVersion":fixture.version, "capabilities":{"tools":{}}
            }))).into_response();
            if fixture.session {
                response.headers_mut().insert("mcp-session-id", "parallel-session".parse().unwrap());
            }
            response
        }
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/list" => {
            assert_eq!(fixture.active.load(SeqCst), 0, "discovery overlapped tool execution");
            fixture.discoveries.fetch_add(1, SeqCst);
            Json(reply(json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}))).into_response()
        }
        "tools/call" => {
            assert_eq!(headers.get("mcp-session-id").and_then(|header| header.to_str().ok()),
                fixture.session.then_some("parallel-session"));
            fixture.calls.lock().unwrap().push(request.clone());
            let active = fixture.active.fetch_add(1, SeqCst) + 1;
            fixture.peak.fetch_max(active, SeqCst);
            if let Some(barrier) = fixture.overlap {
                tokio::time::timeout(Duration::from_secs(5), barrier.wait()).await.unwrap();
            }
            if request["params"]["arguments"]["label"] == "first" {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            fixture.active.fetch_sub(1, SeqCst);
            let label = &request["params"]["arguments"]["label"];
            let result = if label == "second" { label.clone() } else {
                json!({"content":[{"type":"text","text":label}]})
            };
            Json(reply(result)).into_response()
        }
        method => panic!("unexpected MCP method {method}"),
    }
}

async fn parallel_model(Json(body): Json<Value>) -> Response {
    if body["messages"].as_array().unwrap().iter().any(|message| message["role"] == "tool") {
        return model_reply(json!({"content":"finished"}), "stop");
    }
    let calls: Vec<_> = ["first", "second"].into_iter().enumerate().map(|(index, label)| json!({
        "index": index, "id": label, "type": "function",
        "function": {"name":"mcp__echo","arguments":json!({"label":label}).to_string()}
    })).collect();
    model_reply(json!({"tool_calls":calls}), "tool_calls")
}

async fn run_mcp_pair(
    version: &'static str, has_session: bool, options: Option<Value>, deny_first: bool, peak: usize,
) {
    use std::sync::atomic::Ordering::SeqCst;
    let fixture = ParallelMcpFixture {
        version, session: has_session, calls: Requests::default(), active: Arc::default(),
        peak: Arc::default(), discoveries: Arc::default(),
        overlap: (peak == 2).then(|| Arc::new(tokio::sync::Barrier::new(2))),
    };
    let router = Router::new()
        .route("/mcp", post(parallel_mcp).delete(|| async { StatusCode::NO_CONTENT }))
        .route("/v1/chat/completions", post(parallel_model))
        .with_state(fixture.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
    let profile = tempdir().unwrap();
    let url = format!("{origin}/mcp");
    mercury_engine::connector::save(profile.path(), &url, "", false).unwrap();
    let mut changes = json!({"approval_mode": if deny_first { "smart" } else { "off" }});
    if let Some(options) = options {
        changes["mcp_server_settings"] = json!({(url):options});
    }
    mercury_engine::settings::ProfileSettings::update(profile.path(), changes.as_object().unwrap()).unwrap();
    let mut session = Session::open(profile.path()).unwrap();
    let (events, messages) = async_channel::unbounded();
    let config = Config {
        base_url: format!("{origin}/v1"), model: "mcp-pair-fixture".into(), api_key: String::new(),
        kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None,
    };
    let outcome = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(session.turn(config, "Run two utilities".into(), events, CancellationToken::new()), async {
            let mut approvals = Vec::new();
            let mut discoveries_at_approval = None;
            while let Ok(event) = messages.recv().await {
                if let Event::Approval { call, answer, .. } = event {
                    assert!(fixture.calls.lock().unwrap().is_empty(), "tool dispatched before approval");
                    discoveries_at_approval = Some(fixture.discoveries.load(SeqCst));
                    answer.send(call.id != "first").await.unwrap();
                    approvals.push(call.id);
                }
            }
            (approvals, discoveries_at_approval)
        })
    }).await.unwrap();
    outcome.0.unwrap();
    let (approvals, discoveries_at_approval) = outcome.1;
    assert_eq!(approvals, if deny_first { vec!["first", "second"] } else { Vec::new() });
    if let Some(previous) = discoveries_at_approval {
        assert!(fixture.discoveries.load(SeqCst) > previous, "the server should refresh its tools after approval");
    }
    assert_eq!(fixture.peak.load(SeqCst), peak);
    let calls = fixture.calls.lock().unwrap();
    assert_eq!(calls.len(), if deny_first { 1 } else { 2 });
    if !deny_first {
        assert_ne!(calls[0]["id"], calls[1]["id"]);
    }
    let results: Vec<_> = session.history().turns[0].entries.iter().filter_map(|entry| {
        let Entry::Tool { id, approved, result, .. } = entry else { return None };
        Some((id.as_str(), *approved, serde_json::from_str::<Value>(result).unwrap()))
    }).collect();
    assert_eq!(results[0].0, "first");
    assert_eq!(results[0].1, !deny_first);
    if !deny_first { assert_eq!(results[0].2["content"][0]["text"], "first"); }
    assert_eq!((results[1].0, results[1].1), ("second", true));
    assert_eq!(results[1].2, "second");
    server.abort();
}

fn parallel_mcp_options() -> Value {
    json!({"supports_parallel_tool_calls":true,"sampling":{"enabled":false},"elicitation":{"enabled":false}})
}

#[tokio::test]
async fn streamable_mcp_tools_overlap_on_one_opted_in_session() {
    run_mcp_pair("2025-06-18", true, Some(parallel_mcp_options()), false, 2).await;
}

#[tokio::test]
async fn parallel_mcp_requires_opt_in_a_streamable_session_and_disabled_callbacks() {
    run_mcp_pair("2025-06-18", true, None, false, 1).await;
    run_mcp_pair("2024-11-05", true, Some(parallel_mcp_options()), false, 1).await;
    run_mcp_pair("2025-06-18", false, Some(parallel_mcp_options()), false, 1).await;
    let mut callbacks = parallel_mcp_options();
    callbacks["elicitation"]["enabled"] = json!(true);
    run_mcp_pair("2025-06-18", true, Some(callbacks), false, 1).await;
}

#[tokio::test]
async fn parallel_mcp_only_dispatches_the_tool_that_was_approved() {
    run_mcp_pair("2025-06-18", true, Some(parallel_mcp_options()), true, 1).await;
}

#[tokio::test]
async fn http_mcp_session_is_closed_after_a_complete_turn() {
    let (config, profile, state, server) = mcp_turn_fixture(McpTurnModel::Complete, None, None, 10).await;
    let chat = tempdir().unwrap();
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    let (events, _received) = async_channel::unbounded();
    tokio::time::timeout(Duration::from_secs(5), session.turn(config, "Complete".into(), events, CancellationToken::new())).await.unwrap().unwrap();
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    assert_one_delete(&state).await;
    server.abort();
}

#[tokio::test]
async fn http_mcp_session_is_closed_after_a_provider_failure() {
    let (config, profile, state, server) = mcp_turn_fixture(McpTurnModel::Fail, None, None, 10).await;
    let chat = tempdir().unwrap();
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    let (events, _received) = async_channel::unbounded();
    tokio::time::timeout(Duration::from_secs(5), session.turn(config, "Fail".into(), events, CancellationToken::new())).await.unwrap().unwrap();
    assert!(matches!(
        &session.history().turns.last().unwrap().status,
        Status::Failed(reason) if reason.contains("503") && reason.contains("turn-fixture-provider-failure-marker")
    ));
    assert_one_delete(&state).await;
    server.abort();
}

#[tokio::test]
async fn http_mcp_session_is_closed_after_tool_round_limit() {
    let (config, profile, state, server) = mcp_turn_fixture(McpTurnModel::ToolRounds, None, None, 1).await;
    let chat = tempdir().unwrap();
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    let (events, _received) = async_channel::unbounded();
    tokio::time::timeout(Duration::from_secs(5), session.turn(config, "Reach the limit".into(), events, CancellationToken::new())).await.unwrap().unwrap();
    assert!(matches!(
        &session.history().turns.last().unwrap().status,
        Status::Failed(reason) if reason.contains("Stopped after 1 rounds of tool calls")
    ));
    assert_one_delete(&state).await;
    server.abort();
}

#[tokio::test]
async fn cancellation_settles_while_http_mcp_delete_is_pending() {
    let (release_model, wait_model) = oneshot::channel();
    let (release_delete, wait_delete) = oneshot::channel();
    let (config, profile, state, server) = mcp_turn_fixture(McpTurnModel::Hold, Some(wait_model), Some(wait_delete), 10).await;
    let chat = tempdir().unwrap();
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let (events, _received) = async_channel::unbounded();
    let task = tokio::spawn(async move { session.turn(config, "Cancel after allocation".into(), events, cancel).await.unwrap(); session });
    tokio::time::timeout(Duration::from_secs(5), state.model_seen.notified()).await.unwrap();
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), state.delete_seen.notified()).await.unwrap();
    assert_eq!(state.deletes.load(std::sync::atomic::Ordering::SeqCst), 1);
    // The DELETE handler is still waiting on release_delete here. Finishing within 500 ms
    // proves cancellation does not wait for the transport's fixed two-second DELETE timeout.
    let session = tokio::time::timeout(Duration::from_millis(500), task).await.unwrap().unwrap();
    assert_eq!(session.history().turns.last().unwrap().status, Status::Interrupted);
    let _ = release_model.send(());
    let _ = release_delete.send(());
    server.abort();
}

async fn fake_model(State(requests): State<Requests>, Json(body): Json<Value>)
    -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let mut requests = requests.lock().unwrap();
    let prior = body["messages"].as_array().unwrap().last().unwrap();
    let mut chunks = Vec::new();
    if prior["role"] == "tool" {
        assert_eq!(prior["tool_call_id"], "clock-1");
        let payload: Value = serde_json::from_str(prior["content"].as_str().unwrap()).unwrap();
        let output = payload.get("utc").or(payload.get("error")).unwrap().as_str().unwrap();
        for text in ["Clock result: ", output] {
            chunks.push(json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}));
        }
        chunks.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
    } else {
        let tools = body["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool["function"]["name"] == "get_current_time"));
        chunks.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"clock-1","type":"function","function":{"name":"get_current_","arguments":"{"}}]},"finish_reason":null}]}));
        chunks.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"time","arguments":"}"}}]},"finish_reason":"tool_calls"}]}));
    }
    requests.push(body);
    let events = chunks.into_iter().map(|data| Ok(SseEvent::default().data(data.to_string())))
        .chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))));
    Sse::new(stream::iter(events))
}

async fn setup() -> (Config, Requests) {
    setup_with(post(fake_model)).await
}

async fn setup_with(model: axum::routing::MethodRouter<Requests>) -> (Config, Requests) {
    let seen = Requests::default();
    let server = Router::new().route("/v1/chat/completions", model).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap(); });
    (Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url, api_key: String::new(), model:"turn-test".into() }, seen)
}

#[tokio::test]
async fn approval_streams_real_clock_returns_result_and_reopens() {
    let (config, seen) = setup().await;
    let dir = tempdir().unwrap();
    let timeout_s = 90;
    mercury_engine::settings::ProfileSettings::update(dir.path(),
        json!({"approval_mode":"manual","approval_timeout":timeout_s}).as_object().unwrap()).unwrap();
    let deadline = || chrono::Utc::now().timestamp_millis() + timeout_s * 1000;
    let earliest = deadline();
    let mut session = Session::open(dir.path()).unwrap();
    assert!(Session::open(dir.path()).is_err());
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Read the UTC clock.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    let mut streamed = String::new();
    let mut pieces = 0;
    while let Ok(event) = rx.recv().await {
        match event {
            Event::Approval { call, answer, expires_ms } => {
                assert!((earliest..=deadline()).contains(&expires_ms));
                assert_eq!(call.name, "get_current_time");
                assert_eq!(seen.lock().unwrap().len(), 1);
                answer.send(true).await.unwrap();
            }
            Event::Text(chunk) => { pieces += 1; streamed.push_str(&chunk); }
            _ => {}
        }
    }
    let session = task.await.unwrap();
    let saved = session.history().clone();
    let turn = &saved.turns[0];
    assert_eq!(turn.status, Status::Complete);
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(pieces, 2);
    let Entry::Tool { approved:true, result, .. } = &turn.entries[1] else { panic!("expected approved tool result") };
    let payload: Value = serde_json::from_str(result).unwrap();
    let utc = payload["utc"].as_str().unwrap();
    assert!(chrono::DateTime::parse_from_rfc3339(utc).is_ok());
    assert_eq!(streamed, format!("Clock result: {utc}"));
    drop(session);
    let restored = Session::open(dir.path()).unwrap();
    assert_eq!(restored.history(), &saved);
}

#[tokio::test]
async fn denied_tool_sends_denial_and_never_returns_time() {
    let (config, _) = setup().await;
    let dir = tempdir().unwrap();
    manual(dir.path());
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Time?".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { answer, .. } = event { answer.send(false).await.unwrap(); }
    }
    let session = task.await.unwrap();
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    assert!(matches!(&turn.entries[1], Entry::Tool { approved:false, result, .. } if result.contains("denied") && !result.contains("\"utc\"")));
}

#[tokio::test]
async fn a_clock_revoked_while_approval_is_pending_stays_advertised_but_never_runs() {
    let (config, seen) = setup().await;
    let dir = tempdir().unwrap();
    manual(dir.path());
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Time?".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { answer, .. } = event {
            mercury_engine::settings::ProfileSettings::update(
                dir.path(), json!({"clock_tools":false}).as_object().unwrap(),
            ).unwrap();
            answer.send(true).await.unwrap();
        }
    }
    let session = task.await.unwrap();
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    assert!(matches!(&turn.entries[1], Entry::Tool { approved:false, result, .. }
        if result.contains("unavailable") && !result.contains("\"utc\"")));
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
}

#[tokio::test]
async fn cancelling_at_approval_never_executes_or_resends_tool() {
    let (config, seen) = setup().await;
    let dir = tempdir().unwrap();
    manual(dir.path());
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let task = tokio::spawn(async move {
        session.turn(config, "Time?".into(), tx, cancel).await.unwrap();
    });
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { answer, .. } = event {
            stop.cancel();
            answer.close();
        }
    }
    task.await.unwrap();
    let restored = Session::open(dir.path()).unwrap();
    let turn = &restored.history().turns[0];
    assert_eq!(turn.status, Status::Interrupted);
    assert!(!turn.entries.iter().any(|e| matches!(e,Entry::Tool{..})));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn profile_memory_write_is_reviewed_and_context_is_frozen_until_reopen() {
    async fn memory_model(State(seen): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item=Result<SseEvent,Infallible>>> {
        let mut requests=seen.lock().unwrap();
        let i=requests.len();
        assert!(body["tools"].as_array().unwrap().iter().any(|t|t["function"]["name"]=="memory"));
        requests.push(body);
        let delta=if i==0 {
            json!({"tool_calls":[{"index":0,"id":"mem-1","type":"function","function":{"name":"memory","arguments":r#"{"target":"user","action":"add","content":"Synthetic fixture prefers blue."}"#}}]})
        } else { json!({"content":"ok"}) };
        let chunks = [json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]}),json!({"choices":[{"index":0,"delta":{},"finish_reason":if i==0 {"tool_calls"} else {"stop"}}]})];
        Sse::new(stream::iter(chunks.into_iter().map(|j|Ok(SseEvent::default().data(j.to_string()))).chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))))))
    }
    let requests=Requests::default();
    let router=Router::new().route("/v1/chat/completions",post(memory_model)).with_state(requests.clone());
    let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config=Config{kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url:format!("http://{}/v1",listener.local_addr().unwrap()), model:"fixture".into(),api_key:String::new()};
    tokio::spawn(async move { axum::serve(listener,router).await.unwrap(); });
    let profile=tempdir().unwrap(); let first=tempdir().unwrap(); let second=tempdir().unwrap();
    let mut session=Session::open_for_profile(first.path(),None,profile.path()).unwrap();
    let (tx,rx)=async_channel::unbounded(); let model=config.clone();
    let task=tokio::spawn(async move{session.turn(model,"Save my preference".into(),tx,CancellationToken::new()).await.unwrap(); session});
    let mut approved=false;
    while let Ok(event)=rx.recv().await {
        if let Event::Approval { call, answer, .. }=event {
            assert_eq!(call.name,"memory");
            let review:Value=serde_json::from_str(&call.arguments).unwrap();
            assert_eq!(review["target"],"user");
            assert!(review["operations"].to_string().contains("Synthetic fixture prefers blue."));
            assert!(!profile.path().join("memories/USER.md").exists());
            approved=true; answer.send(true).await.unwrap();
        }
    }
    assert!(approved);
    let session=task.await.unwrap();
    assert_eq!(session.history().turns[0].status,Status::Complete);
    let mut changes = serde_json::Map::new();
    changes.insert("skill_tools".into(), serde_json::json!(false));
    mercury_engine::settings::ProfileSettings::update(profile.path(), &changes).unwrap();
    let mut reopened=Session::open_for_profile(second.path(),None,profile.path()).unwrap();
    let (tx,_rx)=async_channel::unbounded();
    reopened.turn(config,"Recall my preference".into(),tx,CancellationToken::new()).await.unwrap();
    let req=requests.lock().unwrap();
    assert_eq!(req.len(),3);
    assert!(!req[1]["messages"][0]["content"].as_str().unwrap().contains("Synthetic fixture prefers blue."));
    assert!(!req[2]["messages"][0]["content"].as_str().unwrap().contains("Synthetic fixture prefers blue."));
    assert!(req[2]["messages"][1]["content"].as_str().unwrap().contains("Synthetic fixture prefers blue."));
    for (request, skills_enabled) in [(&req[0], true), (&req[1], true), (&req[2], false)] {
        let tools = request["tools"].as_array().unwrap();
        let description = tools.iter()
            .find(|tool| tool["function"]["name"] == "memory")
            .expect("memory remains available")["function"]["description"]
            .as_str().expect("memory has a description");

        // Managed skills (#125) offer skill_manage on attended native turns; the memory guidance
        // names it exactly when it is offered.
        let manages_skills = tools.iter().any(|tool| tool["function"]["name"] == "skill_manage");
        assert_eq!(description.matches("skill_manage").count(), usize::from(manages_skills));
        assert!(!description.contains("session_search"));
        let expected_hint_count = if skills_enabled { 1 } else { 0 };
        for hint in ["skills_list", "skill_view"] {
            let tool_is_available = tools.iter().any(|tool| tool["function"]["name"] == hint);
            assert_eq!(tool_is_available, skills_enabled, "unexpected availability for {hint}");
            assert_eq!(description.matches(hint).count(), expected_hint_count,
                "memory guidance should mention {hint} exactly when the tool is available");
        }
    }
}

/// These tests exercise the approval prompt, so they pin the Manual mode.
fn manual(dir: &std::path::Path) {
    let mut changes = serde_json::Map::new();
    changes.insert("approval_mode".into(), serde_json::json!("manual"));
    mercury_engine::settings::ProfileSettings::update(dir, &changes).unwrap();
}

/// A group round as the desktop runs it: one transcript, each member's turn in
/// its own profile. The second bot sees the first's reply and its own persona.
#[tokio::test]
async fn group_round_runs_each_member_in_its_profile_over_one_transcript() {
    async fn echo(State(requests): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        let system = body["messages"][0]["content"].as_str().unwrap().to_owned();
        let who = if system.contains("You are Ada") { "Ada" } else if system.contains("You are Grace") { "Grace" } else { "nobody" };
        requests.lock().unwrap().push(body);
        let chunks = [json!({"choices":[{"index":0,"delta":{"content":format!("{who} here")},"finish_reason":null}]}), json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})];
        Sse::new(stream::iter(chunks.into_iter().map(|d| Ok(SseEvent::default().data(d.to_string()))).chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))))))
    }
    let seen = Requests::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new().route("/v1/chat/completions", post(echo)).with_state(seen.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url, api_key: String::new(), model: "group".into() };
    let root = tempdir().unwrap();
    let chat = root.path().join("chat");
    std::fs::create_dir_all(&chat).unwrap();
    for (bot, soul) in [("ada", "You are Ada, terse."), ("grace", "You are Grace, kind.")] {
        let profile = root.path().join("profiles").join(bot);
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("SOUL.md"), soul).unwrap();
    }
    for (bot, prompt) in [("ada", "Review this plan"), ("grace", "@Grace — your turn")] {
        let mut session = Session::open_for_profile(&chat, None, &root.path().join("profiles").join(bot)).unwrap();
        let (tx, rx) = async_channel::unbounded();
        let config = config.clone();
        let run = tokio::spawn(async move { session.turn(config, prompt.into(), tx, CancellationToken::new()).await.unwrap(); session });
        while rx.recv().await.is_ok() {}
        let session = run.await.unwrap();
        assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
        drop(session);
    }
    let history = Session::open(&chat).unwrap().history().clone();
    let replies: Vec<_> = history.turns.iter().map(|t| match &t.entries[0] { Entry::Assistant { text, .. } => text.clone(), _ => String::new() }).collect();
    assert_eq!(replies, ["Ada here", "Grace here"], "each member answered in its own persona");
    let second = &seen.lock().unwrap()[1];
    assert!(second["messages"].as_array().unwrap().iter().any(|m| m["content"] == "Ada here"), "Grace sees Ada's reply");
}

/// delegate_task: the parent fans out two children that run in their own saved
/// sessions without the delegation tool; their answers come back as the result.
#[tokio::test]
async fn delegation_runs_children_and_returns_their_answers() {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        let messages = body["messages"].as_array().unwrap().clone();
        let names: Vec<String> = body["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap().to_owned()).collect();
        let first_user = messages.iter().find(|m| m["role"] == "user").unwrap()["content"].as_str().unwrap_or_default().to_owned();
        let last = messages.last().unwrap().clone();
        requests.lock().unwrap().push(json!({"child": first_user.starts_with("You are a subagent"), "tools": names}));
        let chunks = if first_user.starts_with("You are a subagent") {
            let goal = first_user.split("Goal: ").nth(1).unwrap().lines().next().unwrap().to_owned();
            vec![json!({"choices":[{"index":0,"delta":{"content":format!("answer for {goal}")},"finish_reason":"stop"}]})]
        } else if last["role"] == "tool" {
            let result: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
            let summaries: Vec<String> = result["results"].as_array().unwrap().iter().map(|r| r["summary"].as_str().unwrap().to_owned()).collect();
            vec![json!({"choices":[{"index":0,"delta":{"content":summaries.join(" | ")},"finish_reason":"stop"}]})]
        } else {
            let args = json!({"tasks":[{"goal":"alpha"},{"goal":"beta","context":"use beta notes"}]}).to_string();
            vec![json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"d1","type":"function","function":{"name":"delegate_task","arguments":args}}]},"finish_reason":"tool_calls"}]})]
        };
        Sse::new(stream::iter(chunks.into_iter().map(|d| Ok(SseEvent::default().data(d.to_string()))).chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))))))
    }
    let seen = Requests::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new().route("/v1/chat/completions", post(model)).with_state(seen.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url, api_key: String::new(), model: "m".into() };
    let dir = tempdir().unwrap();
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let run = tokio::spawn(async move { session.turn(config, "Split this work".into(), tx, CancellationToken::new()).await.unwrap(); session });
    let mut finished = std::collections::BTreeMap::new();
    while let Ok(event) = rx.recv().await {
        if let Event::Subagent(p) = event { if p.status == "completed" { finished.insert(p.goal.clone(), p.summary.clone().unwrap()); } }
    }
    let session = run.await.unwrap();
    assert_eq!(finished.get("alpha").map(String::as_str), Some("answer for alpha"));
    assert_eq!(finished.get("beta").map(String::as_str), Some("answer for beta"));
    let turn = session.history().turns.last().unwrap();
    assert_eq!(turn.status, Status::Complete);
    let Entry::Assistant { text, .. } = turn.entries.last().unwrap() else { panic!() };
    assert_eq!(text, "answer for alpha | answer for beta");
    let requests = seen.lock().unwrap();
    assert!(requests.iter().filter(|r| r["child"] == true).all(|r| !r["tools"].as_array().unwrap().iter().any(|t| t == "delegate_task")), "children cannot delegate");
    assert!(requests.iter().filter(|r| r["child"] == true).all(|r| !r["tools"].as_array().unwrap().iter().any(|t| t == "skill_manage")), "children cannot stage managed skills");
    assert!(requests.iter().any(|r| r["child"] == false && r["tools"].as_array().unwrap().iter().any(|t| t == "delegate_task")));
    assert_eq!(std::fs::read_dir(dir.path().join("subagents")).unwrap().count(), 2, "each child keeps its own session");
}

/// A batch comes back inside the share of the parent's context it may use: the short answer is
/// untouched, the long one keeps a real share with its complete text under the child's session,
/// and a failed child still reports its id, status and error.
#[tokio::test]
async fn a_delegated_batch_is_bounded_to_the_parents_remaining_context() {
    #[derive(Clone, Default)]
    struct Fixture { seen: Requests, long: Arc<Mutex<String>> }

    async fn model(State(fixture): State<Fixture>, Json(body): Json<Value>) -> Response {
        let messages = body["messages"].as_array().unwrap().clone();
        let prompt = messages.iter().find(|message| message["role"] == "user")
            .and_then(|message| message["content"].as_str()).unwrap_or_default().to_owned();
        let child = prompt.starts_with("You are a subagent");
        fixture.seen.lock().unwrap().push(json!({"child": child, "model": body["model"]}));
        if !child {
            if messages.last().unwrap()["role"] == "tool" {
                return model_reply(json!({"content": "The batch is back."}), "stop");
            }
            let arguments = json!({"tasks": [
                {"goal":"Give the long answer"},
                {"goal":"Give the short answer"},
                {"goal":"Fail on purpose"}
            ]}).to_string();
            return model_reply(json!({"tool_calls":[{
                "index":0,"id":"batch","type":"function",
                "function":{"name":"delegate_task","arguments":arguments}
            }]}), "tool_calls");
        }
        let goal = prompt.split("Goal: ").nth(1).unwrap_or_default().lines().next().unwrap_or_default();
        if goal.contains("Fail on purpose") {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        if goal.contains("Give the long answer") {
            return model_reply(json!({"content": fixture.long.lock().unwrap().clone()}), "stop");
        }
        model_reply(json!({"content":"Short answer kept whole."}), "stop")
    }

    // Twice the parent's window in the prompt: the route is nearly full when the batch returns.
    let long = "見出し: 結果は保存されました。\n".repeat(700);
    let fixture = Fixture { long: Arc::new(Mutex::new(long.clone())), ..Default::default() };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/v1/models", axum::routing::get(|| async { Json(json!({"data":[
            {"id":"parent-model","context_length":32000}
        ]})) }))
        .route("/v1/chat/completions", post(model)).with_state(fixture.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None,
        base_url, api_key: String::new(), model: "parent-model".into() };
    let dir = tempdir().unwrap();
    let mut session = Session::open(dir.path()).unwrap();
    let prompt = format!("Split this work.\n{}", "A filler line the parent already carries.\n".repeat(2_500));
    let (tx, _rx) = async_channel::unbounded();
    tokio::time::timeout(std::time::Duration::from_secs(20),
        session.turn(config, prompt, tx, CancellationToken::new()))
        .await.expect("the parent turn finishes").unwrap();
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);

    let turn = session.history().turns.last().unwrap();
    let result = turn.entries.iter().find_map(|entry| match entry {
        Entry::Tool { name, result, .. } if name == "delegate_task" => Some(result),
        _ => None,
    }).expect("the parent holds the delegation result");
    assert_eq!(serde_json::from_str::<Value>(result).unwrap().to_string(), *result,
        "a bounded batch reaches the parent exactly as the delegation wrote it");
    let payload: Value = serde_json::from_str(result).unwrap();
    let results = payload["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    let delegation = payload["delegation_id"].as_str().unwrap();
    for (index, result) in results.iter().enumerate() {
        assert_eq!(result["id"], format!("{delegation}-{index}"), "ordering and ids are stable");
        assert_eq!(result["task_index"], index);
    }
    assert_eq!(results[0]["goal"], "Give the long answer");
    assert_eq!(results[1]["summary"], "Short answer kept whole.", "a short result is returned intact");
    assert_eq!(results[1]["status"], "completed");
    let fitted = results[0]["summary"].as_str().unwrap();
    assert!(fitted.len() <= 2_000, "{} bytes exceeds the floor a full parent can take", fitted.len());
    assert!(fitted.len() > 1_200, "the long result still keeps a usable share: {}", fitted.len());
    assert!(fitted.contains("結果"), "the head is cut on a character boundary, not mid-glyph");
    assert!(fitted.contains("Summary truncated — full text: "));
    assert_eq!(results[2]["status"], "failed");
    assert!(results[2]["summary"].as_str().unwrap().contains("500"), "the terminal error stays visible");
    let saved = dir.path().join("subagents").join(results[0]["id"].as_str().unwrap()).join("summary.md");
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), long,
        "the complete answer is kept under the child's session");
    let named = fitted.split("full text: ").nth(1).and_then(|rest| rest.split(']').next())
        .expect("the footer names the complete text");
    let named = named.strip_suffix(" (under the profile directory)").unwrap_or(named);
    let named = if std::path::Path::new(named).is_absolute() {
        std::path::PathBuf::from(named)
    } else {
        dir.path().join(named)
    };
    assert_eq!(named, saved, "the footer names where it is");
    assert!(result.len() < 50_000);
}

#[tokio::test]
async fn background_delegation_uses_its_role_route_recovers_results_and_cancels_only_one_child() {
    #[derive(Clone, Default)]
    struct Fixture {
        first_started: Arc<Notify>,
        child_requests: Requests,
    }

    async fn model(State(fixture): State<Fixture>, Json(body): Json<Value>) -> Response {
        let messages = body["messages"].as_array().unwrap();
        if body["model"] == "parent-model" {
            if messages.iter().any(|message| message["role"] == "tool") {
                return model_reply(json!({"content":"The parent can keep going."}), "stop");
            }
            let arguments = json!({"background":true,"tasks":[
                {"goal":"Wait for an operator","role":"research","route":"notes"},
                {"goal":"Return the second answer","role":"research","route":"notes"}
            ]});
            return model_reply(json!({"tool_calls":[{
                "index":0,"id":"background-pair","type":"function",
                "function":{"name":"delegate_task","arguments":arguments.to_string()}
            }]}), "tool_calls");
        }
        assert_eq!(body["model"], "child-model");
        assert_eq!(body["max_tokens"], 128);
        let offered = body["tools"].as_array().into_iter().flatten()
            .any(|tool| tool["function"]["name"] == "terminal");
        assert!(!offered, "the role withdrew terminal tools");
        let holds = messages.iter().any(|message| message["role"] == "user"
            && message["content"].as_str().is_some_and(|text| text.contains("Wait for an operator")));
        fixture.child_requests.lock().unwrap().push(body);
        if holds {
            fixture.first_started.notify_one();
            return std::future::pending::<Response>().await;
        }
        model_reply(json!({"content":"The second answer."}), "stop")
    }

    let fixture = Fixture::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let router = Router::new().route("/v1/chat/completions", post(model)).with_state(fixture.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
    let profile = tempdir().unwrap();
    let changes = json!({"delegation":{
        "routes":{"notes":{"provider":"chat","model":"child-model"}},
        "roles":{"research":{"routes":["notes"],"allow_background":true,
            "max_concurrent":1,"max_turns":2,"timeout_seconds":10,"max_output_tokens":128,
            "terminal_tools":false}}
    }});
    mercury_engine::settings::ProfileSettings::update(profile.path(), changes.as_object().unwrap()).unwrap();
    let directory = profile.path().join("parent");
    let mut session = Session::open_for_profile(&directory, Some(profile.path()), profile.path()).unwrap();
    let controls = session.delegation_controls();
    let (events, _receiver) = async_channel::unbounded();
    let config = Config { base_url, model:"parent-model".into(), api_key:String::new(),
        kind:Default::default(), commandcode_env_zdr: None, cliproxyapi:None };
    tokio::time::timeout(Duration::from_secs(5),
        session.turn(config.clone(), "Start two background children.".into(), events, CancellationToken::new()))
        .await.expect("the parent must not wait for background work").unwrap();
    let queued = session.history().turns[0].entries.iter().find_map(|entry| match entry {
        Entry::Tool { name, result, .. } if name == "delegate_task" => Some(result),
        _ => None,
    }).expect("the parent received its queued delegation");
    let queued: Value = serde_json::from_str(queued).unwrap();
    let delegation = queued["delegation_id"].as_str().unwrap();
    assert!(!delegation.is_empty());
    let children = queued["results"].as_array().unwrap();
    assert_eq!(children.len(), 2);
    for (index, (child, goal)) in children.iter().zip(["Wait for an operator", "Return the second answer"]).enumerate() {
        assert_eq!(child["delegation_id"], delegation);
        assert_eq!(child["task_index"], index);
        assert_eq!(child["task_count"], 2);
        assert_eq!(child["goal"], goal);
        assert_eq!(child["status"], "queued");
        assert_eq!(child["model"], "child-model");
        assert_eq!(child["role"], "research");
        assert_eq!(child["route"], "notes");
        assert_eq!(child["background"], true);
        assert!(child["started_at"].as_i64().unwrap() > 0);
        assert!(child["updated_at"].as_i64().unwrap() > 0);
    }
    tokio::time::timeout(Duration::from_secs(5), fixture.first_started.notified()).await.unwrap();
    // Check task identity separately from the ledger's timestamp order.
    let mut progress = controls.list(None);
    progress.sort_by_key(|child| child.task_index);
    assert_eq!((progress[0].status.as_str(), progress[1].status.as_str()), ("running", "queued"));
    assert_eq!(fixture.child_requests.lock().unwrap().len(), 1);
    assert_eq!(controls.cancel(Some(&progress[0].id)).unwrap(), 1);
    tokio::time::timeout(Duration::from_secs(5), controls.wait_idle()).await.unwrap();
    let listed = controls.list(Some(&progress[0].delegation_id));
    let mut result = listed.clone();
    result.sort_by_key(|child| child.task_index);
    assert_eq!((result[0].status.as_str(), result[1].status.as_str()), ("interrupted", "completed"));
    for (settled, admitted) in result.iter().zip(children) {
        assert_eq!(admitted["id"], settled.id);
        assert_eq!(settled.session_dir, profile.path().join("subagents").join(&settled.id));
    }
    assert_eq!(result[1].summary.as_deref(), Some("The second answer."));
    assert_eq!(fixture.child_requests.lock().unwrap().len(), 2);

    drop(session);
    let reopened = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(session) = Session::open_for_profile(&directory, Some(profile.path()), profile.path()) {
                break session;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    assert_eq!(reopened.delegation_controls().list(None), listed);
    let other = Session::open_for_profile(&profile.path().join("other"), Some(profile.path()), profile.path()).unwrap();
    assert!(other.delegation_controls().list(Some(&result[1].id)).is_empty());
    assert_eq!(other.delegation_controls().cancel(Some(&result[1].id)).unwrap(), 0);

    for (scheduled, unattended) in [(true, false), (false, true)] {
        let directory = profile.path().join(if scheduled { "scheduled" } else { "unattended" });
        let mut rejected = if scheduled {
            Session::open_scheduled(&directory, profile.path(), profile.path()).unwrap()
        } else {
            Session::open_for_profile(&directory, Some(profile.path()), profile.path()).unwrap()
        };
        let (events, _receiver) = async_channel::unbounded();
        let policy = mercury_engine::TurnControls { unattended, ..Default::default() };
        tokio::time::timeout(Duration::from_secs(5), rejected.run_controlled_turn(
            config.clone(), Default::default(), "Start background work.".into(), vec![],
            events, CancellationToken::new(), policy,
        )).await.unwrap().unwrap();
        let refusal = rejected.history().turns[0].entries.iter().find_map(|entry| match entry {
            Entry::Tool { name, result, .. } if name == "delegate_task" => Some(result),
            _ => None,
        }).expect("the delegate tool returned an explanation");
        let refusal: Value = serde_json::from_str(refusal).unwrap();
        assert_eq!(refusal["error"], "Background delegation requires an attended native conversation");
        assert!(rejected.delegation_controls().list(None).is_empty());
        assert_eq!(fixture.child_requests.lock().unwrap().len(), 2);
    }
    server.abort();
}

/// The endpoint reports no window and refuses long requests, as local model servers do.
#[tokio::test]
async fn a_chat_that_outgrows_the_model_is_compressed_and_goes_on() {
    use axum::response::IntoResponse;
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> axum::response::Response {
        let size = body["messages"].to_string().len();
        requests.lock().unwrap().push(body.clone());
        if size > 60_000 {
            return (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"This model's maximum context length is 15000 tokens"}}))).into_response();
        }
        let summary = body["messages"][0]["content"].as_str().unwrap().starts_with("You compress");
        let reply = if summary { "The code word is heron." } else { "ok" };
        let events = [json!({"choices":[{"index":0,"delta":{"content":reply},"finish_reason":"stop"}]}).to_string(), "[DONE]".into()];
        Sse::new(futures_util::stream::iter(events.map(|data| Ok::<_, Infallible>(SseEvent::default().data(data))))).into_response()
    }
    let seen = Requests::default();
    let app = Router::new().route("/v1/chat/completions", post(model)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: format!("http://{}/v1", listener.local_addr().unwrap()), model: "small-local-model".into(), api_key: String::new() };
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempdir().unwrap();
    let mut session = Session::open(dir.path()).unwrap();
    for n in 0..8 {
        if n == 1 {
            std::fs::write(dir.path().join("SOUL.md"), "Edited during ongoing conversation").unwrap();
        }
        let (tx, rx) = async_channel::unbounded();
        let prompt = format!("message {n} the code word is heron {}", "x".repeat(12_000));
        session.turn(config.clone(), prompt, tx, CancellationToken::new()).await.unwrap();
        drop(rx);
        let turn = session.history().turns.last().unwrap();
        assert_eq!(turn.status, Status::Complete, "message {n}");
    }
    assert_eq!(session.history().turns.len(), 8, "the transcript is kept");
    let seen = seen.lock().unwrap();
    let last = seen.last().unwrap()["messages"].to_string();
    assert!(last.contains("The code word is heron.") && !last.contains("message 0"));
    assert_eq!(seen[0]["messages"][0], seen.last().unwrap()["messages"][0]);
    assert_eq!(seen[0]["tools"], seen.last().unwrap()["tools"]);
    drop(seen);
    drop(session);
    // The summary is part of the saved conversation.
    let reopened = Session::open(dir.path()).unwrap();
    assert!(reopened.history().active_summary().is_some());
}

#[tokio::test]
async fn provider_fallback_uses_the_same_prompt_and_ordered_tools() {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> Response {
        let primary = body["model"] == "primary";
        requests.lock().unwrap().push(body);
        if primary {
            return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "Unavailable").into_response();
        }
        model_reply(json!({"content":"Finished on fallback"}), "stop")
    }
    let dir = tempdir().unwrap();
    mercury_engine::settings::ProfileSettings::update(dir.path(), json!({
        "fallback_providers":[{"provider":"chat","model":"secondary"}],
    }).as_object().unwrap()).unwrap();
    let seen = Requests::default();
    let app = Router::new().route("/v1/chat/completions", post(model)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, model: "primary".into(), api_key: String::new(),
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
    };
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let (tx, _rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    session.turn(config, "Keep the prompt on fallback".into(), tx, CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns[0].status, Status::Complete);
    assert_eq!(session.history().turns[0].model, "secondary");
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["model"], "primary");
    assert_eq!(requests[1], requests[0]);
    assert_eq!(requests[2]["model"], "secondary");
    assert_eq!(requests[0]["messages"], requests[2]["messages"]);
    assert_eq!(requests[0]["tools"], requests[2]["tools"]);
    server.abort();
}

#[tokio::test]
async fn a_primary_client_that_cannot_start_sends_the_turn_to_the_next_fallback() {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> Response {
        requests.lock().unwrap().push(body);
        let data = json!({"choices":[{"index":0,"delta":{"content":"Finished on fallback"},"finish_reason":"stop"}]});
        let usage = json!({"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3}});
        Sse::new(stream::iter([
            Ok::<_, Infallible>(SseEvent::default().data(data.to_string())),
            Ok(SseEvent::default().data(usage.to_string())),
            Ok(SseEvent::default().data("[DONE]")),
        ])).into_response()
    }

    let seen = Requests::default();
    let app = Router::new().route("/v1/chat/completions", post(model)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let profile = tempdir().unwrap();
    let chat = tempdir().unwrap();
    std::fs::create_dir_all(profile.path().join("providers")).unwrap();
    std::fs::write(profile.path().join("providers/.sealed-in-tests"), []).unwrap();
    let store = mercury_engine::credentials::EndpointStore::open(&profile.path().join("providers")).unwrap();
    let saved = store.save(None, "Fixture", &Config {
        base_url: format!("{origin}/v1"), model: "secondary".into(), api_key: "fallback-key".into(),
        kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None,
    }).unwrap();
    mercury_engine::settings::ProfileSettings::update(profile.path(), json!({
        "approval_mode": "off",
        "fallback_providers": [
            {"provider": "endpoint:absent", "model": "absent"},
            {"provider": format!("endpoint:{}", saved.id), "model": "secondary"},
        ],
    }).as_object().unwrap()).unwrap();

    // The primary resolves, but its inference client cannot be built without a key.
    let primary = Config {
        kind: mercury_engine::ProviderKind::CommandCode, base_url: mercury_engine::COMMANDCODE.into(),
        model: "primary".into(), api_key: String::new(), commandcode_env_zdr: None, cliproxyapi: None,
    };
    let (tx, events) = async_channel::unbounded();
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    // A delegate's wire belongs to the failed primary, not to the saved OpenAI fallback.
    let controls = mercury_engine::TurnControls {
        delegate_wire: Some(mercury_engine::cliproxyapi::Wire::AnthropicMessages), ..Default::default()
    };
    session.run_controlled_turn(
        primary, Default::default(), "Use the fallback".into(), vec![], tx, CancellationToken::new(), controls,
    ).await.unwrap();

    assert_eq!(session.history().turns[0].status, Status::Complete);
    assert_eq!(session.history().turns[0].model, "secondary");
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1, "the failed primary sends no inference request");
    assert_eq!(requests[0]["model"], "secondary");
    drop(requests);
    let warnings: Vec<String> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event { Event::Warning(message) => Some(message), _ => None })
        .collect();
    assert!(
        warnings.iter().any(|warning| warning.contains("Could not start the primary provider") && warning.contains("secondary")),
        "{warnings:?}"
    );
    let usage = mercury_engine::usage::read(chat.path()).unwrap();
    let record = usage.last().expect("the fallback request reports its usage");
    assert_eq!(record.model, "secondary");
    assert_eq!(record.route, format!("{origin}/v1"));
    assert_eq!((record.usage.input, record.usage.output), (11, 3));
    server.abort();
}

#[tokio::test]
async fn a_tool_free_channel_can_use_a_fallback_without_tools() {
    mercury_cliproxyapi_plugin::register();
    async fn model(State(seen): State<Requests>, Json(body): Json<Value>) -> Response {
        let fallback = body["model"] == "secondary";
        seen.lock().unwrap().push(body);
        if !fallback {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(axum::http::header::RETRY_AFTER, "60")],
                "Fixture rate limit",
            ).into_response();
        }
        model_reply(json!({"content":"Finished on fallback"}), "stop")
    }

    let profile = tempdir().unwrap();
    mercury_engine::settings::ProfileSettings::update(profile.path(), json!({
        "fallback_providers":[{"provider":"chat","model":"secondary"}],
    }).as_object().unwrap()).unwrap();
    let seen = Requests::default();
    let app = Router::new()
        .route("/v1/models", axum::routing::get(|| async { Json(json!({"data":[
            {"id":"primary","owned_by":"fixture"},
            {"id":"vision-primary","owned_by":"fixture","modalities":{"input":["text","image"]}},
            {"id":"secondary","owned_by":"fixture","modalities":{"input":["text"]},
             "capabilities":{"tools":{"supported":false}}}
        ]})) }))
        .route("/v1/chat/completions", post(model)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let config = Config {
        kind: mercury_engine::ProviderKind::CliProxyApi,
        model: "primary".into(), api_key: "fixture-token".into(),
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        ..Default::default()
    };
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let models = mercury_engine::models::discover(config.clone()).await.unwrap();
    let secondary = models.iter().find(|row| row.id == "secondary").unwrap();
    assert_eq!(secondary.supports_tools, Some(false));
    assert_eq!(secondary.supports_vision, Some(false));

    let (tx, _rx) = async_channel::unbounded();
    let mut session = Session::open_channel(&profile.path().join("channel"), profile.path()).unwrap();
    session.turn(config.clone(), "Return text".into(), tx.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns[0].status, Status::Complete);
    assert_eq!(session.history().turns[0].model, "secondary");
    let text_requests = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(text_requests.first().unwrap()["model"], "primary");
    assert_eq!(text_requests.last().unwrap()["model"], "secondary");
    assert!(text_requests.iter().all(|body| body["tools"].as_array().is_none_or(Vec::is_empty)));

    let mut native = Session::open_for_profile(&profile.path().join("native"), None, profile.path()).unwrap();
    native.turn(config.clone(), "Use a tool if needed".into(), tx.clone(), CancellationToken::new()).await.unwrap();
    assert!(matches!(
        &native.history().turns[0].status,
        Status::Failed(reason) if reason.contains("Provider requested a wait")
            && reason.contains("does not advertise tool calling"),
    ));
    assert!(seen.lock().unwrap().is_empty());

    let mut tool_channel = Session::open_channel(&profile.path().join("tool-channel"), profile.path()).unwrap();
    let controls = mercury_engine::TurnControls { channel_tools: true, ..Default::default() };
    tool_channel.run_controlled_turn(
        config.clone(), Default::default(), "Use a tool if needed".into(), vec![],
        tx.clone(), CancellationToken::new(), controls,
    ).await.unwrap();
    assert!(matches!(
        &tool_channel.history().turns[0].status,
        Status::Failed(reason) if reason.contains("Provider requested a wait")
            && reason.contains("does not advertise tool calling"),
    ));
    assert!(seen.lock().unwrap().is_empty());

    let image_dir = profile.path().join("image-channel");
    let mut image_session = Session::open_channel(&image_dir, profile.path()).unwrap();
    let png = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
    ).unwrap();
    let image = mercury_engine::Attachment::capture_bytes(&image_dir, "fixture.png".into(), &png).unwrap();
    let image_config = Config { model: "vision-primary".into(), ..config };
    image_session.turn_with_attachments(
        image_config.clone(), "Inspect the image".into(), vec![image.clone()], tx.clone(), CancellationToken::new(),
    ).await.unwrap();
    assert!(matches!(
        &image_session.history().turns[0].status,
        Status::Failed(reason) if reason.contains("does not advertise image input"),
    ));
    let image_requests = std::mem::take(&mut *seen.lock().unwrap());
    assert!(image_requests.iter().any(|body| body["messages"].to_string().contains("data:image/png")));
    assert!(image_requests.iter().all(|body| body["model"] == "vision-primary"));

    // The previous response left this route in cooldown. Mercury checks the
    // attachment before it can pick a fallback at the start of the next turn.
    image_session.turn_with_attachments(
        image_config, "Check the image again".into(), vec![image], tx, CancellationToken::new(),
    ).await.unwrap();
    assert!(matches!(
        &image_session.history().turns[1].status,
        Status::Failed(reason) if reason.contains("Provider requested a wait")
            && reason.contains("does not advertise image input"),
    ));
    assert!(seen.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn fallback_preflights_the_smaller_reported_context_window() {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> Response {
        let summary = body["messages"][0]["content"].as_str().unwrap().starts_with("You compress");
        let current = body["messages"].as_array().unwrap().iter().any(|m| m["content"] == "current turn marker");
        requests.lock().unwrap().push(body.clone());
        if body["model"] == "primary" && current {
            return (StatusCode::SERVICE_UNAVAILABLE, "Unavailable").into_response();
        }
        model_reply(json!({"content": if summary { "Earlier turns mention heron." } else { "ok" }}), "stop")
    }
    let dir = tempdir().unwrap();
    mercury_engine::settings::ProfileSettings::update(dir.path(), json!({
        "fallback_providers":[{"provider":"chat","model":"secondary"}],
    }).as_object().unwrap()).unwrap();
    let seen = Requests::default();
    let app = Router::new()
        .route("/v1/models", axum::routing::get(|| async { Json(json!({"data":[
            {"id":"primary","context_length":128000}, {"id":"secondary","context_length":12000}
        ]})) }))
        .route("/v1/chat/completions", post(model)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, model:"primary".into(),
        api_key:String::new(), base_url:format!("http://{}/v1", listener.local_addr().unwrap()) };
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    for n in 0..4 {
        session.turn(config.clone(), format!("old turn {n} heron {}", "x".repeat(12_000)), tx.clone(), CancellationToken::new()).await.unwrap();
    }
    session.turn(config, "current turn marker".into(), tx, CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    assert_eq!(session.effective_route().unwrap().model, "secondary");
    let requests = seen.lock().unwrap();
    let fallback_start = requests.iter().position(|r| r["model"] == "secondary").unwrap();
    let primary = &requests[fallback_start - 1];
    assert_eq!(primary["model"], "primary");
    assert!(primary["messages"].to_string().contains("current turn marker"));
    assert!(requests[..fallback_start].iter().all(|r| r["model"] == "primary"));
    let fallback = &requests[fallback_start..];
    assert!(fallback.len() >= 2, "summary must precede the fallback conversational send");
    assert!(fallback.iter().all(|r| r["model"] == "secondary"));
    assert!(fallback[..fallback.len() - 1].iter().all(|r| r["messages"][0]["content"].as_str().unwrap().starts_with("You compress")));
    let conversation = fallback.last().unwrap();
    assert!(!conversation["messages"][0]["content"].as_str().unwrap().starts_with("You compress"));
    let messages = conversation["messages"].to_string();
    assert!(messages.contains("Earlier turns mention heron."));
    assert!(!messages.contains("old turn 0"));
    assert!(messages.contains("current turn marker"));
    assert_eq!(primary["messages"][0], conversation["messages"][0]);
    assert_eq!(primary["tools"], conversation["tools"]);
    server.abort();
}

/// A model that delegates one task, recording which tools each request offered.
async fn delegating_model(State(requests): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let messages = body["messages"].as_array().unwrap().clone();
    let names: Vec<String> = body["tools"].as_array().map(|tools| tools.iter().map(|t| t["function"]["name"].as_str().unwrap().to_owned()).collect()).unwrap_or_default();
    let child = messages.iter().any(|m| m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.starts_with("You are a subagent")));
    requests.lock().unwrap().push(json!({
        "child": child, "tools": names, "system": messages[0]["content"],
        "input": messages[1]["content"],
    }));
    let chunk = if child || messages.last().unwrap()["role"] == "tool" || !names.iter().any(|n| n == "delegate_task") {
        json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]})
    } else {
        let args = if messages.iter().any(|m| m["role"] == "user" && m["content"] == "Reject malformed delegation") {
            json!({"tasks":[{"goal":"benign first task"},{"goal":17},{"goal":"benign last task"}]})
        } else {
            json!({"tasks":[{"goal":"build it"}]})
        }.to_string();
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"d1","type":"function","function":{"name":"delegate_task","arguments":args}}]},"finish_reason":"tool_calls"}]})
    };
    Sse::new(stream::iter([Ok(SseEvent::default().data(chunk.to_string())), Ok(SseEvent::default().data("[DONE]"))]))
}

async fn delegating_server() -> (Config, Requests) {
    let seen = Requests::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new().route("/v1/chat/completions", post(delegating_model)).with_state(seen.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    (Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url, api_key: String::new(), model: "m".into() }, seen)
}

#[tokio::test]
async fn delegation_rejects_malformed_batch_before_dispatch() {
    let (config, seen) = delegating_server().await;
    let dir = tempdir().unwrap();
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.turn(config, "Reject malformed delegation".into(), tx, CancellationToken::new()),
    ).await.expect("parent turn should finish within five seconds").unwrap();
    let mut subagent_events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let Event::Subagent(progress) = event { subagent_events.push(progress); }
    }

    assert!(subagent_events.is_empty(), "invalid batches must not publish child progress");
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 2, "only the parent's tool request and follow-up inference should run");
    assert!(requests.iter().all(|request| request["child"] == false), "no child inference should run: {requests:?}");
    drop(requests);

    let turn = session.history().turns.last().unwrap();
    assert_eq!(turn.status, Status::Complete);
    let tool_result = turn.entries.iter().find_map(|entry| match entry {
        Entry::Tool { name, result, .. } if name == "delegate_task" => Some(result),
        _ => None,
    }).expect("parent turn should contain the delegate_task result");
    let payload: Value = serde_json::from_str(tool_result).unwrap();
    assert!(payload["error"].is_string(), "the parent should receive an error: {payload}");
    assert_eq!(payload["task_index"], 1, "the malformed goal is at zero-based index 1");
    match std::fs::read_dir(dir.path().join("subagents")) {
        Ok(mut children) => assert!(children.next().is_none(), "an invalid batch must not save child sessions"),
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
    }
}

#[tokio::test]
async fn a_delegated_child_can_run_commands_when_its_parent_can() {
    let (config, seen) = delegating_server().await;
    let dir = tempdir().unwrap();
    let mut session = Session::open(dir.path()).unwrap();
    assert!(session.process_controls().is_none());
    session.enable_local_processes("conversation").unwrap();
    assert!(session.process_controls().is_some());
    let (tx, rx) = async_channel::unbounded();
    let run = tokio::spawn(async move { session.turn(config, "Build and test".into(), tx, CancellationToken::new()).await.unwrap() });
    while rx.recv().await.is_ok() {}
    run.await.unwrap();
    let requests = seen.lock().unwrap();
    let child: Vec<_> = requests.iter().filter(|r| r["child"] == true).collect();
    assert!(!child.is_empty(), "the task was delegated");
    assert!(child.iter().all(|r| r["tools"].as_array().unwrap().iter().any(|t| t == "terminal")), "{child:?}");
}

#[tokio::test]
async fn a_channel_turn_does_not_delegate_past_its_limits() {
    let (config, seen) = delegating_server().await;
    let dir = tempdir().unwrap();
    let mut session = Session::open_channel(&dir.path().join("chat"), dir.path()).unwrap();
    let controls = mercury_engine::TurnControls {
        channel_tools: true,
        channel_policy: mercury_engine::ChannelTurnPolicy {
            prompt: Some("Authorized room instructions".into()), ..Default::default()
        },
        ..Default::default()
    };
    let (tx, _rx) = async_channel::unbounded();
    session.run_controlled_turn(config.clone(), Default::default(), "Split this work".into(), vec![], tx.clone(), CancellationToken::new(), controls).await.unwrap();
    session.run_controlled_turn(config, Default::default(), "Restricted channel message".into(), vec![], tx, CancellationToken::new(), Default::default()).await.unwrap();
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r["child"] == false && !r["tools"].as_array().unwrap().iter().any(|t| t == "delegate_task")), "{requests:?}");
    assert!(requests[0]["system"].as_str().unwrap().contains("Authorized room instructions"));
    assert_eq!(requests[0]["input"], "Split this work");
    assert!(!requests[1]["system"].as_str().unwrap().contains("Authorized room instructions"));
    assert!(requests[1]["tools"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn ineligible_turns_refuse_forced_managed_skill_proposals() {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>)
        -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        let last = body["messages"].as_array().unwrap().last().unwrap();
        let (delta, finish_reason) = if last["role"] == "tool" {
            (json!({"content":"Finished"}), "stop")
        } else {
            let arguments = json!({
                "action":"propose",
                "operations":[{
                    "name":"fixture", "action":"create",
                    "files":[{"action":"put","path":"SKILL.md","content":"---\nname: fixture\ndescription: Example\n---\n# Test procedure\n"}]
                }]
            });
            (json!({"tool_calls":[{"index":0,"id":"managed-draft","type":"function","function":{
                "name":"skill_manage","arguments":arguments.to_string()
            }}]}), "tool_calls")
        };
        requests.lock().unwrap().push(body);
        let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish_reason}]});
        Sse::new(stream::iter([
            Ok(SseEvent::default().data(frame.to_string())),
            Ok(SseEvent::default().data("[DONE]")),
        ]))
    }

    let requests = Requests::default();
    let app = Router::new().route("/v1/chat/completions", post(model)).with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "fixture".into(),
        api_key: String::new(),
    };
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });

    for mode in ["unattended", "scheduled", "channel", "restricted", "disabled"] {
        let profile = tempdir().unwrap();
        let chat = tempdir().unwrap();
        let settings = json!({"approval_mode":"off","skill_tools":mode != "disabled"});
        mercury_engine::settings::ProfileSettings::update(profile.path(), settings.as_object().unwrap()).unwrap();
        let mut session = match mode {
            "scheduled" => Session::open_scheduled(chat.path(), chat.path(), profile.path()),
            "channel" => Session::open_channel(chat.path(), profile.path()),
            _ => Session::open_for_profile(chat.path(), None, profile.path()),
        }.unwrap();
        let controls = mercury_engine::TurnControls {
            unattended: mode == "unattended",
            restricted: mode == "restricted",
            channel_tools: mode == "channel",
            ..Default::default()
        };
        let (tx, _rx) = async_channel::unbounded();
        session.run_controlled_turn(
            config.clone(), Default::default(), mode.into(), vec![], tx, CancellationToken::new(), controls,
        ).await.unwrap();
        let turn = &session.history().turns[0];
        if mode == "restricted" {
            assert!(matches!(
                &turn.status, Status::Failed(message)
                    if message == "This conversation cannot execute tool calls"
            ), "{mode}: forced proposal should fail before executing a tool");
        } else {
            assert_eq!(turn.status, Status::Complete, "{mode}");
            assert!(turn.entries.iter().any(|entry| {
                matches!(entry, Entry::Tool { name, approved: false, .. } if name == "skill_manage")
            }), "{mode}: forced proposal should be refused");
        }
        assert!(mercury_engine::managed_skills::Store::new(profile.path()).reviews().unwrap().is_empty());
    }
    assert!(requests.lock().unwrap().iter().all(|request| {
        request["tools"].as_array().is_none_or(|tools| {
            tools.iter().all(|tool| tool["function"]["name"] != "skill_manage")
        })
    }));
    server.abort();
}

/// Each conversation pins the project instructions of its own workspace when
/// its prompt is first built. A later edit reaches new conversations, while a
/// running or resumed one keeps a stable prompt.
#[tokio::test]
async fn conversations_pin_the_instructions_of_their_own_worktree() {
    async fn capture(State(requests): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        requests.lock().unwrap().push(body);
        let chunks = [json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":null}]}), json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})];
        Sse::new(stream::iter(chunks.into_iter().map(|d| Ok(SseEvent::default().data(d.to_string()))).chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))))))
    }
    let seen = Requests::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new().route("/v1/chat/completions", post(capture)).with_state(seen.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url, api_key: String::new(), model: "fixture".into() };
    let root = tempdir().unwrap();
    let profile = root.path().join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    let mut worktrees = Vec::new();
    for name in ["main", "feature"] {
        let tree = root.path().join(name);
        std::fs::create_dir_all(tree.join(".git")).unwrap();
        std::fs::write(tree.join("AGENTS.md"), format!("Instructions for the {name} worktree.")).unwrap();
        worktrees.push(tree);
    }
    async fn ask(chat: &std::path::Path, workspace: &std::path::Path, profile: &std::path::Path, config: &Config) {
        let mut session = Session::open_for_profile(chat, Some(workspace), profile).unwrap();
        let (tx, rx) = async_channel::unbounded();
        let config = config.clone();
        let run = tokio::spawn(async move { session.turn(config, "hello".into(), tx, CancellationToken::new()).await.unwrap(); });
        while rx.recv().await.is_ok() {}
        run.await.unwrap();
    }
    let system = |index: usize| seen.lock().unwrap()[index]["messages"][0]["content"].as_str().unwrap().to_owned();
    for (index, tree) in worktrees.iter().enumerate() {
        ask(&root.path().join(format!("chat-{index}")), tree, &profile, &config).await;
    }
    assert!(system(0).contains("Instructions for the main worktree.") && !system(0).contains("feature worktree"));
    assert!(system(1).contains("Instructions for the feature worktree.") && !system(1).contains("main worktree"));

    std::fs::write(worktrees[0].join("AGENTS.md"), "Edited main instructions.").unwrap();
    ask(&root.path().join("chat-0"), &worktrees[0], &profile, &config).await;
    assert_eq!(system(2), system(0), "a resumed conversation keeps its pinned instructions");
    ask(&root.path().join("chat-2"), &worktrees[0], &profile, &config).await;
    assert!(system(3).contains("Edited main instructions."), "a new conversation reads the edit");
}

#[tokio::test]
async fn only_native_bot_chat_claims_mail_and_settles_a_visible_answer() {
    use mercury_engine::{TurnControls, bot_relay};

    const PARTIAL_REPLY: &str = "Partial reply";

    async fn model(State(seen): State<Requests>, Json(body): Json<Value>) -> Response {
        let messages = body["messages"].as_array().unwrap();
        let user = messages.iter().rev().find(|message| message["role"] == "user").unwrap();
        let prompt = user["content"].as_str().unwrap().lines().next();
        let after_tool = messages.last().unwrap()["role"] == "tool";
        if prompt == Some("Interrupt after text") {
            use futures_util::StreamExt as _;
            let chunk = json!({"choices":[{"index":0,"delta":{"content":PARTIAL_REPLY},"finish_reason":null}]});
            seen.lock().unwrap().push(body);
            let events = stream::iter([Ok::<_, Infallible>(SseEvent::default().data(chunk.to_string()))])
                .chain(stream::pending());
            return Sse::new(events).into_response();
        }
        let (delta, finish) = match (prompt, after_tool) {
            (Some("Plain chat" | "Channel chat" | "Bot chat" | "Next turn"), false) => (json!({
                "content":"I'll let research know.",
                "tool_calls":[{"index":0,"id":"dm","type":"function","function":{
                    "name":"message_agent",
                    "arguments":json!({"target":"research","message":"Fixture-only note","cancel":"  "}).to_string()
                }}],
            }), "tool_calls"),
            (Some("Stay silent"), false) => (json!({
                "content":"I'll check the time first.",
                "tool_calls":[{"index":0,"id":"clock","type":"function",
                    "function":{"name":"get_current_time","arguments":"{}"}}],
            }), "tool_calls"),
            (Some("Stay silent"), true) => (json!({"content":" NO_REPLY "}), "stop"),
            (Some("Send whitespace"), _) => (json!({"content":"   "}), "stop"),
            (Some("Fail after text"), _) => (json!({"content":PARTIAL_REPLY}), "error"),
            _ => (json!({"content":"Team result"}), "stop"),
        };
        seen.lock().unwrap().push(body);
        model_reply(delta, finish)
    }

    let seen = Requests::default();
    let router = Router::new().route("/v1/chat/completions", post(model)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
    let config = Config {
        kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None,
        base_url, api_key: String::new(), model: "turn-test".into(),
    };
    let dir = tempdir().unwrap();
    let root = dir.path();
    let teammate = root.join("profiles/research");
    std::fs::create_dir_all(&teammate).unwrap();
    let enqueue = |id, expects_reply| {
        bot_relay::write_delivery(root, "default", "hermes", Some("teammate"), id, "Teammate request",
            &json!({"message":"Teammate request","expects_reply":expects_reply})).unwrap();
    };
    let receipt = |id| bot_relay::find_receipt(root, id, Some("default")).unwrap().receipt;
    let reply_path = |id| root.join("bot_relay").join("replies").join(format!("{id}.json"));
    let mail_visible = |session: &Session| {
        session.history().turns.last().unwrap().context.contains("Teammate request")
    };
    enqueue("expects-answer", true);
    enqueue("notify-only", false);
    let (tx, rx) = async_channel::unbounded();

    let mut plain = Session::open_for_profile(&root.join("plain"), Some(root), root).unwrap();
    plain.turn(config.clone(), "Plain chat".into(), tx.clone(), CancellationToken::new()).await.unwrap();
    assert!(!mail_visible(&plain));
    assert!(plain.history().turns.last().unwrap().entries.iter().any(|entry|
        matches!(entry, Entry::Tool { name, approved: false, .. } if name == "message_agent")));
    assert!(!teammate.join("bot_relay/inbox").exists());
    assert_eq!(receipt("expects-answer")["status"], "queued");

    let mut channel = Session::open_channel(&root.join("channel"), root).unwrap();
    channel.set_bot_chat("default".into());
    channel.run_controlled_turn(config.clone(), Default::default(), "Channel chat".into(), vec![],
        tx.clone(), CancellationToken::new(), TurnControls { channel_tools: true, ..Default::default() }).await.unwrap();
    assert!(!mail_visible(&channel));
    assert!(channel.history().turns.last().unwrap().entries.iter().any(|entry|
        matches!(entry, Entry::Tool { name, approved: false, .. } if name == "message_agent")));
    assert!(!teammate.join("bot_relay/inbox").exists());
    assert_eq!(receipt("expects-answer")["status"], "queued");

    // Enabling Bot Chat must refresh the system prompt and tool snapshot of a saved plain chat.
    drop(plain);
    let mut bot = Session::open_for_profile(&root.join("plain"), Some(root), root).unwrap();
    bot.set_bot_chat("default".into());
    bot.turn(config.clone(), "Bot chat".into(), tx.clone(), CancellationToken::new()).await.unwrap();
    assert!(mail_visible(&bot));
    let delivery = |bot: &Session| -> Value {
        bot.history().turns.last().unwrap().entries.iter().find_map(|entry| match entry {
            Entry::Tool { name, approved: true, result, .. } if name == "message_agent" =>
                Some(serde_json::from_str(result).unwrap()),
            _ => None,
        }).expect("Bot Chat dispatched message_agent")
    };
    let outbound = delivery(&bot);
    assert_eq!(outbound["status"], "queued");
    let id = outbound["delivery_id"].as_str().unwrap();
    let sent = bot_relay::find_receipt(root, id, Some("research")).unwrap().receipt;
    assert_eq!(sent["status"], "queued");
    assert_eq!(sent["author"]["id"], "bot:default");
    assert!(sent["message"].as_str().unwrap().contains("Fixture-only note"));
    assert_eq!(receipt("expects-answer")["status"], "settled");
    let reply: Value = serde_json::from_slice(&std::fs::read(reply_path("expects-answer")).unwrap()).unwrap();
    assert_eq!(reply["reply"], "Team result");
    assert_eq!(receipt("notify-only")["status"], "claimed");
    assert!(!reply_path("notify-only").exists());
    let teammate_reply = "The research is ready.";
    bot_relay::write_reply(&root.join("bot_relay"), id, teammate_reply, "", "").unwrap();
    bot_relay::settle_receipt(&teammate, id, teammate_reply);
    bot.turn(config.clone(), "Next turn".into(), tx.clone(), CancellationToken::new()).await.unwrap();
    assert!(!mail_visible(&bot));
    assert!(bot.history().turns.last().unwrap().context.contains(teammate_reply));
    assert!(!reply_path(id).exists());
    assert_eq!(delivery(&bot)["reason"], "chain_refused", "a reply cannot restart the same exchange");
    bot.turn(config.clone(), "Bot chat".into(), tx.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(delivery(&bot)["status"], "queued", "a new human turn resets the chain");

    for (id, prompt, answer) in [("silent", "Stay silent", " NO_REPLY "), ("blank", "Send whitespace", "   ")] {
        enqueue(id, true);
        bot.turn(config.clone(), prompt.into(), tx.clone(), CancellationToken::new()).await.unwrap();
        let turn = bot.history().turns.last().unwrap();
        assert!(!turn.context.contains(teammate_reply));
        assert!(matches!(turn.status, Status::Complete));
        assert!(matches!(turn.entries.last(), Some(Entry::Assistant { text, .. }) if text == answer));
        if id == "silent" {
            assert!(turn.entries.iter().any(|entry|
                matches!(entry, Entry::Tool { name, approved: true, .. } if name == "get_current_time")));
        }
        assert!(mail_visible(&bot));
        assert_eq!(receipt(id)["status"], "claimed");
        assert!(!reply_path(id).exists());
    }

    enqueue("blocked-reply", true);
    std::fs::create_dir(reply_path("blocked-reply")).unwrap();
    bot.turn(config.clone(), "Try to publish a reply".into(), tx.clone(), CancellationToken::new()).await.unwrap();
    assert!(matches!(bot.history().turns.last().unwrap().status, Status::Complete));
    assert_eq!(receipt("blocked-reply")["status"], "claimed");
    assert!(!reply_path("blocked-reply").is_file());
    assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event|
        matches!(event, Event::Warning(message) if message.contains("Could not publish the Bot Chat reply")
            && message.contains("blocked-reply"))));

    let check_unsettled_partial_reply = |session: &Session, id| {
        let turn = session.history().turns.last().unwrap();
        assert!(matches!(turn.entries.last(), Some(Entry::Assistant { text, .. }) if text == PARTIAL_REPLY));
        assert_eq!(receipt(id)["status"], "claimed");
        assert!(!reply_path(id).exists());
    };
    enqueue("failed", true);
    bot.turn(config.clone(), "Fail after text".into(), tx, CancellationToken::new()).await.unwrap();
    assert!(matches!(bot.history().turns.last().unwrap().status, Status::Failed(_)));
    check_unsettled_partial_reply(&bot, "failed");

    enqueue("interrupted", true);
    let (interrupt_tx, interrupt_rx) = async_channel::unbounded();
    let cancel = CancellationToken::new();
    let (result, ()) = tokio::join!(
        bot.turn(config, "Interrupt after text".into(), interrupt_tx, cancel.clone()),
        async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Ok(event) = interrupt_rx.recv().await {
                    if matches!(event, Event::Text(text) if text == PARTIAL_REPLY) {
                        cancel.cancel();
                        return;
                    }
                }
                panic!("interrupted turn never streamed its first text");
            }).await.expect("model should stream before interruption");
        },
    );
    result.unwrap();
    assert!(matches!(bot.history().turns.last().unwrap().status, Status::Interrupted));
    check_unsettled_partial_reply(&bot, "interrupted");

    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 16);
    let has_message_tool = |request: &Value| {
        request["tools"].as_array().into_iter().flatten().any(|tool| tool["function"]["name"] == "message_agent")
    };
    assert!(!has_message_tool(&requests[0]));
    assert!(!has_message_tool(&requests[2]));
    assert!(has_message_tool(&requests[4]));
    let has_bot_roster = |request: &Value| {
        request["messages"].as_array().unwrap().iter().any(|message| message["role"] == "system"
            && message["content"].as_str().unwrap().contains("## Messaging other agents"))
    };
    assert!(!has_bot_roster(&requests[0]));
    assert!(!has_bot_roster(&requests[2]));
    assert!(has_bot_roster(&requests[4]));
    assert!(requests[4]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str().unwrap().contains("Teammate request"));
    assert!(requests[6]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str().unwrap().contains(teammate_reply));
}
