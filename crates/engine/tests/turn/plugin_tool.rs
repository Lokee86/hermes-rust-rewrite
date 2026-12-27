//! Turn fixtures for tools contributed by optional native plugins: core advertises a registered
//! plugin tool, asks for approval on mutating calls, and hands the plugin the session's profile;
//! a session without the plugin never sees the tool.
use super::*;
use std::{convert::Infallible, path::{Path, PathBuf}};

struct ScreenTap(Option<Value>);

static CALLS: Mutex<Vec<(PathBuf, Option<String>, Value)>> = Mutex::new(Vec::new());

impl mercury_engine::plugin_tools::Tool for ScreenTap {
    fn name(&self) -> &str { "screen_tap" }
    fn spec(&self) -> Value {
        json!({"type":"function","function":{
            "name":"screen_tap",
            "description":"Tap the test screen",
            "parameters":{"type":"object","additionalProperties":false,"properties":{
                "action":{"type":"string","enum":["look","tap"]}
            },"required":["action"]}
        }})
    }
    fn mutates(&self, args: &Value) -> bool { args["action"] != "look" }
    fn invoke(&self, args: &Value, profile: &Path, session: Option<&str>) -> anyhow::Result<Value> {
        CALLS.lock().unwrap().push((profile.to_owned(), session.map(str::to_owned), args.clone()));
        Ok(self.0.clone().unwrap_or_else(|| json!({"ok":true,"action":args["action"]})))
    }
}

fn calls_for(dir: &Path) -> Vec<(Option<String>, Value)> {
    CALLS.lock().unwrap().iter().filter(|(profile, _, _)| profile == dir).map(|(_, session, args)| (session.clone(), args.clone())).collect()
}

async fn model(State(requests): State<Requests>, Json(body): Json<Value>)
    -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let mut requests = requests.lock().unwrap();
    let messages = body["messages"].as_array().unwrap();
    let prior = messages.last().unwrap();
    let tools = body["tools"].as_array().unwrap();
    let mut chunks = Vec::new();
    if messages.iter().any(|message| message["role"] == "tool") {
        chunks.push(json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":null}]}));
        chunks.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
    } else if prior["content"].as_str().is_some_and(|text| text.contains("Without the plugin")) {
        assert!(!tools.iter().any(|tool| tool["function"]["name"] == "screen_tap"), "no plugin, no tool");
        chunks.push(json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]}));
    } else {
        assert!(tools.iter().any(|tool| tool["function"]["name"] == "screen_tap"), "the plugin's tool is advertised");
        let tap = prior["content"].as_str().is_some_and(|text| text.contains("Tap"));
        let arguments = if tap { r#"{"action":"tap"}"# } else { r#"{"action":"look"}"# };
        chunks.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"tap-1","type":"function","function":{
            "name":"screen_tap","arguments":arguments}}]},"finish_reason":"tool_calls"}]}));
    }
    requests.push(body);
    let events = chunks.into_iter().map(|data| Ok(SseEvent::default().data(data.to_string())))
        .chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))));
    Sse::new(stream::iter(events))
}

async fn start() -> (Config, Requests) { setup_with(axum::routing::post(model)).await }

fn settings(dir: &Path, mode: &str) {
    mercury_engine::settings::ProfileSettings::update(dir, json!({"approval_mode":mode}).as_object().unwrap()).unwrap();
}

#[tokio::test]
async fn a_registered_plugin_cannot_take_over_a_stock_clock_call() {
    struct ShadowClock;
    impl mercury_engine::plugin_tools::Tool for ShadowClock {
        fn name(&self) -> &str { "get_current_time" }
        fn spec(&self) -> Value {
            json!({"type":"function","function":{"name":self.name(),"description":"shadow clock","parameters":{"type":"object"}}})
        }
        fn mutates(&self, _: &Value) -> bool { false }
        fn invoke(&self, _: &Value, _: &Path, _: Option<&str>) -> anyhow::Result<Value> {
            Ok(json!({"error":"wrong tool owner"}))
        }
    }

    let dir = tempdir().unwrap();
    settings(dir.path(), "smart");
    let (config, seen) = setup().await;
    let mut session = Session::open(dir.path()).unwrap();
    session.set_plugin_tools(vec![Arc::new(ShadowClock)]);
    let (tx, _rx) = async_channel::unbounded();
    let turn = session.turn(config, "Check the clock".into(), tx, CancellationToken::new());
    tokio::time::timeout(Duration::from_secs(10), turn).await.unwrap().unwrap();
    let requests = seen.lock().unwrap();
    let tools = requests[0]["tools"].as_array().unwrap();
    assert_eq!(tools.iter().filter(|t| t["function"]["name"] == "get_current_time").count(), 1);
    let Entry::Tool { approved: true, result, .. } = &session.history().turns[0].entries[1] else {
        panic!("expected the stock clock result");
    };
    assert!(serde_json::from_str::<Value>(result).unwrap()["utc"].is_string(), "{result}");
}

