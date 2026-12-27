use axum::{
    Json, Router,
    extract::{Query, State},
    response::{
        IntoResponse,
        sse::{Event as SseEvent, Sse},
    },
    routing::{get, post},
};
use base64::Engine as _;
use futures_util::stream;
use mercury_engine::{
    CancellationToken, Config, Entry, Event, Session, Status, ToolCall,
    media_tools::{ImageOutput, ImagePlugin},
    settings::ProfileSettings,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex},
};

const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
];
const WAV: &[u8] = b"RIFF\x24\0\0\0WAVEfmt ";

type Reply = Box<dyn Fn(&Value) -> (Value, String) + Send + Sync>;

struct Model {
    seen: Mutex<Vec<Value>>,
    reply: Reply,
}

impl Model {
    fn new(reply: impl Fn(&Value) -> (Value, String) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            reply: Box::new(reply),
        })
    }

    fn bodies(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }
}

async fn model_handler(State(model): State<Arc<Model>>, Json(body): Json<Value>) -> axum::response::Response {
    // An image-generation exchange shares the model endpoint and expects a JSON reply.
    if body["modalities"].is_array() {
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(PNG)
        );
        return Json(json!({"choices": [{"message": {"images": [{"image_url": {"url": url}}]}}]})).into_response();
    }
    // A vision exchange sends the image as content parts on the shared model endpoint.
    if body["messages"].as_array().and_then(|messages| messages.first()).is_some_and(|message| message["content"].is_array()) {
        return Json(json!({"choices": [{"message": {"content": "a square fixture"}}]})).into_response();
    }
    model.seen.lock().unwrap().push(body.clone());
    let (delta, finish) = (model.reply)(&body);
    let data = json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    Sse::new(stream::iter([
        Ok::<_, Infallible>(SseEvent::default().data(data.to_string())),
        Ok::<_, Infallible>(SseEvent::default().data("[DONE]")),
    ]))
    .into_response()
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{address}")
}

fn offers(body: &Value, name: &str) -> bool {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|tool| tool["function"]["name"] == name)
}

fn tool_call(name: &str, arguments: Value) -> Value {
    json!({"tool_calls": [{
        "index": 0, "id": format!("{name}-call"), "type": "function",
        "function": {"name": name, "arguments": arguments.to_string()}
    }]})
}

fn config(base_url: String) -> Config {
    Config {
        base_url,
        model: "fixture".into(),
        api_key: "fixture-key".into(),
        ..Default::default()
    }
}

async fn search_fixture() -> (String, Arc<Mutex<Vec<HashMap<String, String>>>>) {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new()
        .route(
            "/search",
            get(|State(hits): State<Arc<Mutex<Vec<HashMap<String, String>>>>>, Query(params): Query<HashMap<String, String>>| async move {
                hits.lock().unwrap().push(params);
                Json(json!({"results": [
                    {"title": "Mercury port", "url": "https://example.fixture/mercury", "content": "A Rust rewrite of the agent."},
                    {"title": "Other", "url": "https://example.fixture/other", "content": "Unused."}
                ]}))
            }),
        )
        .with_state(hits.clone());
    (serve(router).await, hits)
}

