//! Drive a registered provider through the real streaming and replay path.
use super::*;
use crate::model_provider::{ModelProvider, Wire, register};

fn registered(base: &str, id: &'static str) -> Config {
    // Registered descriptors live for the program lifetime. Only the test port is dynamic.
    let base_url = Box::leak(format!("{base}/v1").into_boxed_str());
    let descriptor = Box::leak(Box::new(ModelProvider {
        id,
        name: id,
        base_url,
        wire: Wire::Messages,
        key_env: "MERCURY_FIXTURE_API_KEY",
        accepts_key: |key| key == "fixture",
    }));
    let mut route = config(descriptor.base_url);
    route.kind = register(descriptor).unwrap();
    route.api_key = "fixture".into();
    route
}

#[tokio::test]
async fn plugin_stream_replays_tool_calls_and_denial_after_reopening() {
    let (tx, mut requests) = mpsc::unbounded_channel();
    let counter = Arc::new(AtomicUsize::new(0));
    let calls = counter.clone();
    let router = Router::new().route(
        "/v1/messages",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            tx.send((headers, body)).unwrap();
            let reply = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ANTHROPIC_TOOLS
            } else {
                ANTHROPIC_TEXT
            };
            async move { sse(reply) }
        }),
    );
    let (base, server) = serve(router).await;
    let route = registered(&base, "fixture-messages-replay");
    let mut history = user_messages();
    let mut text = String::new();
    let provider = Provider::new(route.clone()).unwrap();
    let tools = provider
        .stream(history.clone(), |delta| {
            text.push_str(delta);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(text, "I'll read the note.");
    assert_eq!(tools.len(), 2);
    drop(provider);
    let batch:Vec<_>=tools.iter().map(|call|json!({"type":"function","id":call.id,"function":{"name":call.name,"arguments":call.arguments}})).collect();
    history.push(json!({"role":"assistant","content":text,"tool_calls":batch}));
    history.push(json!({"role":"tool","tool_call_id":tools[0].id,"content":"fixture note"}));
    history.push(json!({"role":"tool","tool_call_id":tools[1].id,"content":r#"{"error":"User denied this tool call"}"#}));
    let persisted = serde_json::to_vec(&history).unwrap();
    let restored = serde_json::from_slice(&persisted).unwrap();
    text.clear();
    let resumed = Provider::new(route).unwrap();
    let tools = resumed
        .stream(restored, |delta| {
            text.push_str(delta);
            Ok(())
        })
        .await
        .unwrap();
    assert!(tools.is_empty());
    assert_eq!(text, "Hello 🌏");
    assert_eq!(counter.load(Ordering::SeqCst), 2);
    let (first, _) = requests.try_recv().unwrap();
    let (second, request) = requests.try_recv().unwrap();
    for headers in [first, second] {
        assert_eq!(headers["x-api-key"], "fixture");
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert!(!headers.contains_key("authorization"));
    }
    let messages = &request["messages"];
    assert_eq!(
        messages[1]["content"][1]["input"]["path"],
        "notes/hello.txt"
    );
    let results = &messages[2]["content"];
    assert_eq!(results[0]["tool_use_id"], "toolu_read");
    assert_eq!(results[0]["is_error"], false);
    assert_eq!(results[1]["tool_use_id"], "toolu_clock");
    assert_eq!(results[1]["is_error"], true);
    server.abort();
}

#[tokio::test]
async fn cancelling_a_registered_provider_closes_the_live_message_stream() {
    let dropped = Arc::new(AtomicBool::new(false));
    let closed = dropped.clone();
    let router = Router::new().route(
        "/v1/messages",
        post(move || async move {
            let prefix = ANTHROPIC_TEXT
                .split("event: content_block_stop")
                .next()
                .unwrap();
            let first =
                stream::once(
                    async move { Ok::<_, Infallible>(Bytes::from_static(prefix.as_bytes())) },
                );
            let pending = PendingBody {
                sent: true,
                dropped: closed,
            };
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(first.chain(pending)))
                .unwrap()
        }),
    );
    let (base, server) = serve(router).await;
    let provider = Provider::new(registered(&base, "fixture-messages-cancel")).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let deadline = Duration::from_secs(15);
    {
        let response = provider.stream(user_messages(), |delta| {
            tx.send(delta.to_owned()).unwrap();
            Ok(())
        });
        tokio::pin!(response);
        tokio::select! {
            result=&mut response=>panic!("Open stream unexpectedly settled: {result:?}"),
            delta=rx.recv()=>assert_eq!(delta.as_deref(),Some("Hello ")),
            _=tokio::time::sleep(deadline)=>panic!("No provider delta"),
        }
        assert!(!dropped.load(Ordering::SeqCst));
    }
    tokio::time::timeout(deadline, async {
        while !dropped.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Cancellation left the plugin request open");
    server.abort();
}

#[tokio::test]
async fn catalog_discovery_pins_origin_and_uses_only_the_registered_key() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let app=Router::new().route("/v1/models", axum::routing::get(move |headers: HeaderMap| async move{
        tx.send(headers).unwrap();
        Json(json!({"data":[{"id":"fixture-model","type":"model","display_name":"Fixture model"}],"has_more":false}))
    }));
    let (base, server) = serve(app).await;
    let mut selected = registered(&base, "fixture-messages-discovery");
    selected.model.clear();
    let mut redirected = selected.clone();
    redirected.base_url.push_str("/other");
    assert!(crate::models::list_catalog(redirected, true).await.is_err());
    let mut wrong_key = selected.clone();
    wrong_key.api_key = "not-the-selected-key".into();
    let error = crate::models::list_catalog(wrong_key, true)
        .await
        .err()
        .expect("invalid key accepted");
    assert!(!error.to_string().contains("not-the-selected-key"));
    let models = crate::models::list_catalog(selected, true).await.unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "fixture-model");
    let headers = rx.try_recv().unwrap();
    assert_eq!(headers["x-api-key"], "fixture");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert!(!headers.contains_key("authorization"));
    assert!(rx.try_recv().is_err());
    server.abort();
}

#[test]
fn model_provider_environment_is_explicit_and_never_redirects_a_key() {
    static FIXTURE: ModelProvider = ModelProvider {
        id: "fixture-environment",
        name: "Environment fixture",
        base_url: "https://example.test/v1",
        wire: Wire::Messages,
        key_env: "MERCURY_TEST_PLUGIN_API_KEY",
        accepts_key: |key| key == "fixture",
    };
    let expected = register(&FIXTURE).unwrap();
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _kind = EnvVar::set("MERCURY_PROVIDER_KIND", FIXTURE.id);
    let _model = EnvVar::set("MERCURY_MODEL", "chosen");
    let _key = EnvVar::remove("MERCURY_API_KEY");
    let _base = EnvVar::remove("MERCURY_BASE_URL");
    let _official = EnvVar::set(FIXTURE.key_env, "fixture");
    crate::environment::validate_provider().unwrap();
    let selected = Config::from_profile_env(None);
    assert_eq!(selected.kind, expected);
    assert_eq!(selected.model, "chosen");
    assert_eq!(selected.api_key, "fixture");
    assert_eq!(selected.base_url, FIXTURE.base_url);
    selected.validate().unwrap();
    let _redirect = EnvVar::set("MERCURY_BASE_URL", "https://other.test/v1");
    let _explicit = EnvVar::set("MERCURY_API_KEY", "another");
    let invalid = Config::from_profile_env(None);
    assert!(invalid.api_key.is_empty());
    assert!(invalid.validate().is_err());
    let _unsupported = EnvVar::set(
        "MERCURY_PROVIDER_KIND",
        "claude-subscription-directsdk-experimental",
    );
    let refused = Config::from_profile_env(None);
    assert!(refused.validate().is_err());
    assert_eq!(refused.kind, ProviderKind::Unavailable);
    assert!(refused.api_key.is_empty());
    assert!(refused.base_url.is_empty());
    assert_eq!(
        crate::environment::validate_provider()
            .unwrap_err()
            .to_string(),
        crate::model_provider::DIRECTSDK_NOTICE
    );
}