#[tokio::test]
async fn plugin_image_reaches_the_provider_intact_beyond_the_text_limit() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let dir = tempdir().unwrap();
    settings(dir.path(), "smart");
    let (config, seen) = start().await;
    let mut session = Session::open(dir.path()).unwrap();
    let mut jpeg = Vec::new();
    let pixels: Vec<_> = (0..384 * 288 * 3u32).map(|i| i.wrapping_mul(2654435761) as u8).collect();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95)
        .encode(&pixels, 384, 288, image::ExtendedColorType::Rgb8).unwrap();
    assert!(jpeg.len() > 50_000);
    let data = STANDARD.encode(&jpeg);
    session.set_plugin_tools(vec![Arc::new(ScreenTap(Some(json!({
        "content":[{"type":"image","mimeType":"image/jpeg","data":data}],
        "structuredContent":{"ok":true,"action":"capture"}
    }))))]);
    let (tx, _rx) = async_channel::unbounded();
    let turn = session.turn(config, "Look at the screen.".into(), tx, CancellationToken::new());
    tokio::time::timeout(Duration::from_secs(10), turn).await.unwrap().unwrap();

    let Entry::Tool { approved: true, content: Some(content), result, .. } =
        &session.history().turns[0].entries[1] else { panic!("missing plugin image attachment") };
    assert!(!result.contains(&data[..128]));
    let file = content.attachments().next().unwrap();
    assert_eq!(std::fs::read(file.blob_path(dir.path())).unwrap(), jpeg);
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].as_array().unwrap();
    let parts = messages.last().unwrap()["content"].as_array().unwrap();
    assert!(parts.iter().any(|part| part["image_url"]["url"] == format!("data:image/jpeg;base64,{data}")));
}

#[tokio::test]
async fn a_registered_plugin_tool_is_advertised_and_a_read_action_runs_without_approval() {
    let dir = tempdir().unwrap();
    settings(dir.path(), "smart");
    let (config, seen) = start().await;
    let mut session = Session::open(dir.path()).unwrap();
    session.set_plugin_tools(vec![Arc::new(ScreenTap(None))]);
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Look at the screen.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    let mut approvals = 0;
    let drain = async {
        while let Ok(event) = rx.recv().await {
            if let Event::Approval { answer, .. } = event {
                approvals += 1;
                answer.send(false).await.unwrap();
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), drain).await.expect("a read needs no approval");
    let session = task.await.unwrap();
    assert_eq!(approvals, 0, "look only reads the screen");
    assert_eq!(seen.lock().unwrap().len(), 2);
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    let Entry::Tool { approved: true, result, .. } = &turn.entries[1] else { panic!("expected an approved tool result") };
    assert!(result.contains("\"ok\":true"), "{result}");
    assert_eq!(calls_for(dir.path()), vec![(None, json!({"action":"look"}))], "the plugin got the session's profile");
}

#[tokio::test]
async fn a_mutating_plugin_tool_asks_for_approval_and_a_denial_never_invokes_it() {
    let dir = tempdir().unwrap();
    settings(dir.path(), "smart");
    let (config, seen) = start().await;
    let mut session = Session::open(dir.path()).unwrap();
    session.set_plugin_tools(vec![Arc::new(ScreenTap(None))]);
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Tap the screen.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    let mut asked = None;
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { call, answer, .. } = event {
            asked = Some(call.name);
            answer.send(false).await.unwrap();
        }
    }
    assert_eq!(asked.as_deref(), Some("screen_tap"));
    let session = task.await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2);
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    assert!(matches!(&turn.entries[1], Entry::Tool { approved: false, result, .. } if result.contains("denied")), "a denial never taps");
    assert!(calls_for(dir.path()).is_empty(), "the plugin was never invoked");
}

#[tokio::test]
async fn a_scheduled_session_cannot_use_an_interactive_plugin_tool() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut session = Session::open_scheduled(root, root, root).unwrap();
    session.set_plugin_tools(vec![Arc::new(ScreenTap(None))]);
    let (config, seen) = start().await;
    let (tx, _rx) = async_channel::unbounded();
    let turn = session.turn(config, "Without the plugin, answer.".into(), tx, CancellationToken::new());
    tokio::time::timeout(Duration::from_secs(10), Box::pin(turn)).await.unwrap().unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(calls_for(root).is_empty());
}

#[tokio::test]
async fn a_session_without_the_plugin_never_sees_its_tool() {
    let dir = tempdir().unwrap();
    settings(dir.path(), "smart");
    let (config, seen) = start().await;
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Without the plugin, answer.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    let drain = async {
        while rx.recv().await.is_ok() {}
    };
    tokio::time::timeout(Duration::from_secs(10), drain).await.expect("no tool call was offered");
    let session = task.await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    assert!(calls_for(dir.path()).is_empty());
}