#[tokio::test]
async fn web_search_is_offered_from_the_configured_route_and_cited_in_the_answer() {
    let (search, hits) = search_fixture().await;
    let model = Model::new(|body| {
        let messages = body["messages"].as_array().unwrap();
        let last = messages.last().unwrap();
        if last["role"] == "tool" {
            let text = last["content"].to_string();
            assert!(text.contains("https://example.fixture/mercury"), "{text}");
            assert!(text.contains("1. Mercury port — https://example.fixture/mercury"), "{text}");
            (json!({"content": "Per https://example.fixture/mercury the port is a Rust rewrite."}), "stop".into())
        } else {
            assert!(offers(body, "web_search"));
            assert!(offers(body, "web_extract"));
            assert!(offers(body, "vision_analyze"), "vision runs on this loopback route");
            (tool_call("web_search", json!({"query": "mercury rewrite", "limit": 1})), "tool_calls".into())
        }
    });
    let model_origin = serve(Router::new().route("/v1/chat/completions", post(model_handler)).with_state(model.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    ProfileSettings::update(dir.path(), json!({"approval_mode": "off", "web_search_url": search}).as_object().unwrap()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    let task = tokio::spawn(async move {
        session.turn(config(format!("{model_origin}/v1")), "Search for the port.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(event) = rx.recv().await {
        assert!(!matches!(event, Event::Approval { .. }), "default approval mode does not interrupt web search");
    }
    let session = task.await.unwrap();
    let saved = session.history();
    let turn = &saved.turns[0];
    assert_eq!(turn.status, Status::Complete);
    let Entry::Tool { name, approved: true, result, content, .. } = &turn.entries[1] else {
        panic!("expected the web_search tool result");
    };
    assert_eq!(name, "web_search");
    assert!(result.contains("https://example.fixture/mercury"));
    assert!(content.is_none(), "search text stores no media attachment");
    let bodies = model.bodies();
    assert_eq!(bodies.len(), 2);
    let hits = hits.lock().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["q"], "mercury rewrite");
    assert_eq!(hits[0]["format"], "json");
}

#[tokio::test]
async fn vision_analyze_sends_the_workspace_image_and_stores_tool_media() {
    let model = Model::new(|body| {
        let messages = body["messages"].as_array().unwrap();
        let tool = messages.iter().rev().find(|message| message["role"] == "tool");
        if let Some(last) = tool {
            assert!(last["content"].as_str().is_some_and(|text| text.contains("a square fixture")), "{}", last["content"]);
            (json!({"content": "It is a square fixture."}), "stop".into())
        } else {
            assert!(offers(body, "vision_analyze"));
            let serialized = messages[0]["content"].to_string();
            assert!(!serialized.contains("data:image/png;base64"), "tool media is not in the first request");
            (tool_call("vision_analyze", json!({"image_url": "chart.png", "question": "what shape?"})), "tool_calls".into())
        }
    });
    let model_origin = serve(Router::new().route("/v1/chat/completions", post(model_handler)).with_state(model.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    ProfileSettings::update(dir.path(), json!({"approval_mode": "off"}).as_object().unwrap()).unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("chart.png"), PNG).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    let task = tokio::spawn(async move {
        session.turn(config(format!("{model_origin}/v1")), "What is in chart.png?".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(_event) = rx.recv().await {}
    let session = task.await.unwrap();
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    let Entry::Tool { name, approved: true, result, content, .. } = &turn.entries[1] else {
        panic!("expected vision result");
    };
    assert_eq!(name, "vision_analyze");
    assert!(result.contains("\"answer\":\"a square fixture\""), "{result}");
    assert!(content.is_none(), "a text answer stores no new media attachment");
    let bodies = model.bodies();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1].to_string().contains("a square fixture"));
}

struct Speech {
    seen: Mutex<Vec<Value>>,
}

async fn speech_handler(State(seen): State<Arc<Speech>>, Json(body): Json<Value>) -> ([(axum::http::header::HeaderName, &'static str); 1], Vec<u8>) {
    seen.seen.lock().unwrap().push(body);
    ([(axum::http::header::CONTENT_TYPE, "audio/wav")], WAV.to_vec())
}

#[tokio::test]
async fn text_to_speech_turn_stores_a_deliverable_audio_attachment() {
    let speech = Arc::new(Speech { seen: Mutex::new(Vec::new()) });
    let model = Model::new(|body| {
        let messages = body["messages"].as_array().unwrap();
        let tool = messages.iter().rev().find(|message| message["role"] == "tool");
        if let Some(last) = tool {
            assert!(last["content"].to_string().contains("Speech saved as a tool attachment."), "{}", last["content"]);
            (json!({"content": "Audio is ready."}), "stop".into())
        } else {
            assert!(offers(body, "text_to_speech"));
            assert!(!offers(body, "image_generate"), "no image plugin is registered for this turn");
            (tool_call("text_to_speech", json!({"text": "hello from the fixture"})), "tool_calls".into())
        }
    });
    let origin = serve(
        Router::new()
            .route("/v1/chat/completions", post(model_handler).with_state(model.clone()))
            .route("/v1/audio/speech", post(speech_handler).with_state(speech.clone())),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    ProfileSettings::update(dir.path(), json!({"approval_mode": "off", "speech_model": "tts-fixture"}).as_object().unwrap()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    let task = tokio::spawn(async move {
        session.turn(config(format!("{origin}/v1")), "Speak hello.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(_event) = rx.recv().await {}
    let session = task.await.unwrap();
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete, "{turn:?}");
    let Entry::Tool { name, approved: true, content: Some(content), .. } = &turn.entries[1] else {
        panic!("expected speech result");
    };
    assert_eq!(name, "text_to_speech");
    let files: Vec<_> = content.attachments().collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].media_type, "audio/wav");
    assert_eq!(files[0].tool_media(dir.path()).unwrap(), WAV);
    let requests = speech.seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["model"], "tts-fixture");
    assert_eq!(requests[0]["input"], "hello from the fixture");
}

#[tokio::test]
async fn stale_web_call_is_not_offered_and_never_reaches_the_provider() {
    let (search, hits) = search_fixture().await;
    let model = Model::new(|body| {
        let messages = body["messages"].as_array().unwrap();
        let last = messages.last().unwrap();
        if last["role"] == "tool" {
            assert!(last["content"].as_str().is_some_and(|text| text.contains("Tool is unavailable for this turn")), "{}", last["content"]);
            (json!({"content": "unavailable as expected"}), "stop".into())
        } else {
            assert!(!offers(body, "web_search"), "disabled route must not be advertised");
            assert!(!offers(body, "web_extract"));
            (tool_call("web_search", json!({"query": "stale"})), "tool_calls".into())
        }
    });
    let model_origin = serve(Router::new().route("/v1/chat/completions", post(model_handler)).with_state(model.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    ProfileSettings::update(dir.path(), json!({"approval_mode": "off", "web_tools": false, "web_search_url": search}).as_object().unwrap()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    let task = tokio::spawn(async move {
        session.turn(config(format!("{model_origin}/v1")), "Search stale.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(_event) = rx.recv().await {}
    let session = task.await.unwrap();
    assert_eq!(session.history().turns[0].status, Status::Complete);
    assert!(hits.lock().unwrap().is_empty(), "a stale call sends no request");
}

#[tokio::test]
async fn manual_approval_confirms_web_search_before_any_request() {
    let (search, hits) = search_fixture().await;
    let model = Model::new(|body| {
        let messages = body["messages"].as_array().unwrap();
        let last = messages.last().unwrap();
        if last["role"] == "tool" {
            assert!(last["content"].to_string().contains("https://example.fixture/mercury"));
            (json!({"content": "approved and searched"}), "stop".into())
        } else {
            (tool_call("web_search", json!({"query": "approved"})), "tool_calls".into())
        }
    });
    let model_origin = serve(Router::new().route("/v1/chat/completions", post(model_handler)).with_state(model.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    ProfileSettings::update(dir.path(), json!({"approval_mode": "manual", "approval_timeout": 30, "web_search_url": search}).as_object().unwrap()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    let task = tokio::spawn(async move {
        session.turn(config(format!("{model_origin}/v1")), "Search approved.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    let mut approvals = 0;
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { call: ToolCall { name, .. }, answer, .. } = event {
            assert_eq!(name, "web_search");
            assert!(hits.lock().unwrap().is_empty(), "no request before approval");
            approvals += 1;
            answer.send(true).await.unwrap();
        }
    }
    let session = task.await.unwrap();
    assert_eq!(approvals, 1);
    assert_eq!(hits.lock().unwrap().len(), 1);
    assert_eq!(session.history().turns[0].status, Status::Complete);
}

#[tokio::test]
async fn manual_approval_denial_runs_no_request_and_reports_the_denial() {
    let (search, hits) = search_fixture().await;
    let model = Model::new(|body| {
        let messages = body["messages"].as_array().unwrap();
        let tool = messages.iter().rev().find(|message| message["role"] == "tool");
        if let Some(last) = tool {
            assert!(last["content"].as_str().is_some_and(|text| text.contains("The user denied this tool request")), "{}", last["content"]);
            (json!({"content": "denied as expected"}), "stop".into())
        } else {
            (tool_call("web_search", json!({"query": "denied"})), "tool_calls".into())
        }
    });
    let model_origin = serve(Router::new().route("/v1/chat/completions", post(model_handler)).with_state(model.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    ProfileSettings::update(dir.path(), json!({"approval_mode": "manual", "approval_timeout": 30, "web_search_url": search}).as_object().unwrap()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    let task = tokio::spawn(async move {
        session.turn(config(format!("{model_origin}/v1")), "Search denied.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    let mut approvals = 0;
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { call: ToolCall { name, .. }, answer, .. } = event {
            assert_eq!(name, "web_search");
            approvals += 1;
            answer.send(false).await.unwrap();
        }
    }
    let session = task.await.unwrap();
    assert_eq!(approvals, 1);
    assert!(hits.lock().unwrap().is_empty(), "a denied call sends no request");
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    let Entry::Tool { approved: false, result, .. } = &turn.entries[1] else { panic!("expected denied tool entry") };
    assert!(result.contains("The user denied this tool request"));
}

#[tokio::test]
async fn approval_is_refused_when_the_route_changes_while_waiting() {
    let (search, hits) = search_fixture().await;
    let model = Model::new(|body| {
        let messages = body["messages"].as_array().unwrap();
        let last = messages.last().unwrap();
        if last["role"] == "tool" {
            assert!(last["content"].as_str().is_some_and(|text| text.contains("Tool is unavailable for this turn")), "{}", last["content"]);
            (json!({"content": "route changed under the approval"}), "stop".into())
        } else {
            (tool_call("web_search", json!({"query": "changed"})), "tool_calls".into())
        }
    });
    let model_origin = serve(Router::new().route("/v1/chat/completions", post(model_handler)).with_state(model.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    ProfileSettings::update(dir.path(), json!({"approval_mode": "manual", "approval_timeout": 30, "web_search_url": search}).as_object().unwrap()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    let profile = dir.path().to_path_buf();
    let task = tokio::spawn(async move {
        session.turn(config(format!("{model_origin}/v1")), "Search changed.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { answer, .. } = event {
            ProfileSettings::update(&profile, json!({"web_search_url": ""}).as_object().unwrap()).unwrap();
            answer.send(true).await.unwrap();
        }
    }
    let session = task.await.unwrap();
    assert_eq!(session.history().turns[0].status, Status::Complete);
    assert!(hits.lock().unwrap().is_empty(), "a changed destination is never called");
}

#[tokio::test]
async fn image_generate_is_absent_without_the_plugin_and_runs_when_registered() {
    let model = Model::new(|body| {
        let messages = body["messages"].as_array().unwrap();
        let generation = offers(body, "image_generate");
        assert!(offers(body, "vision_analyze"));
        let start = messages.iter().rposition(|message| {
            message["role"] == "user" && message["content"].as_str().is_some_and(|text| text.contains("Make an image"))
        }).unwrap_or(0);
        let results: String = messages[start + 1..].iter().filter(|message| message["role"] == "tool").map(|message| message["content"].to_string()).collect();
        let current_handled = !results.is_empty();
        if current_handled {
            (json!({"content": "image handled"}), "stop".into())
        } else {
            (tool_call("image_generate", json!({"prompt": if generation { "a plugin image" } else { "stale image" }})), "tool_calls".into())
        }
    });
    let model_origin = serve(Router::new().route("/v1/chat/completions", post(model_handler)).with_state(model.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    ProfileSettings::update(dir.path(), json!({"approval_mode": "off", "image_model": "image-fixture"}).as_object().unwrap()).unwrap();
    // First turn: no plugin registered. The model still emits a stale image_generate call.
    let (tx, rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    let config1 = config(format!("{model_origin}/v1"));
    let turn1 = tokio::spawn(async move {
        session.turn(config1, "Make an image without the plugin.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(_event) = rx.recv().await {}
    let mut session = turn1.await.unwrap();
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    let Entry::Tool { name, result, .. } = &turn.entries[1] else { panic!("expected stale image result") };
    assert_eq!(name, "image_generate");
    assert!(result.contains("Tool is unavailable for this turn"));

    // Register the optional stock plugin and run a second turn on the same session.
    fn request(model: &str, prompt: &str) -> Value {
        json!({"model": model, "messages": [{"role": "user", "content": prompt}], "modalities": ["image", "text"], "stream": false})
    }
    fn read(_: &Value) -> Result<ImageOutput, String> {
        Ok(ImageOutput::Inline(PNG.to_vec()))
    }
    session.set_image_plugin(Some(ImagePlugin { request, read }));
    let (tx, rx) = async_channel::unbounded();
    let config2 = config(format!("{model_origin}/v1"));
    let turn2 = tokio::spawn(async move {
        session.turn(config2, "Make an image with the plugin.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(_event) = rx.recv().await {}
    let session = turn2.await.unwrap();
    let turn = &session.history().turns[1];
    assert_eq!(turn.status, Status::Complete);
    let Entry::Tool { name, content: Some(content), .. } = &turn.entries[1] else { panic!("expected image result: prompt={} tools={} last={}", turn.prompt, model.bodies()[2]["tools"], model.bodies()[2]["messages"].as_array().unwrap().last().unwrap()) };
    assert_eq!(name, "image_generate");
    let files: Vec<_> = content.attachments().collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].media_type, "image/png");
    assert_eq!(files[0].tool_media(dir.path()).unwrap(), PNG);
    let bodies = model.bodies();
    let first_request = &bodies[0];
    let second_request = &bodies[2];
    assert!(!offers(first_request, "image_generate"), "no plugin, no image_generate advertisement");
    assert!(offers(second_request, "image_generate"), "the plugin's route is advertised on the next turn");
}

#[tokio::test]
async fn vision_analyze_answers_over_real_loopback_without_media_plugin_dependency() {
    // A PDF question requires an advertised PDF-capable route; the uncataloged fixture route is
    // refused before a request leaves.
    let model = Model::new(|body| {
        let messages = body["messages"].as_array().unwrap();
        let last = messages.last().unwrap();
        if last["role"] == "tool" {
            let text = last["content"].to_string();
            assert!(text.contains("does not advertise PDF input"), "{text}");
            (json!({"content": "PDF refused"}), "stop".into())
        } else {
            (tool_call("vision_analyze", json!({"image_url": "report.pdf", "question": "summarize"})), "tool_calls".into())
        }
    });
    let model_origin = serve(Router::new().route("/v1/chat/completions", post(model_handler)).with_state(model.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    ProfileSettings::update(dir.path(), json!({"approval_mode": "off"}).as_object().unwrap()).unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("report.pdf"), b"%PDF-1.7 fixture").unwrap();
    let (tx, rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    let task = tokio::spawn(async move {
        session.turn(config(format!("{model_origin}/v1")), "Summarize report.pdf".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(_event) = rx.recv().await {}
    let session = task.await.unwrap();
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    let Entry::Tool { name, result, .. } = &turn.entries[1] else { panic!("expected PDF tool result") };
    assert_eq!(name, "vision_analyze");
    assert!(result.contains("does not advertise PDF input"), "{result}");
}


fn image_plugin() -> ImagePlugin {
    fn request(model: &str, prompt: &str) -> Value {
        json!({"model": model, "messages": [{"role": "user", "content": prompt}], "modalities": ["image", "text"], "stream": false})
    }
    fn read(_: &Value) -> Result<ImageOutput, String> {
        Ok(ImageOutput::Inline(PNG.to_vec()))
    }
    ImagePlugin { request, read }
}

#[tokio::test]
async fn profile_variant_inherits_the_image_plugin_for_member_turns() {
    let model = Model::new(|body| {
        let messages = body["messages"].as_array().unwrap();
        let start = messages.iter().rposition(|message| {
            message["role"] == "user" && message["content"].as_str().is_some_and(|text| text.contains("member"))
        }).unwrap_or(0);
        let results: String = messages[start + 1..].iter().filter(|message| message["role"] == "tool").map(|message| message["content"].to_string()).collect();
        if !results.is_empty() {
            (json!({"content": "member image handled"}), "stop".into())
        } else {
            assert!(offers(body, "image_generate"), "member turn advertises the inherited plugin");
            (tool_call("image_generate", json!({"prompt": "member image"})), "tool_calls".into())
        }
    });
    let model_origin = serve(Router::new().route("/v1/chat/completions", post(model_handler)).with_state(model.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    ProfileSettings::update(dir.path(), json!({"approval_mode": "off", "image_model": "image-fixture"}).as_object().unwrap()).unwrap();
    let mut parent = Session::open(dir.path()).unwrap();
    parent.set_image_plugin(Some(image_plugin()));
    let mut member = parent.profile_variant(dir.path(), "member-chat").unwrap();
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        member.turn(config(format!("{model_origin}/v1")), "Make a member image.".into(), tx, CancellationToken::new()).await.unwrap();
        member
    });
    while let Ok(_event) = rx.recv().await {}
    let member = task.await.unwrap();
    let turn = &member.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    let Entry::Tool { name, content: Some(content), .. } = &turn.entries[1] else { panic!("expected member image result") };
    assert_eq!(name, "image_generate");
    let files: Vec<_> = content.attachments().collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].media_type, "image/png");
    assert!(offers(&model.bodies()[0], "image_generate"), "the member's request carries the image tool");
}

#[tokio::test]
async fn delegated_child_inherits_the_image_plugin() {
    let model = Model::new(|body| {
        let messages = body["messages"].as_array().unwrap();
        let in_child = messages.iter().any(|message| {
            message["role"] == "user" && message["content"].as_str().is_some_and(|text| text.starts_with("You are a subagent"))
        });
        let last = messages.last().unwrap();
        if in_child {
            let start = messages.iter().rposition(|message| {
                message["role"] == "user" && message["content"].as_str().is_some_and(|text| text.contains("Goal: child image"))
            }).unwrap_or(0);
            let results: String = messages[start + 1..].iter().filter(|message| message["role"] == "tool").map(|message| message["content"].to_string()).collect();
            if !results.is_empty() {
                (json!({"content": "child image ready"}), "stop".into())
            } else {
                assert!(offers(body, "image_generate"), "child turn advertises the inherited plugin");
                (tool_call("image_generate", json!({"prompt": "child image"})), "tool_calls".into())
            }
        } else if last["role"] == "tool" {
            (json!({"content": "parent saw child image"}), "stop".into())
        } else {
            assert!(offers(body, "image_generate"), "parent turn advertises the plugin");
            (tool_call("delegate_task", json!({"tasks": [{"goal": "child image"}]})), "tool_calls".into())
        }
    });
    let model_origin = serve(Router::new().route("/v1/chat/completions", post(model_handler)).with_state(model.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    ProfileSettings::update(dir.path(), json!({"approval_mode": "off", "image_model": "image-fixture"}).as_object().unwrap()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    session.set_image_plugin(Some(image_plugin()));
    let task = tokio::spawn(async move {
        session.turn(config(format!("{model_origin}/v1")), "Delegate an image.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    let mut child_summary = None;
    while let Ok(event) = rx.recv().await {
        if let Event::Subagent(progress) = event {
            if progress.status == "completed" {
                child_summary = progress.summary.clone();
            }
        }
    }
    let session = task.await.unwrap();
    assert_eq!(child_summary.as_deref(), Some("child image ready"));
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    let child_turn = session.history().turns.get(1);
    assert!(child_turn.is_none(), "the child keeps its own session");
    let Entry::Tool { name, result, .. } = &turn.entries[1] else { panic!("expected delegate_task entry") };
    assert_eq!(name, "delegate_task");
    assert!(result.contains("child image ready"), "{result}");
}
