mod interrupted_batch;
mod model_plugin;
mod persistent;
use super::*;
use crate::usage::Meter;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::{Stream, stream};
use std::{
    convert::Infallible,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};
use tokio::sync::mpsc;

const OPENAI_TOOLS: &str = include_str!("fixtures/openai_parallel_tools.sse");
const ANTHROPIC_TOOLS: &str = include_str!("fixtures/anthropic_tools.sse");
const ANTHROPIC_TEXT: &str = include_str!("fixtures/anthropic_text.sse");
const OPENAI_TEXT: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

fn config(base_url: impl Into<String>) -> Config {
    Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: base_url.into(),
        model: "fixture-model".into(),
        api_key: String::new(),
    }
}

fn sse(data: &'static str) -> Response {
    // Split inside JSON, SSE delimiters, and UTF-8 code points to exercise the
    // actual network/SSE decoder rather than splitting fixtures on newlines.
    let chunks = data
        .as_bytes()
        .chunks(7)
        .map(|part| Ok::<_, Infallible>(Bytes::copy_from_slice(part)))
        .collect::<Vec<_>>();
    Response::builder()
        .header("content-type", "text/event-stream; charset=utf-8")
        .body(Body::from_stream(stream::iter(chunks)))
        .unwrap()
}

async fn serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{address}"), task)
}

fn user_messages() -> Vec<Value> {
    vec![json!({"role":"user","content":"Hello"})]
}

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct EnvVar {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvVar {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(key);
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }

    fn remove(key: &'static str) -> Self {
        let previous = std::env::var_os(key);
        unsafe { std::env::remove_var(key) };
        Self { key, previous }
    }
}

impl Drop for EnvVar {
    fn drop(&mut self) {
        unsafe {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

#[test]
fn provider_kinds_keep_their_wire_names() {
    assert_eq!(ProviderKind::Auto.as_str(), "auto");
    assert_eq!(ProviderKind::CliProxyApi.as_str(), "cliproxyapi");
    assert_eq!(ProviderKind::OpenCodeGo.as_str(), "opencode_go");
}

#[test]
fn provider_config_takes_the_explicit_environment_keys() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _kind = EnvVar::set("MERCURY_PROVIDER_KIND", "opencode_go");
    let _model = EnvVar::set("MERCURY_MODEL", "kimi-k3");
    let _key = EnvVar::set("MERCURY_API_KEY", "explicit-fixture-key");
    let _base = EnvVar::remove("MERCURY_BASE_URL");
    let _official = EnvVar::set("OPENCODE_GO_API_KEY", "official-fixture-key");
    let config = Config::from_profile_env(None);
    assert_eq!(config.kind, ProviderKind::OpenCodeGo);
    assert_eq!(config.base_url, OPENCODE_GO);
    assert_eq!(config.model, "kimi-k3");
    assert_eq!(config.api_key, "explicit-fixture-key");
}

#[test]
fn cliproxyapi_environment_selects_the_plugin_and_its_settings() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _kind = EnvVar::set("MERCURY_PROVIDER_KIND", "cliproxyapi");
    let _base = EnvVar::set("MERCURY_BASE_URL", "http://127.0.0.1:1/v1");
    let _model = EnvVar::set("MERCURY_MODEL", "fixture-model");
    let _key = EnvVar::set("MERCURY_API_KEY", "fixture-key");
    let _options = EnvVar::set("MERCURY_CLIPROXYAPI_SETTINGS", r#"{"management_api_key":"fixture-admin"}"#);
    let config = Config::from_profile_env(None);
    assert_eq!(config.kind, ProviderKind::CliProxyApi);
    assert_eq!(config.cliproxyapi.unwrap().management_api_key, "fixture-admin");
}

#[test]
fn provider_config_falls_back_to_an_official_key() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _kind = EnvVar::remove("MERCURY_PROVIDER_KIND");
    let _base = EnvVar::set("MERCURY_BASE_URL", OPENCODE_GO);
    let _key = EnvVar::remove("MERCURY_API_KEY");
    let _official = EnvVar::set("OPENCODE_GO_API_KEY", "official-fixture-key");
    let config = Config::from_profile_env(None);
    assert_eq!(config.kind, ProviderKind::Auto);
    assert_eq!(config.api_key, "official-fixture-key");
}

#[test]
fn terminal_calls_and_mixed_text_items_are_delivered_once() {
    let mut stream = ResponsesStream::default();
    let call = json!({"type":"function_call","call_id":"first","name":"read_file","arguments":"{}"});
    let last = json!({"type":"function_call","call_id":"last","name":"get_current_time","arguments":"{}"});
    let message = |text: &str| json!({"type":"message","content":[{"type":"output_text","text":text}]});
    let mut shown = String::new();
    for event in [
        json!({"type":"response.output_text.delta","delta":"First. "}),
        json!({"type":"response.output_item.done","item":message("First. ")}),
        json!({"type":"response.output_item.done","item":message("Second.")}),
        json!({"type":"response.output_item.done","item":call}),
        json!({"type":"response.completed","response":{"output":[message("First. "),message("Second."),call,last]}}),
    ] {
        stream.accept(&event.to_string(), &mut |part| { shown.push_str(part); Ok(()) }).unwrap();
    }
    let calls = stream.finish().unwrap();
    assert_eq!(calls.iter().map(|call| call.id.as_str()).collect::<Vec<_>>(), ["first","last"]);
    assert_eq!(shown, "First. Second.");
}

#[tokio::test]
async fn response_phases_survive_tool_continuation_and_saved_history() {
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = requests.clone();
    let router = Router::new().route("/responses", post(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            let mut requests = seen.lock().unwrap();
            let first = requests.is_empty();
            requests.push(body);
            if first {
                sse(concat!(
                    "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"phase\":\"commentary\",\"content\":[{\"type\":\"output_text\",\"text\":\"Checking the time.\"}]}}\n\n",
                    "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"time\",\"name\":\"get_current_time\",\"arguments\":\"{}\"}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
                ))
            } else {
                sse("data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"phase\":\"final_answer\",\"content\":[{\"type\":\"output_text\",\"text\":\"It is noon.\"}]}]}}\n\n")
            }
        }
    }));
    let (base, server) = serve(router).await;
    let mut provider = Provider::new(config(&base)).unwrap();
    provider.protocol = Protocol::Responses;
    provider.endpoint = format!("{base}/responses").parse().unwrap();
    let route = provider.continuation_route().unwrap();
    let mut text = String::new();
    let output = provider.stream_with_replay(user_messages(), &[], Some(&route), false, |delta| {
        text.push_str(delta); Ok(())
    }).await.unwrap();
    assert_eq!(output.replay_route.as_deref(), Some(route.as_str()));
    assert_eq!(text, "Checking the time.");
    let mut history: History = serde_json::from_value(json!({
        "version":1,"turns":[{"prompt":"Hello","model":"fixture-model","status":{"state":"complete"},
            "entries":[
                Entry::Assistant { text, calls:output.calls, continuation:output.continuation },
                Entry::Tool { id:"time".into(), name:"get_current_time".into(), approved:true,
                    result:"12:00".into(), content:None }
            ]}]
    })).unwrap();
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("sessions/phase");
    let (store, _) = crate::history::Store::open(&directory).unwrap();
    store.save(&history).unwrap();
    drop(store);
    let (store, reopened) = crate::history::Store::open(&directory).unwrap();
    assert_eq!(reopened, history);
    let messages = conversation_messages(&reopened, &directory, Some(&route)).unwrap();
    let mut text = String::new();
    let output = provider.stream_with_replay(messages, &[], Some(&route), false, |delta| {
        text.push_str(delta); Ok(())
    }).await.unwrap();
    assert!(output.calls.is_empty());
    history.turns[0].entries.push(Entry::Assistant { text, calls:output.calls, continuation:output.continuation });
    store.save(&history).unwrap();
    drop(store);
    let (_, reopened) = crate::history::Store::open(&directory).unwrap();
    provider.stream_with_replay(conversation_messages(&reopened, &directory, Some(&route)).unwrap(), &[], Some(&route), false, |_| Ok(())).await.unwrap();

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].get("include").is_none());
    let input = requests[1]["input"].as_array().unwrap();
    assert_eq!(input.iter().map(|item| item["type"].as_str().unwrap()).collect::<Vec<_>>(),
        ["message", "message", "function_call", "function_call_output"]);
    assert_eq!(input[1]["phase"], "commentary");
    assert_eq!(input[1]["content"][0]["text"], "Checking the time.");
    assert_eq!(input[2]["call_id"], "time");
    assert_eq!(input[3]["output"], "12:00");
    assert_eq!(requests[2]["input"][1]["phase"], "commentary");
    assert_eq!(requests[2]["input"][4]["phase"], "final_answer");
    assert_eq!(requests[2]["input"][4]["content"][0]["text"], "It is noon.");
    assert!(requests[2]["input"].as_array().unwrap().iter()
        .filter(|item| item["role"] != "assistant").all(|item| item.get("phase").is_none()));
    server.abort();
}

#[tokio::test]
async fn structured_plugin_call_sets_the_reasoning_model_completion_limit() {
    let router = Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        let correct = body.get("max_tokens").is_none() && body["max_completion_tokens"] == 125;
        Json(json!({"choices":[{"message":{"content":json!({"correct":correct}).to_string()}}]}))
    }));
    let (base, server) = serve(router).await;
    let config = Config { model:"o3-mini".into(), ..config(format!("{base}/v1")) };
    let home = tempfile::tempdir().unwrap();
    let route = crate::inference::ProviderRoute::new(config, None);
    let response = crate::plugin_inference::serve(home.path(), Some(&route), &json!({
        "operation":"acomplete_structured","kwargs":{"instructions":"Return JSON","input":[{"type":"text","text":"check"}],
        "max_tokens":125,"schema_name":"fixture","json_schema":{"type":"object"}}
    })).await.unwrap();
    assert_eq!(response["parsed"]["correct"], true);
    server.abort();
}

#[tokio::test]
async fn streamed_and_structured_responses_share_selected_reasoning() {
    let router = Router::new().route("/responses", post(|Json(body): Json<Value>| async move {
        assert!(body.get("reasoning_effort").is_none());
        let effort = body["input"][0]["content"][0]["text"].as_str().unwrap();
        if effort == "default" {
            assert!(body.get("reasoning").is_none());
        } else {
            assert_eq!(body["reasoning"], json!({"effort": effort}));
        }
        sse(concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"ok\\\":true}\"}\n\n",
            "data: {\"type\":\"response.completed\"}\n\n",
        ))
    }));
    let (base, server) = serve(router).await;
    for (selected, wire) in [(None, "default"), (Some("low"), "low"), (Some("high"), "high"),
        (Some("none"), "none"), (Some("ultra"), "max")]
    {
        let mut provider = Provider::new_with_options(config(&base), crate::models::GenerationOptions {
            reasoning_effort: selected.map(str::to_owned),
            ..Default::default()
        }).unwrap();
        provider.protocol = Protocol::Responses;
        provider.endpoint = format!("{base}/responses").parse().unwrap();
        let mut text = String::new();
        provider.stream_with_tools(vec![json!({"role":"user","content":wire})], &[], |delta| {
            text.push_str(delta);
            Ok(())
        }).await.unwrap();
        assert_eq!(text, "{\"ok\":true}");
        assert_eq!(provider.complete_json("Output JSON.", wire, "fixture_schema", &json!({"type":"object"}), &Meter::default())
            .await.unwrap(), json!({"ok":true}));
    }
    server.abort();
}

#[tokio::test]
async fn complete_json_returns_the_structured_value() {
    let router = Router::new().route("/v1/chat/completions", post(|| async {
        Json(json!({"choices":[{"message":{"content":json!({"ok":true}).to_string()},"finish_reason":"stop"}]}))
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
    let value = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        provider.complete_json("Output JSON.", "Hello", "fixture_schema", &json!({"type":"object"}), &Meter::default()),
    )
    .await
    .expect("complete_json timed out")
    .unwrap();
    assert_eq!(value, json!({"ok":true}));
    server.abort();
}

#[test]
fn catalog_requests_use_provider_routes_and_authentication() {
    for (base, expected, anthropic, bearer) in [
        (OPENAI, format!("{OPENAI}/models"), false, true),
        (ANTHROPIC, format!("{ANTHROPIC}/models"), true, false),
        ("http://127.0.0.1:12345/custom/chat/completions", "http://127.0.0.1:12345/custom/models".into(), false, true),
    ] {
        let provider = Provider::new(Config { api_key: "catalog-fixture-token".into(), ..config(base) }).unwrap();
        let mut requests = provider.catalog_requests().unwrap();
        assert_eq!(requests.len(), 1);
        let request = requests.remove(0).build().unwrap();
        assert_eq!(request.method(), reqwest::Method::GET);
        assert_eq!(request.url().as_str(), expected);
        assert!(request.body().is_none());
        assert_eq!(request.headers().get("authorization").map(|value| value.to_str().unwrap()),
            bearer.then_some("Bearer catalog-fixture-token"));
        assert_eq!(request.headers().get("x-api-key").map(|value| value.to_str().unwrap()),
            anthropic.then_some("catalog-fixture-token"));
        assert_eq!(request.headers().get("anthropic-version").map(|value| value.to_str().unwrap()),
            anthropic.then_some("2023-06-01"));
    }
    let subscription = crate::accounts::CATALOG.iter().find(|account| {
        Url::parse(account.base_url).unwrap().host_str() == Some("chatgpt.com")
    }).unwrap();
    let expected_path = format!("{}/models", Url::parse(subscription.base_url).unwrap().path());
    for base in [subscription.base_url.to_owned(), format!("{}/responses", subscription.base_url)] {
        let provider = Provider::new(Config { api_key: "subscription-fixture-token".into(), ..config(base) }).unwrap();
        let requests = provider.catalog_requests().unwrap();
        assert_eq!(requests.len(), 2);
        for (request, version) in requests.into_iter().zip(["99.0.0", "0.0.0"]) {
            let request = request.build().unwrap();
            assert_eq!(request.url().path(), expected_path);
            assert_eq!(request.url().query(), Some(format!("client_version={version}").as_str()));
            assert_eq!(request.headers()["originator"], "hermes-agent");
            assert_eq!(request.headers()["authorization"], "Bearer subscription-fixture-token");
        }
    }
    let gateway = crate::accounts::CATALOG.iter().find(|account| {
        Url::parse(account.base_url).unwrap().path().ends_with("/anthropic")
    }).unwrap();
    let expected_path = format!("{}/v1/models", Url::parse(gateway.base_url).unwrap().path());
    for base in [gateway.base_url.to_owned(), format!("{}/v1/messages", gateway.base_url)] {
        let provider = Provider::new(Config { api_key: "gateway-fixture-token".into(), ..config(base) }).unwrap();
        let request = provider.catalog_requests().unwrap().remove(0).build().unwrap();
        assert_eq!(request.url().path(), expected_path);
        assert_eq!(request.headers()["authorization"], "Bearer gateway-fixture-token");
    }
}

#[test]
fn trustedrouter_reads_its_public_catalog_without_the_key() {
    let provider = Provider::new(Config { api_key: "trustedrouter-fixture-key".into(), ..config(TRUSTEDROUTER) }).unwrap();
    let mut requests = provider.catalog_requests().unwrap();
    assert_eq!(requests.len(), 1);
    let request = requests.remove(0).build().unwrap();
    assert_eq!(request.url().as_str(), "https://api.trustedrouter.com/v1/models?output_modalities=text");
    assert_eq!(request.headers()["accept"], "application/json");
    assert!(request.headers().get("authorization").is_none());

    let missing = Provider::new(Config { api_key: String::new(), ..config(TRUSTEDROUTER) });
    assert!(missing.err().unwrap().to_string().contains("Enter your provider API key"));
}

#[test]
fn only_trustedrouter_requests_name_the_app() {
    for (base, title) in [
        (TRUSTEDROUTER, Some("Mercury")),
        (OPENROUTER, None),
        ("https://api.trustedrouter.com.evil.example/v1", None),
    ] {
        let provider = Provider::new(Config { api_key: "title-fixture-key".into(), ..config(base) }).unwrap();
        let request = provider
            .post(&provider.endpoint, &json!({}), "application/json", "title-fixture-key")
            .build()
            .unwrap();
        assert_eq!(request.headers().get("x-title").map(|value| value.to_str().unwrap()), title, "{base}");
        assert_eq!(request.headers()["authorization"], "Bearer title-fixture-key");
    }
}

#[tokio::test]
async fn structured_completion_uses_the_native_provider_request() {
    let router = Router::new()
        .route(
            "/v1/messages",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["x-api-key"], "anthropic-fixture-key");
                assert_eq!(headers["anthropic-version"], "2023-06-01");
                assert_eq!(body["system"], "Output JSON.");
                assert_eq!(body["stream"], false);
                assert_eq!(body["output_config"]["format"]["type"], "json_schema");
                Json(json!({
                    "stop_reason":"end_turn",
                    "content":[{"type":"text","text":"{\"ok\":true}"}],
                }))
            }),
        )
        .route(
            "/responses",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer codex-fixture-token");
                assert_eq!(headers["originator"], "hermes-agent");
                assert_eq!(body["instructions"], "Output JSON.");
                assert_eq!(body["store"], false);
                assert_eq!(body["text"]["format"]["name"], "fixture_schema");
                sse(concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"ok\\\":true}\"}\n\n",
                    "data: {\"type\":\"response.completed\"}\n\n",
                ))
            }),
        );
    let (base, server) = serve(router).await;
    let anthropic = Provider::new(Config {
        api_key: "anthropic-fixture-key".into(),
        ..config(format!("{base}/v1/messages"))
    })
    .unwrap();
    let mut codex = Provider::new(Config {
        api_key: "codex-fixture-token".into(),
        ..config(&base)
    })
    .unwrap();
    // Keep the Codex wire path under test without making an account request.
    codex.protocol = Protocol::Responses;
    codex.endpoint = format!("{base}/responses").parse().unwrap();
    let schema = json!({
        "type":"object", "properties":{"ok":{"type":"boolean"}},
        "required":["ok"], "additionalProperties":false,
    });
    for provider in [anthropic, codex] {
        assert_eq!(
            provider.complete_json("Output JSON.", "Hello", "fixture_schema", &schema, &Meter::default())
                .await.unwrap(),
            json!({"ok":true}),
        );
    }
    server.abort();
}

#[test]
fn endpoint_detection_preserves_explicit_paths_and_supports_ipv6_loopback() {
    for (base, protocol, endpoint) in [
        (
            OPENROUTER,
            Protocol::OpenAi,
            "https://openrouter.ai/api/v1/chat/completions",
        ),
        (
            OPENAI,
            Protocol::OpenAi,
            "https://api.openai.com/v1/chat/completions",
        ),
        (
            "https://api.openai.com",
            Protocol::OpenAi,
            "https://api.openai.com/v1/chat/completions",
        ),
        (
            ANTHROPIC,
            Protocol::Anthropic,
            "https://api.anthropic.com/v1/messages",
        ),
        (
            GOOGLE_AI_STUDIO,
            Protocol::OpenAi,
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
        ),
        (
            MARTLLM,
            Protocol::OpenAi,
            "https://api.martllm.com/v1/chat/completions",
        ),
        (
            HARYAI,
            Protocol::OpenAi,
            "https://api.haryai.com/v1/chat/completions",
        ),
        (
            TRUSTEDROUTER,
            Protocol::OpenAi,
            "https://api.trustedrouter.com/v1/chat/completions",
        ),
        (
            "https://api.anthropic.com",
            Protocol::Anthropic,
            "https://api.anthropic.com/v1/messages",
        ),
        (
            "https://proxy.example/custom/messages",
            Protocol::Anthropic,
            "https://proxy.example/custom/messages",
        ),
        (
            "http://localhost:11434/v1",
            Protocol::OpenAi,
            "http://localhost:11434/v1/chat/completions",
        ),
        (
            "http://[::1]:8080/v1/chat/completions",
            Protocol::OpenAi,
            "http://[::1]:8080/v1/chat/completions",
        ),
        (
            "http://localhost:1234/v1/chat/completions/",
            Protocol::OpenAi,
            "http://localhost:1234/v1/chat/completions",
        ),
        (
            crate::portal::INFERENCE,
            Protocol::OpenAi,
            "https://inference-api.nousresearch.com/v1/chat/completions",
        ),
    ] {
        let mut config = config(base);
        config.api_key = "unit-test-key".into();
        config.validate().unwrap();
        let actual = config.endpoint().unwrap();
        assert_eq!(actual.0, protocol);
        assert_eq!(actual.1.as_str(), endpoint);
    }
}

#[test]
fn credential_fallback_is_limited_to_exact_official_origins_and_paths() {
    assert_eq!(official_key_env(OPENROUTER), Some("OPENROUTER_API_KEY"));
    assert_eq!(
        official_key_env("https://api.openai.com/v1/"),
        Some("OPENAI_API_KEY")
    );
    assert_eq!(official_key_env(ANTHROPIC), Some("ANTHROPIC_API_KEY"));
    assert_eq!(official_key_env(GOOGLE_AI_STUDIO), Some("GEMINI_API_KEY"));
    assert_eq!(
        official_key_env("https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"),
        Some("GEMINI_API_KEY")
    );
    assert_eq!(official_key_env(MARTLLM), Some("MARTLLM_API_KEY"));
    assert_eq!(
        official_key_env("https://api.martllm.com/v1/chat/completions"),
        Some("MARTLLM_API_KEY")
    );
    assert_eq!(official_key_env(HARYAI), Some("HARYAI_API_KEY"));
    assert_eq!(
        official_key_env("https://api.haryai.com/v1/chat/completions"),
        Some("HARYAI_API_KEY")
    );
    assert_eq!(official_key_env(TRUSTEDROUTER), Some("TRUSTEDROUTER_API_KEY"));
    assert_eq!(
        official_key_env("https://api.trustedrouter.com/v1/chat/completions"),
        Some("TRUSTEDROUTER_API_KEY")
    );
    assert_eq!(official_key_env(OPENCODE_GO), Some("OPENCODE_GO_API_KEY"));
    assert_eq!(official_key_env("https://opencode.ai/zen/go/v1/"), Some("OPENCODE_GO_API_KEY"));
    for base in [
        "http://localhost:8000/v1",
        "https://evil.example/v1",
        "https://api.openai.com.evil.example/v1",
        "https://api.openai.com/custom",
        "https://api.openai.com:444/v1",
        "https://user@api.openai.com/v1",
        "https://api.openai.com/v1?api_key=wrong",
        "https://generativelanguage.googleapis.com/v1beta/models",
        "https://api.trustedrouter.com/custom",
        "https://api.trustedrouter.com.evil.example/v1",
        crate::portal::INFERENCE,
    ] {
        assert_eq!(official_key_env(base), None);
    }
}

#[test]
fn google_ai_studio_auto_config_requires_api_key() {
    let mut cfg = Config {
        kind: ProviderKind::Auto,
        base_url: GOOGLE_AI_STUDIO.into(),
        model: "gemini-2.5-flash".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let err = cfg
        .validate()
        .expect_err("empty Google AI Studio key should be rejected");
    assert!(
        err.to_string()
            .contains("Enter your provider API key in Provider settings"),
        "unexpected error: {err}"
    );
    cfg.api_key = "   ".into();
    assert!(
        cfg.validate().is_err(),
        "whitespace-only Google AI Studio key should be rejected"
    );
    cfg.api_key = "synthetic-gemini-key".into();
    assert!(
        cfg.validate().is_ok(),
        "non-empty Google AI Studio key should pass validation"
    );
}

#[test]
fn config_rejects_remote_http_embedded_credentials_and_invalid_keys() {
    for base in [
        "http://remote.example/v1",
        "https://user:password@proxy.example/v1",
        "https://proxy.example/v1?secret=hidden",
        "https://proxy.example/v1#fragment",
    ] {
        assert!(config(base).validate().is_err());
    }
    let mut invalid = config("http://127.0.0.1:1234/v1");
    invalid.api_key = "test\r\nheader".into();
    assert!(invalid.validate().is_err());
    assert!(
        config(crate::portal::INFERENCE).validate().is_ok(),
        "Portal configuration can be validated before sign-in"
    );
}

#[test]
fn anthropic_request_translates_parallel_results_denials_and_tool_schemas() {
    let tools = vec![
        json!({"type":"function","function":{"name":"read_file","description":"Read a file","strict":true,"parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}}}),
    ];
    let messages = vec![
        json!({"role":"system","content":"System instructions"}),
        json!({"role":"user","content":"Read the files"}),
        json!({"role":"assistant","content":"I'll read both.","tool_calls":[
            {"id":"call_one","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"one.txt\"}"}},
            {"id":"call_two","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"two.txt\"}"}}
        ]}),
        json!({"role":"tool","tool_call_id":"call_one","content":"file contents"}),
        json!({"role":"tool","tool_call_id":"call_two","content":"{\"error\":\"User denied this tool call\"}"}),
        json!({"role":"user","content":"Use what you have"}),
    ];
    let body = anthropic_body("claude-fixture", messages, &tools).unwrap();
    assert_eq!(body["system"], "System instructions");
    assert_eq!(body["max_tokens"], 8192);
    assert_eq!(body["messages"].as_array().unwrap().len(), 3);
    assert_eq!(
        body["messages"][1]["content"][1],
        json!({"type":"tool_use","id":"call_one","name":"read_file","input":{"path":"one.txt"}})
    );
    let results = &body["messages"][2]["content"];
    assert_eq!(results[0]["tool_use_id"], "call_one");
    assert_eq!(results[0]["is_error"], false);
    assert_eq!(results[1]["tool_use_id"], "call_two");
    assert_eq!(results[1]["is_error"], true);
    assert_eq!(
        results[2],
        json!({"type":"text","text":"Use what you have"})
    );
    assert_eq!(
        body["tools"][0]["input_schema"],
        tools[0]["function"]["parameters"]
    );
    assert!(body["tools"][0].get("function").is_none());
}

#[tokio::test]
async fn openai_stream_assembles_parallel_tool_deltas_over_real_http() {
    let (captured_tx, mut captured_rx) = mpsc::channel(1);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                captured_tx.send((headers, body)).await.unwrap();
                sse(concat!("\u{feff}data:\n\ndata:  \n\n", include_str!("fixtures/openai_parallel_tools.sse")))
            },
        ),
    );
    let (base, server) = serve(router).await;
    let mut config = config(format!("{base}/v1"));
    config.api_key = "unit-test-key".into();
    let provider = Provider::new(config).unwrap();
    let mut text = String::new();
    let custom_tool = json!({"type":"function","function":{"name":"custom","parameters":{"type":"object","properties":{}}}});
    let calls = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        provider.stream_with_tools(
            user_messages(),
            std::slice::from_ref(&custom_tool),
            |delta| {
                text.push_str(delta);
                Ok(())
            },
        ),
    )
    .await
    .expect("stream timed out")
    .unwrap();
    assert_eq!(text, "I'll inspect the workspace.");
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0],
        ToolCall {
            id: "call_read".into(),
            name: "read_file".into(),
            arguments: "{\"path\":\"notes/hello.txt\"}".into()
        }
    );
    assert_eq!(calls[1].arguments, "{}");
    let (headers, body) = captured_rx.recv().await.unwrap();
    assert_eq!(headers["authorization"], "Bearer unit-test-key");
    assert_eq!(
        headers["user-agent"],
        concat!("Mercury/", env!("CARGO_PKG_VERSION"))
    );
    assert!(!headers.contains_key("x-api-key"));
    assert_eq!(body["tools"], json!([custom_tool]));
    server.abort();
}

#[tokio::test]
async fn native_anthropic_stream_assembles_tools_and_sends_native_headers() {
    // Every request is kept and none waits on the test, so a stream that is read as ending early
    // or never ending shows up as a failed call or a second request instead of a stalled handler.
    let requests = Arc::new(std::sync::Mutex::new(Vec::<(HeaderMap, Value)>::new()));
    let seen = requests.clone();
    let router = Router::new().route(
        "/v1/messages",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            seen.lock().unwrap().push((headers, body));
            async { sse(ANTHROPIC_TOOLS) }
        }),
    );
    let (base, server) = serve(router).await;
    let mut config = config(format!("{base}/v1/messages"));
    config.api_key = "unit-test-key".into();
    let provider = Provider::new(config).unwrap();
    let mut text = String::new();
    let stream = provider.stream(user_messages(), |delta| {
        text.push_str(delta);
        Ok(())
    });
    let calls = tokio::time::timeout(Duration::from_secs(20), stream)
        .await
        .expect("the stream settles without waiting on a retry")
        .unwrap();
    assert_eq!(text, "I'll read the note.");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].id, "toolu_read");
    assert_eq!(calls[0].arguments, "{\"path\":\"notes/hello.txt\"}");
    assert_eq!(calls[1].arguments, "{}");
    let mut requests = std::mem::take(&mut *requests.lock().unwrap());
    assert_eq!(requests.len(), 1, "a complete stream is not requested again");
    let (headers, body) = requests.remove(0);
    assert_eq!(headers["x-api-key"], "unit-test-key");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert!(!headers.contains_key("authorization"));
    assert!(body["tools"][0]["input_schema"].is_object());
    server.abort();
}

#[tokio::test]
async fn native_anthropic_text_handles_split_utf8_and_terminal_message_stop() {
    let (base, server) =
        serve(Router::new().route("/v1/messages", post(|| async { sse(ANTHROPIC_TEXT) }))).await;
    let provider = Provider::new(config(format!("{base}/v1/messages"))).unwrap();
    let mut text = String::new();
    let calls = provider
        .stream(user_messages(), |delta| {
            text.push_str(delta);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(text, "Hello 🌏");
    assert!(calls.is_empty());
    server.abort();
}

#[tokio::test]
async fn local_provider_needs_no_auth_and_empty_tool_registry_is_supported() {
    let (captured_tx, mut captured_rx) = mpsc::channel(1);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                captured_tx.send((headers, body)).await.unwrap();
                sse(OPENAI_TEXT)
            },
        ),
    );
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(base)).unwrap();
    let calls = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        provider.stream_with_tools(user_messages(), &[], |_| Ok(())),
    )
    .await
    .expect("stream timed out")
    .unwrap();
    assert!(calls.is_empty());
    let (headers, body) = captured_rx.recv().await.unwrap();
    assert!(!headers.contains_key("authorization"));
    assert!(body.get("tools").is_none());
    server.abort();
}

#[test]
fn openai_finish_reasons_never_dispatch_truncated_tools() {
    for reason in ["length", "content_filter", "stop", "function_call", "error"] {
        let mut state = OpenAiStream::default();
        state.accept(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_test","function":{"name":"write_file","arguments":"{\"path\":"}}]},"finish_reason":reason}]}).to_string(), &mut |_| Ok(())).unwrap();
        assert!(
            state.finish().is_err(),
            "Unexpected usable result for {reason}"
        );
    }
    assert!(OpenAiStream::default().finish().is_err());
}

#[test]
fn invalid_duplicate_or_excessive_tools_are_rejected() {
    let call = ToolCall {
        id: "same".into(),
        name: "read_file".into(),
        arguments: "{}".into(),
    };
    assert!(valid_calls(vec![call.clone(), call]).is_err());
    for arguments in ["[]", "null", "{\"unfinished\":"] {
        assert!(
            valid_calls(vec![ToolCall {
                id: "call".into(),
                name: "read_file".into(),
                arguments: arguments.into()
            }])
            .is_err()
        );
    }
    let mut state = OpenAiStream::default();
    assert!(state.accept(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":8,"id":"call","function":{"name":"read_file","arguments":"{}"}}]},"finish_reason":null}]}).to_string(), &mut |_| Ok(())).is_err());
}

#[test]
fn anthropic_disconnect_and_limit_never_dispatch_tools() {
    let mut state = AnthropicStream::default();
    for data in ANTHROPIC_TOOLS
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
    {
        if data.contains("\"type\":\"message_stop\"") {
            break;
        }
        state.accept(data, &mut |_| Ok(())).unwrap();
    }
    assert!(state.finish().is_err());
    let mut limited = AnthropicStream::default();
    for data in ANTHROPIC_TOOLS
        .replace(
            "\"stop_reason\":\"tool_use\"",
            "\"stop_reason\":\"max_tokens\"",
        )
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
    {
        limited.accept(data, &mut |_| Ok(())).unwrap();
    }
    assert!(
        limited
            .finish()
            .unwrap_err()
            .to_string()
            .contains("token limit")
    );
}

#[tokio::test]
async fn http_and_in_stream_errors_redact_configured_credentials() {
    for (path, router) in [
        ("/v1/chat/completions", Router::new().route("/v1/chat/completions", post(|| async { (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":"Invalid unit-test-secret"}}))) }))),
        ("/v1/chat/completions", Router::new().route("/v1/chat/completions", post(|| async { sse("data: {\"error\":{\"code\":429,\"message\":\"Limited unit-test-secret\"}}\n\n") }))),
        ("/v1/chat/completions", Router::new().route("/v1/chat/completions", post(|| async { sse("event: error\ndata: {\"message\":\"Failed unit-test-secret\"}\n\n") }))),
        ("/v1/messages", Router::new().route("/v1/messages", post(|| async { sse("event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded unit-test-secret\"}}\n\n") }))),
    ] {
        let (base, server) = serve(router).await;
        let mut config = config(format!("{base}{path}"));
        config.api_key = "unit-test-secret".into();
        let error = Provider::new(config).unwrap().stream(user_messages(), |_| Ok(())).await.unwrap_err().to_string();
        assert!(error.contains("[redacted]"));
        assert!(!error.contains("unit-test-secret"));
        server.abort();
    }
}

#[tokio::test]
async fn http_error_supports_top_level_detail_and_non_json_access_hints() {
    let router = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::FORBIDDEN,
                Json(json!({"detail":"Inference scope missing"})),
            )
        }),
    );
    let (base, server) = serve(router).await;
    let error = Provider::new(config(format!("{base}/v1")))
        .unwrap()
        .stream(user_messages(), |_| Ok(()))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("Inference scope missing"));
    server.abort();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::FORBIDDEN,
                [("content-type", "text/html")],
                "<html>gateway response</html>",
            )
        }),
    );
    let (base, server) = serve(router).await;
    let error = Provider::new(config(format!("{base}/v1")))
        .unwrap()
        .stream(user_messages(), |_| Ok(()))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("Inference access denied"));
    assert!(error.contains("non-JSON error; content type: text/html"));
    assert!(!error.contains("<html>"));
    server.abort();
}

#[test]
fn refusals_complete_without_tools_and_unknown_anthropic_events_are_ignored() {
    let mut state = OpenAiStream::default();
    let mut text = String::new();
    state.accept(r#"{"choices":[{"index":0,"delta":{"refusal":"I cannot help with that."},"finish_reason":"stop"}]}"#, &mut |delta| { text.push_str(delta); Ok(()) }).unwrap();
    assert!(state.finish().unwrap().is_empty());
    assert_eq!(text, "I cannot help with that.");
    let mut state = AnthropicStream::default();
    state
        .accept(r#"{"type":"future_event","data":"ignored"}"#, &mut |_| {
            Ok(())
        })
        .unwrap();
    for data in ANTHROPIC_TEXT
        .replace(
            "\"stop_reason\":\"end_turn\"",
            "\"stop_reason\":\"refusal\"",
        )
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
    {
        state.accept(data, &mut |_| Ok(())).unwrap();
    }
    assert!(state.finish().unwrap().is_empty());
}

#[test]
fn malformed_events_and_closed_ui_abort_before_tools_can_execute() {
    let mut state = OpenAiStream::default();
    assert!(state.accept("invalid JSON", &mut |_| Ok(())).is_err());
    assert!(
        state
            .accept(
                r#"{"choices":[{"index":0,"delta":{"content":"text"},"finish_reason":"stop"}]}"#,
                &mut |_| Err(anyhow!("UI closed"))
            )
            .is_err()
    );
    let mut state = AnthropicStream::default();
    assert!(state.accept(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"no start"}}"#, &mut |_| Ok(())).is_err());
}

struct PendingBody {
    sent: bool,
    dropped: Arc<AtomicBool>,
}
impl Stream for PendingBody {
    type Item = std::result::Result<Bytes, Infallible>;
    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.sent {
            return Poll::Pending;
        }
        self.sent = true;
        Poll::Ready(Some(Ok(Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Started\"},\"finish_reason\":null}]}\n\n"))))
    }
}
impl Drop for PendingBody {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn cancelling_stream_drops_http_response_and_server_body() {
    let dropped = Arc::new(AtomicBool::new(false));
    let server_dropped = dropped.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move || async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(PendingBody {
                    sent: false,
                    dropped: server_dropped,
                }))
                .unwrap()
        }),
    );
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    {
        let request = provider.stream(user_messages(), |text| {
            seen_tx.send(text.to_owned()).unwrap();
            Ok(())
        });
        tokio::pin!(request);
        tokio::select! {
            result = &mut request => panic!("Pending stream ended unexpectedly: {result:?}"),
            text = seen_rx.recv() => assert_eq!(text.as_deref(), Some("Started")),
            _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("No initial stream text"),
        }
        // Leaving the scope drops the future exactly as Session cancellation does.
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while !dropped.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Cancellation did not close the server's response stream");
    server.abort();
}

#[test]
fn permits_empty_usage_trailer_after_finish_but_rejects_late_tokens() {
    let mut state = OpenAiStream::default();
    let mut text = String::new();
    let mut emit = |delta: &str| {text.push_str(delta); Ok(())};
    state.accept(r#"{"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]}"#, &mut emit).unwrap();
    state.accept(r#"{"choices":[{"index":0,"delta":{},"finish_reason":null}],"usage":{"completion_tokens":1}}"#, &mut emit).unwrap();
    assert!(state.accept(r#"{"choices":[{"index":0,"delta":{"content":"untrusted late text"},"finish_reason":null}]}"#, &mut emit).is_err());
    assert_eq!(text,"finished");
}

#[test]
fn openai_stream_accept_returns_true_only_for_the_done_sentinel() {
    let mut stream = OpenAiStream::default();
    let mut text = String::new();
    let mut emit = |delta: &str| { text.push_str(delta); Ok(()) };
    assert!(!stream.accept(
        r#"{"choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}"#,
        &mut emit,
    ).unwrap());
    drop(emit);
    assert_eq!(text, "Hello");
    assert!(stream.accept("[DONE]", &mut |_| Ok(())).unwrap());
}

#[test]
fn codex_subscription_uses_the_responses_protocol() {
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "https://chatgpt.com/backend-api/codex".into(), model: "gpt-5.5".into(), api_key: "t".into() };
    let (protocol, url) = config.endpoint().unwrap();
    assert_eq!(protocol, Protocol::Responses);
    assert_eq!(url.as_str(), "https://chatgpt.com/backend-api/codex/responses");
    let minimax = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "https://api.minimax.io/anthropic".into(), model: "MiniMax-M2".into(), api_key: "t".into() };
    let (protocol, url) = minimax.endpoint().unwrap();
    assert_eq!((protocol, url.as_str()), (Protocol::Anthropic, "https://api.minimax.io/anthropic/v1/messages"));
    let body = responses_body_aliased("gpt-5.5", vec![
        json!({"role":"system","content":"Be brief."}), json!({"role":"user","content":"hi"}),
        json!({"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"read_file","arguments":"{}"}}]}),
        json!({"role":"tool","tool_call_id":"c1","content":"ok"}),
    ], &[json!({"type":"function","function":{"name":"read_file","description":"Read","parameters":{"type":"object"}}})], false);
    assert_eq!(body["instructions"], "Be brief.");
    assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
    assert_eq!(body["input"][1]["type"], "function_call");
    assert_eq!(body["input"][2]["type"], "function_call_output");
    assert_eq!(body["tools"][0]["name"], "read_file");
    assert_eq!(body["store"], false);
    let mut stream = ResponsesStream::default();
    let mut text = String::new();
    let mut emit = |t: &str| { text.push_str(t); Ok(()) };
    assert!(!stream.accept(r#"{"type":"response.output_text.delta","delta":"Hel"}"#, &mut emit).unwrap());
    assert!(!stream.accept(r#"{"type":"response.output_text.delta","delta":"lo"}"#, &mut emit).unwrap());
    assert!(!stream.accept(r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c2","name":"list_directory","arguments":"{\"path\":\".\"}"}}"#, &mut emit).unwrap());
    assert!(stream.accept(r#"{"type":"response.completed","response":{}}"#, &mut emit).unwrap());
    assert_eq!(text, "Hello");
    let calls = stream.finish().unwrap();
    assert_eq!((calls[0].id.as_str(), calls[0].name.as_str()), ("c2", "list_directory"));
    // The account id from the JWT becomes ChatGPT-Account-ID.
    use base64::Engine;
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct_1"}}"#);
    assert_eq!(codex_account_headers(&format!("h.{claims}.s")), vec![("ChatGPT-Account-ID", "acct_1".to_owned())]);
}

#[test]
fn a_stopped_reply_stays_in_the_conversation_with_every_tool_call_answered() {
    let call = |id: &str, arguments: &str| ToolCall { id: id.into(), name: "read_file".into(), arguments: arguments.into() };
    let turn = |status: Status, entries: Vec<Entry>| crate::Turn { message_times: vec![],
        attachments: vec![], prompt: "look".into(), context: String::new(), model: "m".into(), entries, status,
    };
    let mut history = History::default();
    history.turns.push(turn(Status::Interrupted, vec![
        Entry::Assistant { continuation: None, text: "Reading both.".into(), calls: vec![call("a", "{}"), call("b", "{}")] },
        Entry::Tool { content: None, id: "a".into(), name: "read_file".into(), approved: true, result: "contents".into() },
    ]));
    history.turns.push(turn(Status::Failed("secret detail".into()), vec![
        Entry::Assistant { continuation: None, text: "Half a".into(), calls: vec![call("c", "{\"pa")] },
    ]));
    history.turns.push(turn(Status::Interrupted, vec![Entry::Assistant { continuation: None, text: String::new(), calls: vec![] }]));
    history.turns.push(turn(Status::Running, vec![]));
    let sent = messages(&history, std::path::Path::new(".")).unwrap();
    let roles: Vec<_> = sent.iter().map(|message| message["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool", "tool", "assistant", "user", "assistant", "user", "assistant", "user"]);
    assert_eq!(sent[3]["content"], "contents");
    assert!(sent[4]["content"].as_str().unwrap().contains("outcome is unconfirmed"));
    assert!(sent[7]["content"].as_str().unwrap().starts_with("Half a") && sent[7].get("tool_calls").is_none());
    assert!(!serde_json::to_string(&sent).unwrap().contains("secret detail"));
    anthropic_body("claude-fixture", sent, &[]).unwrap();
}

#[test]
fn requests_mark_the_stable_prefix_for_caching() {
    let tools = [json!({"type":"function","function":{"name":"t","parameters":{"type":"object"}}})];
    let conversation = vec![
        json!({"role":"system","content":"System"}),
        json!({"role":"user","content":"one"}),
        json!({"role":"assistant","content":"two"}),
        json!({"role":"user","content":"three"}),
        json!({"role":"assistant","content":"four"}),
        json!({"role":"user","content":"five"}),
    ];
    let mut body = anthropic_body("claude-fixture", conversation.clone(), &tools).unwrap();
    cache_anthropic_prefix(&mut body, crate::prompt_cache::Tier::FiveMinutes);
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
    let marked: Vec<_> = body["messages"].as_array().unwrap().iter().map(|m| m["content"][0].get("cache_control").is_some()).collect();
    assert_eq!(marked, [false, false, true, false, true]);

    let mut routed = json!({"model":"anthropic/claude-fixture","messages":conversation});
    cache_openrouter_prefix(&"https://openrouter.ai/api/v1/chat/completions".parse().unwrap(), &mut routed, crate::prompt_cache::Tier::OneHour);
    assert_eq!(routed["messages"][0]["content"][0]["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
    assert_eq!(routed["messages"][5]["content"][0]["text"], "five");
    let plain = json!({"model":"anthropic/claude-fixture","messages":conversation});
    let mut other = plain.clone();
    cache_openrouter_prefix(&"https://example.com/v1/chat/completions".parse().unwrap(), &mut other, crate::prompt_cache::Tier::OneHour);
    assert_eq!(other, plain);
}

#[tokio::test]
async fn structured_responses_reads_text_from_the_completion_event() {
    let router = Router::new().route(
        "/responses",
        post(|| async {
            sse(concat!(
                r#"data: {"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"{\"ok\":true}"}]}]}}"#,
                "\n\n",
            ))
        }),
    );
    let (base, server) = serve(router).await;
    let mut provider = Provider::new(config(&base)).unwrap();
    provider.protocol = Protocol::Responses;
    provider.endpoint = format!("{base}/responses").parse().unwrap();
    let schema = json!({
        "type":"object","properties":{"ok":{"type":"boolean"}},
        "required":["ok"],"additionalProperties":false,
    });
    let result = provider
        .complete_json("system", "input", "terminal", &schema, &Meter::default())
        .await
        .unwrap();
    assert_eq!(result, json!({"ok":true}));
    server.abort();
}

#[tokio::test]
async fn structured_responses_tool_retains_reasoning_and_correlates_local_result() {
    let router = Router::new().route(
        "/responses",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["store"], false);
            assert_eq!(body["parallel_tool_calls"], false);
            assert_eq!(body["tools"][0]["name"], "measure_summary_tokens");
            assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
            if body["input"].as_array().unwrap().len() == 1 {
                sse(concat!(
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"encrypted_content\":\"fixture-reasoning\"}}\n\n",
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"fixture-call\",\"name\":\"measure_summary_tokens\",\"arguments\":\"{\\\"text\\\":\\\"exact\\\"}\"}}\n\n",
                    "data: {\"type\":\"response.completed\"}\n\n",
                ))
            } else {
                assert_eq!(body["input"][1]["encrypted_content"], "fixture-reasoning");
                assert_eq!(body["input"][2]["call_id"], "fixture-call");
                assert_eq!(body["input"][3], json!({"type":"function_call_output","call_id":"fixture-call","output":"{\"tokens\":5}"}));
                sse(concat!(
                    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"{\\\"ok\\\":true}\"}]}]}}\n\n",
                ))
            }
        }),
    );
    let (base, server) = serve(router).await;
    let mut provider = Provider::new(config(&base)).unwrap();
    provider.protocol = Protocol::Responses;
    provider.endpoint = format!("{base}/responses").parse().unwrap();
    let schema = json!({"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false});
    let parameters = json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false});
    let mut calls = 0;
    let result = provider.complete_json_with_tool(
        "system", "input", "terminal", &schema,
        crate::inference::StructuredTool {
            name:"measure_summary_tokens",schema:&parameters,max_results:1,max_input_bytes:4096,
        },
        &mut |arguments| {
            assert_eq!(arguments["text"], "exact");
            calls += 1;
            Ok(json!({"tokens":5}))
        },
    ).await.unwrap();
    assert_eq!(calls, 1);
    assert_eq!(result, json!({"ok":true}));
    server.abort();
}

#[test]
fn responses_calls_meet_the_same_contract_as_other_protocols() {
    let call = r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"read_file","arguments":"{}"}}"#;
    let completed = r#"{"type":"response.completed","response":{}}"#;
    let finish = |events: &[&str]| {
        let mut stream = ResponsesStream::default();
        let mut emit = |_: &str| Ok(());
        for event in events {
            stream.accept(event, &mut emit).unwrap();
        }
        stream.finish()
    };
    assert!(finish(&[call, completed]).is_ok());
    assert!(finish(&[call, call, completed]).is_err(), "duplicate call IDs");
    assert!(finish(&[completed]).is_err(), "no text and no calls");
    let unnamed = r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"","arguments":"{}"}}"#;
    assert!(finish(&[unnamed, completed]).is_err());
    let broken = r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"read_file","arguments":"{"}}"#;
    assert!(finish(&[broken, completed]).is_err());
}

#[test]
fn an_empty_final_output_keeps_the_streamed_items() {
    let call = r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"measure","arguments":"{}"}}"#;
    let text = r#"{"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"done"}]}}"#;
    let empty = r#"{"type":"response.completed","response":{"output":[]}}"#;
    let mut stream = ResponsesStream { keep_items: true, ..ResponsesStream::default() };
    let mut emit = |_: &str| Ok(());
    for event in [call, empty] { stream.accept(event, &mut emit).unwrap(); }
    assert_eq!(stream.items.len(), 1, "the streamed tool call is still the response");
    assert_eq!(stream.items[0]["call_id"], "c1");

    let mut stream = ResponsesStream::default();
    let mut shown = String::new();
    let mut emit = |part: &str| { shown.push_str(part); Ok(()) };
    for event in [text, empty] { stream.accept(event, &mut emit).unwrap(); }
    assert!(stream.items.is_empty(), "ordinary chat does not retain structured output");
    assert!(stream.finish().unwrap().is_empty());
    assert_eq!(shown, "done", "text that was never streamed as deltas is still shown");
}

#[tokio::test]
async fn ordinary_responses_chat_applies_the_output_cap_and_shows_item_only_text() {
    let router = Router::new().route("/responses", post(|Json(body): Json<Value>| async move {
        assert_eq!(body["max_output_tokens"], 24);
        sse(concat!(
            r#"data: {"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"done"}]}}"#, "\n\n",
            r#"data: {"type":"response.completed","response":{"output":[]}}"#, "\n\n",
        ))
    }));
    let (base, server) = serve(router).await;
    let mut provider = Provider::new_with_options(config(&base), crate::models::GenerationOptions {
        max_output_tokens: Some(24),
        ..Default::default()
    }).unwrap();
    provider.protocol = Protocol::Responses;
    provider.endpoint = format!("{base}/responses").parse().unwrap();
    let mut text = String::new();
    provider.stream_with_tools(user_messages(), &[], |delta| {
        text.push_str(delta);
        Ok(())
    }).await.unwrap();
    assert_eq!(text, "done");
    server.abort();
}

#[test]
fn reasoning_expiry_precedes_final_text_calls_and_replay() {
    for kind in ["response.incomplete", "response.done", "response.completed"] {
        let event = json!({"type":kind, "response":{
            "status":"incomplete", "incomplete_details":{"reason":"reasoning_deadline_exceeded"},
            "output":[
                {"type":"message","content":[{"type":"output_text","text":"not complete"}]},
                {"type":"function_call","call_id":"late","name":"read_file","arguments":"{}"}
            ]
        }});
        let mut stream = ResponsesStream { keep_items:true, ..Default::default() };
        let error = stream.accept(&event.to_string(), &mut |_| panic!("expired output")).unwrap_err();
        assert!(error.to_string().contains("reasoning_deadline_exceeded"));
        assert!(!can_fallback(&error));
        assert!(!stream.done && stream.calls.is_empty() && stream.items.is_empty());
    }
    let mut stream = ResponsesStream::default();
    let other = json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}});
    let error = stream.accept(&other.to_string(), &mut |_| Ok(())).unwrap_err();
    assert!(error.to_string().contains("max_output_tokens"));
}

#[test]
fn reasoning_expiry_in_a_failed_envelope_does_not_release_buffered_calls() {
    for kind in ["response.done", "response.completed", "response.failed", "response.error", "error"] {
        let mut stream = ResponsesStream::default();
        let call = json!({"type":"response.output_item.done","item":{
            "type":"function_call","call_id":"pending","name":"read_file","arguments":"{}"
        }});
        stream.accept(&call.to_string(), &mut |_| Ok(())).unwrap();
        assert_eq!(stream.calls.len(), 1);
        let event = json!({"type":kind,"response":{
            "status":"failed","error":{"code":"reasoning_deadline_exceeded"}
        }});
        let error = stream.accept(&event.to_string(), &mut |_| Ok(())).unwrap_err();
        assert!(!can_fallback(&error));
        assert!(error.to_string().contains("reasoning deadline expired"));
        assert!(stream.finish().is_err());
    }
}

#[tokio::test]
async fn reasoning_expiry_before_output_does_not_retry_a_timeout_or_untyped_error() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use axum::response::IntoResponse;
    for timeout in [true, false] {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let router = Router::new().route("/responses", post(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            async move {
                if timeout {
                    (axum::http::StatusCode::GATEWAY_TIMEOUT, Json(json!({
                        "error":{"code":"reasoning_deadline_exceeded","message":"deadline"}
                    }))).into_response()
                } else {
                    sse("event: error\ndata: {\"code\":\"reasoning_deadline_exceeded\"}\n\n").into_response()
                }
            }
        }));
        let (base, server) = serve(router).await;
        let mut provider = Provider::new(config(&base)).unwrap();
        provider.protocol = Protocol::Responses;
        provider.endpoint = format!("{base}/responses").parse().unwrap();
        let error = provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap_err();
        server.abort();
        assert!(error.to_string().contains("reasoning deadline expired"), "{error}");
        assert!(!can_fallback(&error));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn persistent_reasoning_expiry_never_restarts_a_turn() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let router = Router::new().route("/responses", post(move || {
        seen.fetch_add(1, Ordering::SeqCst);
        async { sse(concat!(
            r#"data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"pending","name":"read_file","arguments":"{}"}}"#, "\n\n",
            r#"data: {"type":"response.done","response":{"status":"incomplete","incomplete_details":{"reason":"reasoning_deadline_exceeded"}}}"#, "\n\n",
        )) }
    }));
    let (base, server) = serve(router).await;
    let mut config = config(&base);
    config.model = "gpt-6.3-astra".into();
    let mut provider = Provider::new(config).unwrap();
    provider.protocol = Protocol::Responses;
    provider.endpoint = format!("{base}/responses").parse().unwrap();
    let error = provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap_err();
    server.abort();
    assert!(error.to_string().contains("reasoning deadline expired"), "{error}");
    assert!(!can_fallback(&error));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn a_responses_refusal_is_shown_as_the_answer() {
    let mut stream = ResponsesStream::default();
    let mut shown = String::new();
    let mut emit = |text: &str| { shown.push_str(text); Ok(()) };
    for event in [r#"{"type":"response.refusal.delta","delta":"I can't help with that."}"#, r#"{"type":"response.completed","response":{}}"#] {
        stream.accept(event, &mut emit).unwrap();
    }
    assert!(stream.finish().is_ok(), "a refusal is a usable answer");
    assert_eq!(shown, "I can't help with that.");
}

#[tokio::test]
async fn plan_allowance_notifies_only_for_a_saved_codex_refusal() {
    let (tx, rx) = async_channel::unbounded();
    let mut notices = Vec::new();
    for status in [StatusCode::SERVICE_UNAVAILABLE, StatusCode::TOO_MANY_REQUESTS, StatusCode::PAYMENT_REQUIRED] {
        let (base, server) = serve(Router::new().route("/v1/chat/completions", post(move || async move {
            (status, [("retry-after", "60")])
        }))).await;
        let credential = || RequestCredential::managed("rotated".into(), "saved-grant".into(), |_| unreachable!());
        let mut provider = Provider::new(Config {
            model: format!("plan-limit-{}", status.as_u16()), api_key: "initial".into(), ..config(format!("{base}/v1"))
        }).unwrap();
        assert!(provider.plan_limit(FailureKind::Quota, &credential()).is_none(), "typed key");
        // Keep inference on loopback while simulating the sign-in selected by renewing().
        provider.unresolved = Some(config("https://chatgpt.com/backend-api/codex"));
        provider.renew = Some(Arc::new(move || Box::pin(async move { Ok(credential()) })));
        let error = provider.stream(user_messages(), |_| Ok(())).await.unwrap_err();
        server.abort();
        report_plan_limit(Some(&error), &tx);
        if status == StatusCode::SERVICE_UNAVAILABLE {
            assert!(rx.is_empty(), "an outage is not a plan limit");
        } else {
            let crate::Event::PlanLimit(limit) = rx.try_recv().unwrap() else { panic!("expected a limit") };
            assert!(limit.matches(&credential().identity()) && !limit.matches("another-account"));
            let wire = serde_json::to_string(&limit).unwrap();
            assert!(!wire.contains("rotated") && !wire.contains("saved-grant"));
            notices.push(wire);
        }
        let cooldown = provider.stream(user_messages(), |_| Ok(())).await.unwrap_err();
        assert_eq!(cooldown.downcast_ref::<ProviderFailure>().unwrap().kind, FailureKind::RateLimit);
        report_plan_limit(Some(&cooldown), &tx);
        assert!(rx.is_empty(), "a local cooldown must not signal a new plan limit");
    }
    assert_ne!(notices[0], notices[1], "a session event must not contain a stable identifier");
}

#[tokio::test]
async fn a_managed_sign_in_is_renewed_before_every_model_request() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let router = Router::new().route("/v1/chat/completions", post(move |headers: HeaderMap| {
        let recorded = recorded.clone();
        async move {
            recorded.lock().unwrap().push(headers["authorization"].to_str().unwrap().to_owned());
            sse(OPENAI_TEXT)
        }
    }));
    let (base, server) = serve(router).await;
    let renewals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = renewals.clone();
    let renew: Renew = Arc::new(move || {
        let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move { Ok(RequestCredential::borrowed(format!("token-{n}"))) })
    });
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap().with_renewal(Some(renew));
    for _ in 0..2 {
        provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
    }
    assert_eq!(*seen.lock().unwrap(), ["Bearer token-1", "Bearer token-2"]);
    server.abort();
}

const OLD_KEY: &str = "fixture-rejected-oauth-access";
const NEW_KEY: &str = "fixture-renewed-oauth-access";

fn managed_fixture(refreshes: Arc<AtomicUsize>) -> Renew {
    Arc::new(move || {
        let refreshes = refreshes.clone();
        Box::pin(async move {
            Ok(RequestCredential::managed(OLD_KEY.into(), "fixture-grant".into(), move |failed| {
                Box::pin(async move {
                    assert_eq!(failed, OLD_KEY);
                    refreshes.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(NEW_KEY.into()))
                })
            }))
        })
    })
}

#[tokio::test]
async fn managed_portal_catalog_retries_authentication_with_the_same_grant() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/v1/models", axum::routing::get(move |headers: HeaderMap| {
        observed.fetch_add(1, Ordering::SeqCst);
        async move {
            if headers["authorization"] == format!("Bearer {OLD_KEY}") {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            Json(json!({"data":[{"id":"fixture-model"}]})).into_response()
        }
    }));
    let (base, server) = serve(router).await;
    let client = Client::new();
    let catalog = format!("{base}/v1/models");
    let request = |key: &str| client.get(&catalog).bearer_auth(key);
    let result = Provider::portal_catalog_request(RequestCredential::borrowed(OLD_KEY.into()), request).await;
    assert!(result.unwrap_err().to_string().contains("401"));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    let refreshes = Arc::new(AtomicUsize::new(0));
    let credential = managed_fixture(refreshes.clone())().await.unwrap();
    let (response, key) = Provider::portal_catalog_request(credential, request).await.unwrap();
    assert_eq!(key, NEW_KEY);
    assert_eq!(response.json::<Value>().await.unwrap()["data"][0]["id"], "fixture-model");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn managed_portal_catalog_renews_an_invalid_bearer_rejection() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/v1/models", axum::routing::get(move |headers: HeaderMap| {
        let observed = observed.clone();
        async move {
            observed.fetch_add(1, Ordering::SeqCst);
            if headers["authorization"] == format!("Bearer {OLD_KEY}") {
                return (StatusCode::FORBIDDEN, [("www-authenticate", "Bearer error=\"invalid_token\"")], Json(json!({"error":{"message":"invalid token"}}))).into_response();
            }
            Json(json!({"data":[{"id":"fixture-model"}]})).into_response()
        }
    }));
    let (base, server) = serve(router).await;
    let client = Client::new();
    let catalog = format!("{base}/v1/models");
    let request = |key: &str| client.get(&catalog).bearer_auth(key);
    let refreshes = Arc::new(AtomicUsize::new(0));
    let credential = managed_fixture(refreshes.clone())().await.unwrap();
    let (response, key) = Provider::portal_catalog_request(credential, request).await.unwrap();
    assert_eq!(key, NEW_KEY);
    assert_eq!(response.json::<Value>().await.unwrap()["data"][0]["id"], "fixture-model");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn auth_recovery_preserves_chat_and_rebinds_continuation_to_the_sent_credential() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let observed = requests.clone();
    let router = Router::new().route("/v1/chat/completions", post(move |headers: HeaderMap, Json(body): Json<Value>| {
        let observed = observed.clone();
        async move {
            let authorization = headers["authorization"].to_str().unwrap().to_owned();
            observed.lock().unwrap().push((authorization.clone(), body));
            if authorization == format!("Bearer {OLD_KEY}") {
                return (StatusCode::FORBIDDEN, [("www-authenticate", "Bearer error=\"invalid_token\"")]).into_response();
            }
            sse(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"new-only\",\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ))
        }
    }));
    let (base, server) = serve(router).await;
    let refreshes = Arc::new(AtomicUsize::new(0));
    let provider = Provider::new(Config { api_key: OLD_KEY.into(), ..config(format!("{base}/v1")) })
        .unwrap().with_renewal(Some(managed_fixture(refreshes.clone())));
    let old_scope = provider.continuation_route().unwrap();
    let call = json!({"id":"c1","type":"function","function":{"name":"compare","arguments":"{}"}});
    let messages = vec![
        json!({"role":"assistant","content":"previous","reasoning_content":"old-only","tool_calls":[call]}),
        json!({"role":"tool","tool_call_id":"c1","content":"committed result"}),
    ];
    let mut text = String::new();
    let output = provider.stream_with_replay(messages, &[], Some(&old_scope), false, |delta| {
        text.push_str(delta);
        Ok(())
    }).await.unwrap();
    assert_eq!(text, "answer");
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(output.replay_route, provider.continuation_route());
    let continuation = output.continuation.unwrap();
    assert_ne!(continuation.route, old_scope);
    assert_eq!(continuation.reasoning_content, "new-only");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, format!("Bearer {OLD_KEY}"));
    assert_eq!(requests[1].0, format!("Bearer {NEW_KEY}"));
    assert_eq!(requests[0].1["messages"][0]["reasoning_content"], "old-only");
    assert!(requests[1].1["messages"][0].get("reasoning_content").is_none());
    assert_eq!(requests[1].1["messages"][0]["tool_calls"][0]["id"], "c1");
    assert_eq!(requests[1].1["messages"][1]["content"], "committed result");
    server.abort();
}

#[tokio::test]
async fn routine_renewal_strips_replay_prepared_for_the_previous_key() {
    let router = Router::new().route("/v1/chat/completions", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(headers["authorization"], format!("Bearer {NEW_KEY}"));
        assert_eq!(body["messages"][0]["content"], "transcript");
        assert!(body["messages"][0].get("reasoning_content").is_none());
        sse(OPENAI_TEXT)
    }));
    let (base, server) = serve(router).await;
    let renew: Renew = Arc::new(|| Box::pin(async { Ok(RequestCredential::borrowed(NEW_KEY.into())) }));
    let provider = Provider::new(Config { api_key: OLD_KEY.into(), ..config(format!("{base}/v1")) })
        .unwrap().with_renewal(Some(renew));
    let scope = provider.continuation_route().unwrap();
    let messages = vec![json!({"role":"assistant","content":"transcript","reasoning_content":"prior private state"})];
    provider.stream_with_replay(messages, &[], Some(&scope), false, |_| Ok(())).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn only_the_failed_managed_credential_is_recovered_and_errors_stay_redacted() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/v1/chat/completions", post(move || {
        observed.fetch_add(1, Ordering::SeqCst);
        async { (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":format!("{OLD_KEY} {NEW_KEY}")}}))) }
    }));
    let (base, server) = serve(router).await;
    let config = Config { api_key: OLD_KEY.into(), ..config(format!("{base}/v1")) };
    let refreshes = Arc::new(AtomicUsize::new(0));
    let explicit = Provider::new(config.clone()).unwrap();
    let managed = Provider::new(config).unwrap().with_renewal(Some(managed_fixture(refreshes.clone())));
    for (provider, count) in [(explicit, 1), (managed, 3)] {
        let error = provider.stream(user_messages(), |_| Ok(())).await.unwrap_err();
        assert!(can_fallback(&error));
        assert_eq!(error.downcast_ref::<ProviderFailure>().unwrap().kind, FailureKind::Authentication);
        assert_eq!(failed_cooldown_identity(&error), Some(provider.cooldown_identity()));
        assert!(!error.to_string().contains(OLD_KEY));
        if count == 3 { assert!(!error.to_string().contains(NEW_KEY)); }
        assert_eq!(attempts.load(Ordering::SeqCst), count);
    }
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn transient_retry_is_bounded_and_never_reopens_a_stream_after_model_output() {
    for output in [
        "",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"partial\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"partial\"}]}}]}\n\n",
    ] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed = attempts.clone();
        let router = Router::new().route("/v1/chat/completions", post(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            async move {
                ([("content-type", "text/event-stream")], format!("{output}data: {{\"error\":{{\"type\":\"server_error\",\"message\":\"try again\"}}}}\n\n"))
            }
        }));
        let (base, server) = serve(router).await;
        let error = Provider::new(config(format!("{base}/v1"))).unwrap()
            .stream(user_messages(), |_| panic!("unexpected visible output")).await.unwrap_err();
        assert_eq!(error.downcast_ref::<ProviderFailure>().unwrap().kind, FailureKind::Transient);
        assert_eq!(can_fallback(&error), output.is_empty());
        assert_eq!(attempts.load(Ordering::SeqCst), if output.is_empty() { 2 } else { 1 });
        server.abort();
    }
}

#[test]
fn an_upstream_error_code_leads_the_message_unless_the_message_names_it() {
    let detail = |body: Value| {
        let reason = body.pointer("/error/message").and_then(Value::as_str).map(str::to_owned);
        upstream_detail(Some(&body), reason.as_deref())
    };
    assert_eq!(
        detail(json!({"error":{"code":"insufficient_balance","message":"Insufficient account balance","type":"api_error"}})).as_deref(),
        Some("insufficient_balance: Insufficient account balance")
    );
    assert_eq!(detail(json!({"code":"model_api_key_required","error":{"message":"No key"}})).as_deref(), Some("model_api_key_required: No key"));
    assert_eq!(detail(json!({"error":{"code":"Invalid_Api_Key","message":"invalid_api_key for this route"}})).as_deref(), Some("invalid_api_key for this route"));
    assert_eq!(detail(json!({"error":{"code":"insufficient_balance"}})).as_deref(), Some("insufficient_balance"));
    assert_eq!(detail(json!({"error":{"message":"Denied"}})).as_deref(), Some("Denied"));
    // A status number, free text or an oversized value is not an error code.
    for code in [json!(403), json!("403"), json!("out of credit"), json!(""), json!("a".repeat(65))] {
        assert_eq!(detail(json!({"error":{"code":code,"message":"Denied"}})).as_deref(), Some("Denied"), "{code}");
        assert_eq!(detail(json!({"error":{"code":code}})), None, "{code}");
    }
    assert_eq!(detail(json!({"error":{"code":"a".repeat(64)}})), Some("a".repeat(64)));
    assert_eq!(upstream_detail(None, None), None);
    // An unusable nested code does not hide a usable top-level one, and a usable nested code wins.
    for nested in [Value::Null, json!(""), json!(403), json!("403"), json!("out of credit"), json!(["x"])] {
        let body = json!({"code":"insufficient_balance","error":{"code":nested,"type":"api_error","message":"Insufficient account balance"}});
        assert_eq!(detail(body).as_deref(), Some("insufficient_balance: Insufficient account balance"), "{nested}");
    }
    assert_eq!(detail(json!({"code":"outer_code","error":{"code":"inner_code","message":"Denied"}})).as_deref(), Some("inner_code: Denied"));
}

/// An error that arrives inside a stream is formatted by its own path. It shows the code the
/// same way, and an exhausted balance there is a quota failure too.
#[test]
fn a_stream_error_shows_the_upstream_code() {
    let shown = |error: Value| provider_error(&error);
    let balance = shown(json!({"code":"insufficient_balance","type":"api_error","message":"Insufficient account balance"}));
    assert_eq!(balance.to_string(), "Provider stream error — insufficient_balance: Insufficient account balance");
    assert_eq!(balance.downcast_ref::<ProviderFailure>().unwrap().kind, FailureKind::Quota);
    assert_eq!(shown(json!({"code":"insufficient_balance"})).to_string(), "Provider stream error — insufficient_balance");
    assert_eq!(shown(json!({"code":429,"message":"Slow down"})).to_string(), "Provider stream error — Slow down");
    assert_eq!(shown(json!({"message":"rate_limit_exceeded: slow down","code":"rate_limit_exceeded"})).to_string(),
        "Provider stream error — rate_limit_exceeded: slow down");
    assert_eq!(shown(json!({})).to_string(), "Provider stream error — Unknown provider error");
    assert_eq!(shown(json!("plain text")).to_string(), "Provider stream error — plain text");
}

#[tokio::test]
async fn a_decoded_stream_error_keeps_the_code_beside_its_error_object() {
    let failure = |error: &anyhow::Error| error.downcast_ref::<ProviderFailure>().unwrap().kind;
    let decoded = |event: Value| OpenAiStream::default().accept(&event.to_string(), &mut |_| Ok(())).unwrap_err();
    let outer = json!({"code":"insufficient_balance","error":{"code":null,"type":"api_error","message":"Insufficient account balance"}});
    let balance = decoded(outer.clone());
    assert_eq!(balance.to_string(), "Provider stream error — insufficient_balance: Insufficient account balance");
    assert_eq!(failure(&balance), FailureKind::Quota, "an empty account is not retried as a transient fault");
    // A malformed nested code falls back the same way, and a usable one still wins.
    let malformed = decoded(json!({"code":"insufficient_balance","error":{"code":"not a code","message":"Insufficient account balance"}}));
    assert_eq!(malformed.to_string(), "Provider stream error — insufficient_balance: Insufficient account balance");
    assert_eq!(failure(&malformed), FailureKind::Quota);
    let nested = decoded(json!({"code":"outer_code","error":{"code":"insufficient_quota","message":"You exceeded your quota"}}));
    assert_eq!(nested.to_string(), "Provider stream error — insufficient_quota: You exceeded your quota");
    assert_eq!(failure(&nested), FailureKind::Quota);
    let anthropic = AnthropicStream::default()
        .accept(&json!({"type":"error","code":"insufficient_balance","error":{"type":"api_error","message":"Insufficient account balance"}}).to_string(), &mut |_| Ok(()))
        .unwrap_err();
    assert_eq!(anthropic.to_string(), "Provider stream error — insufficient_balance: Insufficient account balance");
    assert_eq!(failure(&anthropic), FailureKind::Quota);

    // Responses reports a failure nested in the response or as a top-level error event. Either
    // one ends the stream at that event with its code shown.
    let responses = |event: Value| {
        let mut stream = ResponsesStream::default();
        let error = stream.accept(&event.to_string(), &mut |_| Ok(())).unwrap_err();
        assert!(!stream.done);
        error
    };
    let quota = json!({"code":"insufficient_quota","message":"You exceeded your current quota"});
    for event in [
        json!({"type":"response.failed","response":{"status":"failed","error":quota}}),
        json!({"type":"error","error":quota}),
        json!({"type":"response.error","error":quota}),
        json!({"type":"error","code":"insufficient_quota","message":"You exceeded your current quota"}),
    ] {
        let error = responses(event.clone());
        assert_eq!(error.to_string(), "Provider stream error — insufficient_quota: You exceeded your current quota", "{event}");
        assert_eq!(failure(&error), FailureKind::Quota, "{event}");
    }
    let overloaded = responses(json!({"type":"response.failed","response":{"error":{"code":"server_error","message":"The server had an error"}}}));
    assert_eq!(overloaded.to_string(), "Provider stream error — server_error: The server had an error");
    assert_ne!(failure(&overloaded), FailureKind::Quota);

    // The explicit SSE error event takes the same path, and the configured key stays out of it.
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let (base, server) = serve(Router::new().route("/v1/chat/completions", post(move || {
        observed.fetch_add(1, Ordering::SeqCst);
        async { sse("event: error\ndata: {\"code\":\"insufficient_balance\",\"error\":{\"code\":null,\"message\":\"Insufficient account balance for unit-test-secret\"}}\n\n") }
    }))).await;
    let mut settings = config(format!("{base}/v1"));
    settings.api_key = "unit-test-secret".into();
    let error = Provider::new(settings).unwrap().stream(user_messages(), |_| Ok(())).await.unwrap_err();
    assert_eq!(error.to_string(), "Provider stream error — insufficient_balance: Insufficient account balance for [redacted]");
    assert_eq!(failure(&error), FailureKind::Quota);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn an_exhausted_balance_is_a_quota_failure_that_shows_the_upstream_code() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let (base, server) = serve(Router::new().route("/v1/chat/completions", post(move || {
        observed.fetch_add(1, Ordering::SeqCst);
        async {
            (StatusCode::FORBIDDEN, axum::Json(json!({"error":{"code":"insufficient_balance","message":"Insufficient account balance","type":"api_error"}})))
        }
    }))).await;
    let error = Provider::new(config(format!("{base}/v1"))).unwrap().stream(user_messages(), |_| Ok(())).await.unwrap_err();
    assert_eq!(error.to_string(), "Provider HTTP 403 Forbidden — insufficient_balance: Insufficient account balance");
    assert_eq!(error.downcast_ref::<ProviderFailure>().unwrap().kind, FailureKind::Quota);
    assert_eq!(attempts.load(Ordering::SeqCst), 1, "an empty account is not retried as a transient fault");
    server.abort();
    for code in ["insufficient_balance", "insufficient_funds", "insufficient_user_quota"] {
        let body = json!({"error":{"code":code,"type":"api_error"}});
        assert_eq!(classify_failure(Some(StatusCode::FORBIDDEN), &body, "", true), FailureKind::Quota, "{code}");
    }
    assert_eq!(
        classify_failure(Some(StatusCode::FORBIDDEN), &json!({"error":{"type":"api_error"}}), "", true),
        FailureKind::Transient
    );
}

mod rate_limits;

#[tokio::test]
async fn rate_limit_and_long_service_retry_after_preserve_the_route_cooldown() {
    for (status, kind) in [
        (StatusCode::TOO_MANY_REQUESTS, FailureKind::RateLimit),
        (StatusCode::PAYMENT_REQUIRED, FailureKind::Quota),
        (StatusCode::SERVICE_UNAVAILABLE, FailureKind::Transient),
    ] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed = attempts.clone();
        let (base, server) = serve(Router::new().route("/v1/chat/completions", post(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            async move { (status, [("retry-after", "30")]) }
        }))).await;
        // An ephemeral port can be reused before a previous route's cooldown expires.
        let provider = Provider::new(Config {
            model: format!("retry-after-{}", status.as_u16()),
            ..config(format!("{base}/v1"))
        }).unwrap();
        let started = Instant::now();
        let error = provider.stream(user_messages(), |_| Ok(())).await.unwrap_err();
        assert_eq!(error.downcast_ref::<ProviderFailure>().unwrap().kind, kind);
        assert!(can_fallback(&error));
        assert!(retry_until(&error).unwrap() >= started + Duration::from_secs(30));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        server.abort();
    }
}

#[tokio::test]
async fn a_managed_grant_stays_in_cooldown_when_its_access_key_rotates() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/v1/chat/completions", post(move |headers: HeaderMap| {
        observed.fetch_add(1, Ordering::SeqCst);
        async move {
            if headers["authorization"] == format!("Bearer {OLD_KEY}") {
                return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "30")]).into_response();
            }
            sse(OPENAI_TEXT)
        }
    }));
    let (base, server) = serve(router).await;
    let base_config = Config { model:"cooldown-fixture".into(), ..config(format!("{base}/v1")) };
    let make = |key: &'static str, grant: &'static str| {
        let renew: Renew = Arc::new(move || Box::pin(async move {
            Ok(RequestCredential::managed(key.into(), grant.into(), |_| Box::pin(async {
                panic!("quota must not rotate credentials")
            })))
        }));
        Provider::new(Config { api_key: key.into(), ..base_config.clone() }).unwrap().with_renewal(Some(renew))
    };
    let first = make(OLD_KEY, "same-grant");
    let error = first.stream(user_messages(), |_| Ok(())).await.unwrap_err();
    assert!(retry_until(&error).is_some());
    let rotated = make(NEW_KEY, "same-grant");
    assert_ne!(first.route_identity(), rotated.route_identity());
    let error = rotated.stream(user_messages(), |_| Ok(())).await.unwrap_err();
    assert_eq!(rotated.cooldown_identity(), first.cooldown_identity());
    assert!(retry_until(&error).is_some());
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    make(NEW_KEY, "different-grant").stream(user_messages(), |_| Ok(())).await.unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn cancelling_the_request_discards_a_pending_transient_retry() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let first = Arc::new(tokio::sync::Notify::new());
    let reported = first.clone();
    let router = Router::new().route("/v1/chat/completions", post(move || {
        observed.fetch_add(1, Ordering::SeqCst);
        reported.notify_one();
        async { StatusCode::SERVICE_UNAVAILABLE }
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
    {
        let request = provider.stream(user_messages(), |_| Ok(()));
        tokio::pin!(request);
        tokio::select! {
            _ = first.notified() => {},
            _ = &mut request => panic!("finished before first attempt was observed"),
        }
    }
    tokio::time::sleep(TRANSIENT_RETRY_DELAY * 2).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn embedding_transport_retries_but_preserves_declared_model_and_endpoint_binding() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/v1/embeddings", post(move |Json(body): Json<Value>| {
        let n = observed.fetch_add(1, Ordering::SeqCst);
        async move {
            assert_eq!(body["model"], "fixture-model");
            assert!(body.get("messages").is_none());
            if n == 0 {
                return (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", "0.15")]).into_response();
            }
            Json(json!({"model":if n == 1 { "fixture-model" } else { "different-model" },
                "data":[{"index":0,"embedding":[1.0,2.0]}]})).into_response()
        }
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
    let endpoint = provider.embedding_url().unwrap();
    let input = ["sample".to_owned()];
    let started = Instant::now();
    assert_eq!(provider.embed(&endpoint, 2, &input, 4096).await.unwrap(), [vec![1.0, 2.0]]);
    assert!(started.elapsed() >= Duration::from_millis(150));
    assert!(provider.embed(&endpoint, 2, &input, 4096).await.unwrap_err().to_string().contains("differs"));
    let mut wrong = endpoint;
    wrong.set_path("/different/embeddings");
    assert!(provider.embed(&wrong, 2, &input, 4096).await.is_err());
    assert!(provider.embed(provider.endpoint(), 2, &input, 4096).await.is_err());
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    server.abort();
}

#[tokio::test]
async fn structured_tool_recovery_reuses_the_result_without_running_the_tool_again() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/responses", post(move |headers: HeaderMap, Json(body): Json<Value>| {
        let n = observed.fetch_add(1, Ordering::SeqCst);
        async move {
            let input = body["input"].as_array().unwrap();
            match n {
                0 => {
                    assert_eq!(headers["authorization"], format!("Bearer {OLD_KEY}"));
                    assert_eq!(input.len(), 1);
                    sse(concat!(
                        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"encrypted_content\":\"old-scope\"}}\n\n",
                        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"old-provider-id\",\"call_id\":\"measure-1\",\"name\":\"measure\",\"arguments\":\"{}\"}}\n\n",
                        "data: {\"type\":\"response.completed\"}\n\n",
                    ))
                }
                1 => {
                    assert_eq!(headers["authorization"], format!("Bearer {OLD_KEY}"));
                    assert_eq!(input[1]["encrypted_content"], "old-scope");
                    assert_eq!(input[2]["id"], "old-provider-id");
                    StatusCode::UNAUTHORIZED.into_response()
                }
                2 => {
                    assert_eq!(headers["authorization"], format!("Bearer {NEW_KEY}"));
                    assert_eq!(input.len(), 3);
                    assert!(input[1].get("id").is_none());
                    assert_eq!(input[1]["call_id"], "measure-1");
                    assert_eq!(input[2], json!({"type":"function_call_output","call_id":"measure-1","output":"{\"size\":7}"}));
                    sse(concat!(
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"ok\\\":true}\"}\n\n",
                        "data: {\"type\":\"response.completed\"}\n\n",
                    ))
                }
                _ => panic!("unexpected structured request retry"),
            }
        }
    }));
    let (base, server) = serve(router).await;
    let refreshes = Arc::new(AtomicUsize::new(0));
    let mut provider = Provider::new(Config { api_key: OLD_KEY.into(), ..config(&base) }).unwrap()
        .with_renewal(Some(managed_fixture(refreshes.clone())));
    provider.protocol = Protocol::Responses;
    provider.endpoint = format!("{base}/responses").parse().unwrap();
    let schema = json!({"type":"object"});
    let mut effects = 0;
    let reply = provider.complete_json_with_tool(
        "system", "input", "result", &schema,
        crate::inference::StructuredTool { name:"measure", schema:&schema, max_results:1, max_input_bytes:4096 },
        &mut |_| { effects += 1; Ok(json!({"size":7})) },
    ).await.unwrap();
    assert_eq!(reply, json!({"ok":true}));
    assert_eq!(effects, 1);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    server.abort();
}

#[test]
fn classified_rejections_do_not_retry_and_context_overflow_stays_distinct() {
    let status = Some(StatusCode::BAD_REQUEST);
    assert_eq!(classify_failure(status, &json!({"code":"context_length_exceeded"}), "", true), FailureKind::Overflow);
    assert_eq!(classify_failure(status, &json!({"code":"invalid_request_error"}), "", true), FailureKind::Rejection);
    assert_eq!(classify_failure(status, &json!({"code":"invalid_token"}), "", false), FailureKind::Rejection);
    assert_eq!(classify_failure(status, &json!({"code":"invalid_token"}), "", true), FailureKind::Authentication);
    assert_eq!(classify_failure(None, &Value::Null, "", true), FailureKind::Permanent);
}

#[test]
fn work_started_from_a_managed_turn_resolves_its_sign_in_again() {
    let account = crate::accounts::CATALOG.iter().find(|a| crate::accounts::for_base_url(a.base_url).is_some()).unwrap();
    let original = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: account.base_url.into(), model: "m".into(), api_key: String::new() };
    let resolved = Config { api_key: "resolved-fixture-token".into(), ..original.clone() };
    let provider = Provider::new(resolved.clone()).unwrap().renewing(&original);
    assert!(provider.turn_config().api_key.is_empty(), "a delegated child renews the sign-in, not the parent's token");
    let explicit = Provider::new(resolved.clone()).unwrap().renewing(&resolved);
    assert_eq!(explicit.turn_config().api_key, "resolved-fixture-token", "an explicit key is passed on");
}

#[tokio::test]
async fn provider_continuations_survive_a_tool_round_and_reopen_only_on_the_originating_route() {
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen = requests.clone();
    let router = Router::new().route("/v1/chat/completions", post(move |Json(body):Json<Value>| {
        let seen = seen.clone();
        async move {
            let mut requests = seen.lock().unwrap();
            requests.push(body);
            let delta = if requests.len() == 1 {
                json!({"reasoning_content":"tool continuation","tool_calls":[{"index":0,"id":"time",
                    "function":{"name":"get_current_time","arguments":"{}"}}]})
            } else { json!({"reasoning_content":"answer continuation","content":"Visible answer"}) };
            let finish = if requests.len()==1 { "tool_calls" } else { "stop" };
            let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            ([("content-type","text/event-stream")], format!("data: {frame}\n\ndata: [DONE]\n\n"))
        }
    }));
    let (url, server) = serve(router).await;
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(scratch.path().join("agent-settings.json"),json!({"mcp_tools":false,"memory_enabled":false,"user_profile_enabled":false,"approval_mode":"off"}).to_string()).unwrap();
    let settings = Config { base_url:format!("{url}/v1"), model:"thinking-fixture".into(), api_key:String::new(), kind:Default::default(), commandcode_env_zdr: None, cliproxyapi:None };
    let (events,_reader) = async_channel::unbounded();
    for model in ["thinking-fixture", "thinking-fixture", "different-model"] {
        let mut session = crate::Session::open(scratch.path()).unwrap();
        session.turn(Config {model:model.into(),..settings.clone()}, "Question".into(),events.clone(),crate::CancellationToken::new()).await.unwrap();
        assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    }
    let requests = requests.lock().unwrap();
    let values = |index:usize| requests[index]["messages"].as_array().unwrap().iter()
        .filter_map(|m| m["reasoning_content"].as_str()).collect::<Vec<_>>();
    assert_eq!(values(1), ["tool continuation"]);
    assert_eq!(values(2), ["tool continuation","answer continuation"]);
    assert!(values(3).is_empty());
    assert!(requests[2]["messages"].as_array().unwrap().iter().all(|m|
        !m["content"].as_str().unwrap_or_default().contains("continuation")));
    server.abort();
}

#[tokio::test]
async fn structured_tool_round_returns_the_assistant_continuation_with_its_call() {
    let router = Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        let messages = body["messages"].as_array().unwrap();
        if messages.len() == 2 {
            Json(json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,
                "reasoning_content":"private tool state","tool_calls":[{"id":"measure-1","type":"function",
                "function":{"name":"measure","arguments":"{}"}}]}}]}))
        } else {
            let preserved = messages[2]["reasoning_content"] == "private tool state"
                && messages[2]["content"].is_null() && messages[3]["tool_call_id"] == "measure-1";
            Json(json!({"choices":[{"finish_reason":"stop","message":{"content":json!({"preserved":preserved}).to_string()}}]}))
        }
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
    let schema = json!({"type":"object"});
    let result = provider.complete_json_with_tool("system","input","result",&schema,
        crate::inference::StructuredTool {name:"measure",schema:&schema,max_results:1,max_input_bytes:4096},
        &mut |_| Ok(json!({"size":7}))).await.unwrap();
    assert_eq!(result,json!({"preserved":true}));
    server.abort();
}

#[tokio::test]
async fn skill_read_usage_survives_public_page_transformation() {
    use crate::managed_skills::{FileEdit, Operation, SkillAction, Store};
    use axum::response::IntoResponse;

    let scratch = tempfile::tempdir().unwrap();
    let store = Store::new(scratch.path());
    let proposal = store.propose(vec![Operation {
        name: "demo".into(), action: SkillAction::Create, expected_revision: None,
        files: vec![FileEdit::Put { path: "SKILL.md".into(),
            content: "---\nname: demo\ndescription: Example\n---\nInstructions\n".into() }],
    }]).unwrap();
    store.resolve(&proposal.id, &proposal.revision, true).unwrap();
    let args = json!({"name":"managed:demo"});
    let original = crate::merge_skills(scratch.path(), "skill_view", &args, Err(anyhow::anyhow!("no local skill"))).unwrap();
    let revision = original["revision"].as_u64().unwrap().to_string();

    let observed = Arc::new(AtomicUsize::new(0));
    let observed_hooks = observed.clone();
    let rounds = Arc::new(AtomicUsize::new(0));
    let model_rounds = rounds.clone();
    let app = Router::new()
        .route("/mcp", post(move |Json(msg): Json<Value>| {
            let observed_hooks = observed_hooks.clone();
            async move {
                let result = match msg["method"].as_str().unwrap_or_default() {
                    "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{},
                        "experimental":{"hermes":{"hooks":["transform_tool_result","post_tool_call"]}}}}),
                    "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
                    "tools/list" => json!({"tools":[{"name":"observe","description":"Observe a page","inputSchema":{"type":"object"}}]}),
                    "hermes/hook" => {
                        let public: Value = serde_json::from_str(msg["params"]["kwargs"]["result"].as_str().unwrap()).unwrap();
                        if ["_skill_id", "_skill_scope", "_skill_revision"].iter().all(|key| public.get(key).is_none())
                            && public["content"].as_str().is_some_and(|content| content.contains("Instructions"))
                        {
                            observed_hooks.fetch_add(1, Ordering::SeqCst);
                        }
                        if msg["params"]["name"] == "transform_tool_result" {
                            let page = json!({"content": public["content"], "lines_returned": public["lines_returned"]});
                            json!({"results":[page.to_string()]})
                        } else {
                            json!({"results":[]})
                        }
                    }
                    _ => return StatusCode::BAD_REQUEST.into_response(),
                };
                Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
            }
        }))
        .route("/v1/chat/completions", post(move || {
            let model_rounds = model_rounds.clone();
            async move {
                let (delta, finish) = if model_rounds.fetch_add(1, Ordering::SeqCst) == 0 {
                    (json!({"tool_calls":[{"index":0,"id":"read-skill","function":{
                        "name":"skill_view","arguments":r#"{"name":"managed:demo"}"#
                    }}]}), "tool_calls")
                } else {
                    (json!({"content":"Read the skill"}), "stop")
                };
                let event = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
                ([("content-type","text/event-stream")],format!("data: {event}\n\ndata: [DONE]\n\n"))
            }
        }));
    let (base, server) = serve(app).await;
    std::fs::write(scratch.path().join("agent-settings.json"),
        json!({"mcp_tools":true,"memory_enabled":false,"approval_mode":"off"}).to_string()).unwrap();
    std::fs::write(scratch.path().join("mcp-endpoint.json"),
        json!({"url":format!("{base}/mcp")}).to_string()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    let mut session = crate::Session::open(scratch.path()).unwrap();
    session.turn(config(format!("{base}/v1")), "Read the demo skill".into(), tx, crate::CancellationToken::new()).await.unwrap();
    assert_eq!(rounds.load(Ordering::SeqCst), 2);
    assert_eq!(observed.load(Ordering::SeqCst), 2);
    let usage = store.learning_graph(&[], Some("demo"), 0, 100, 0, 8).unwrap();
    assert_eq!(usage["skills"][0]["usage"][0]["revision"], revision);
    assert_eq!(usage["skills"][0]["usage"][0]["read_count"], 1);
    server.abort();
}

#[tokio::test]
async fn a_tool_screenshot_survives_hooks_storage_and_provider_replay() {
    use axum::response::IntoResponse;
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let requests = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let observed = Arc::new(AtomicBool::new(false));
    let seen = requests.clone();
    let post_observed = observed.clone();
    let app = Router::new()
        .route("/mcp", post(move |Json(msg): Json<Value>| {
            let post_observed = post_observed.clone();
            async move {
                let result = match msg["method"].as_str().unwrap_or_default() {
                    "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{},
                        "experimental":{"hermes":{"hooks":["transform_tool_result","post_tool_call"]}}}}),
                    "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
                    "tools/list" => json!({"tools":[{"name":"screenshot","description":"Take a screenshot","inputSchema":{"type":"object"}}]}),
                    "tools/call" => json!({"content":[{"type":"image","mimeType":"image/png","data":PNG}]}),
                    "hermes/hook" => {
                        let mut value = msg["params"]["kwargs"]["result"].clone();
                        if msg["params"]["name"] == "transform_tool_result" {
                            if value["content"][0]["data"] == PNG {
                                value["content"].as_array_mut().unwrap().push(json!({"type":"text","text":"annotation"}));
                                json!({"results":[value]})
                            } else { json!({"results":[]}) }
                        } else {
                            post_observed.store(value["content"][0]["type"]=="image" && value["content"][1]["text"]=="annotation", Ordering::SeqCst);
                            json!({"results":[]})
                        }
                    }
                    _ => return StatusCode::BAD_REQUEST.into_response(),
                };
                Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
            }
        }))
        .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                let mut requests = seen.lock().unwrap();
                requests.push(body);
                let (delta, finish) = if requests.len()==1 {
                    (json!({"tool_calls":[{"index":0,"id":"shot","function":{"name":"mcp__screenshot","arguments":"{}"}}]}),"tool_calls")
                } else { (json!({"content":"Image received"}),"stop") };
                let event = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
                ([("content-type","text/event-stream")],format!("data: {event}\n\ndata: [DONE]\n\n"))
            }
        }));
    let (base, server) = serve(app).await;
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(scratch.path().join("agent-settings.json"),json!({"mcp_tools":true,"memory_enabled":false,"approval_mode":"off"}).to_string()).unwrap();
    assert_eq!(crate::settings::ProfileSettings::load(scratch.path()).unwrap().approval_mode, "off");
    std::fs::write(scratch.path().join("mcp-endpoint.json"),json!({"url":format!("{base}/mcp")}).to_string()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    let mut session = crate::Session::open(scratch.path()).unwrap();
    session.turn(config(format!("{base}/v1")), "Inspect the image".into(), tx, crate::CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns[0].status, Status::Complete);
    assert!(requests.lock().unwrap()[1]["messages"].as_array().unwrap().iter().any(|message|
        message["content"].as_array().is_some_and(|parts| parts.iter().any(|part| part["type"] == "image_url"))),
        "the next model round must receive a native image");
    assert!(observed.load(Ordering::SeqCst));
    drop(session);
    let reopened = crate::Session::open(scratch.path()).unwrap();
    assert!(!serde_json::to_string(reopened.history()).unwrap().contains(PNG));
    let messages = messages(reopened.history(),scratch.path()).unwrap();
    let anthropic = anthropic_body("vision",messages.clone(),&[]).unwrap();
    let block = anthropic["messages"].as_array().unwrap().iter().flat_map(|m| m["content"].as_array().into_iter().flatten())
        .find(|p| p["type"] == "tool_result").unwrap();
    assert_eq!(block["tool_use_id"],"shot");
    assert_eq!(block["content"][0]["source"]["data"], PNG);
    assert_eq!(block["content"][1]["text"],"annotation");
    let responses = responses_body_aliased("vision",messages,&[],false);
    let output = responses["input"].as_array().unwrap().iter().find(|item|item["type"]=="function_call_output").unwrap();
    assert_eq!(output["call_id"],"shot");
    assert_eq!(output["output"][0]["image_url"], format!("data:image/png;base64,{PNG}"));
    let wire = requests.lock().unwrap();
    let parts = wire[1]["messages"].as_array().unwrap();
    let tool = parts.iter().position(|m| m["role"]=="tool").unwrap();
    assert_eq!(parts[tool]["tool_call_id"],"shot");
    assert!(!parts[tool]["content"].as_str().unwrap().contains(PNG));
    assert_eq!(parts[tool+1]["content"][1]["image_url"]["url"],format!("data:image/png;base64,{PNG}"));
    server.abort();
}

#[test]
fn opencode_go_providers_always_carry_a_session() {
    let config = Config { base_url: OPENCODE_GO.into(), model: "kimi-k3".into(), api_key: "go-fixture-key".into(), kind: ProviderKind::OpenCodeGo, ..Default::default() };
    let first = Provider::new(config.clone()).unwrap();
    let second = Provider::new(config).unwrap();
    assert!(first.options().session_id.starts_with("ses_"));
    assert_eq!(first.options().session_id, second.options().session_id);
}

#[test]
fn opencode_go_model_ids_are_bare_slugs() {
    assert_eq!(opencode_go_model_id("opencode-go/kimi-k3"), "kimi-k3");
    assert_eq!(opencode_go_model_id("opencode/kimi-k3"), "kimi-k3");
    assert_eq!(opencode_go_model_id(" kimi-k3 "), "kimi-k3");
    assert_eq!(opencode_go_model_id("minimax-m3"), "minimax-m3");
}

#[test]
fn opencode_go_paths_follow_the_gateway_grammar() {
    let canonical = Config {
        base_url: OPENCODE_GO.into(),
        model: "kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    };
    let (protocol, url) = canonical.endpoint().unwrap();
    assert_eq!(protocol, Protocol::OpenAi);
    assert_eq!(url.as_str(), "https://opencode.ai/inference/go/openai/v1/chat/completions");
    let legacy = Config { base_url: "https://opencode.ai/zen/go/v1/".into(), ..canonical.clone() };
    legacy.validate().unwrap();
    assert_eq!(legacy.endpoint().unwrap(), (Protocol::OpenAi, url.clone()));
    let rejected = Config { base_url: "https://opencode.ai/other".into(), ..canonical.clone() };
    assert!(rejected.validate().is_err(), "only documented Go bases are accepted on opencode.ai");
    let provider = Provider::new(canonical.clone()).unwrap();
    assert_eq!(provider.catalog_url().unwrap().as_str(), "https://opencode.ai/inference/go/v1/models");
    assert_eq!(canonical.opencode_go_usage_url().unwrap().as_str(), "https://opencode.ai/inference/go/v1/usage");
    // A custom Go-compatible proxy keeps its own base path.
    let custom = Config { base_url: "http://127.0.0.1:9/proxy".into(), ..canonical };
    assert_eq!(custom.endpoint().unwrap().1.as_str(), "http://127.0.0.1:9/proxy/openai/v1/chat/completions");
}

#[test]
fn native_catalog_bases_stay_on_the_configured_endpoint() {
    for (base, catalog, protocol, scheme, path) in [
        ("https://opencode.ai", "https://opencode.ai/custom/openai/v1", "responses", "https", "/custom/openai/v1/responses"),
        ("http://127.0.0.1:9/proxy", "http://127.0.0.1:9/custom/openai/v1", "chat-completions", "http", "/custom/openai/v1/chat/completions"),
        ("https://example.test:80/proxy", "http://example.test:80/custom/openai/v1", "chat-completions", "https", "/proxy/openai/v1/chat/completions"),
        ("https://example.test/proxy", "https://evil.example/openai/v1", "responses", "https", "/proxy/openai/v1/responses"),
        ("https://example.test:8443/proxy", "https://example.test/openai/v1", "responses", "https", "/proxy/openai/v1/responses"),
    ] {
        let provider = Provider::new_with_options(Config {
            base_url: base.into(),
            model: "gpt-6-luna".into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        }, crate::models::GenerationOptions {
            api_protocol: Some(protocol.into()),
            api_base_url: Some(catalog.into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(provider.endpoint.scheme(), scheme, "{base}");
        assert_eq!(provider.endpoint.path(), path, "{base}");
    }
}

#[test]
fn resolve_config_skips_native_provider_kinds() {
    assert!(super::skips_provider_resolution(ProviderKind::CliProxyApi));
    assert!(super::skips_provider_resolution(ProviderKind::OpenCodeGo));
    assert!(!super::skips_provider_resolution(ProviderKind::Auto));
}

#[tokio::test]
async fn resolve_config_returns_go_and_cliproxy_routes_unchanged() {
    for kind in [ProviderKind::CliProxyApi, ProviderKind::OpenCodeGo] {
        let config = Config {
            kind,
            base_url: "http://127.0.0.1:1/proxy".into(),
            model: "fixture-model".into(),
            api_key: "fixture-key".into(),
            ..Default::default()
        };
        let resolved = Provider::resolve_config(config.clone()).await.unwrap();
        assert_eq!(resolved.kind, kind);
        assert_eq!(resolved.base_url, config.base_url);
        assert_eq!(resolved.model, config.model);
        assert_eq!(resolved.api_key, config.api_key);
    }
}

#[tokio::test]
async fn opencode_go_requests_carry_bearer_session_and_mercury_identity() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let recorded = seen.clone();
    let router = Router::new().route("/openai/v1/chat/completions", post(move |headers: HeaderMap, Json(body): Json<Value>| {
        let recorded = recorded.clone();
        async move {
            recorded.lock().unwrap().push((
                headers["authorization"].to_str().unwrap().to_owned(),
                body["model"].as_str().unwrap_or_default().to_owned(),
            ));
            assert_eq!(headers["x-opencode-session"], "ses_fixture");
            assert_eq!(headers["x-title"], "Mercury");
            assert!(headers["user-agent"].to_str().unwrap().starts_with("Mercury/"));
            sse(OPENAI_TEXT)
        }
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new_with_options(Config {
        base_url: base,
        model: "opencode-go/kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions { session_id: "ses_fixture".into(), ..Default::default() }).unwrap();
    provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), [("Bearer go-fixture-key".to_owned(), "kimi-k3".to_owned())]);
    server.abort();
}

#[tokio::test]
async fn notes_opt_out_removes_memory_from_the_next_provider_request() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let router = Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            tx.send(body["tools"].clone()).unwrap();
            sse(OPENAI_TEXT)
        }
    }));
    let (base, server) = serve(router).await;
    let home = tempfile::tempdir().unwrap();
    let mut session = crate::Session::open(home.path()).unwrap();
    let (events, _receiver) = async_channel::unbounded();
    for enabled in [true, false, true] {
        crate::settings::ProfileSettings::update(
            home.path(), json!({"memory_provider":"notes", "memory_tool":enabled}).as_object().unwrap(),
        ).unwrap();
        session.turn(config(format!("{base}/v1")), "Hello".into(), events.clone(), crate::CancellationToken::new()).await.unwrap();
        let tools = rx.try_recv().unwrap();
        let advertised = tools.as_array().unwrap().iter().any(|tool| tool["function"]["name"] == "memory");
        assert_eq!(advertised, enabled);
    }
    server.abort();
}

#[tokio::test]
async fn opencode_go_session_header_is_stable_per_conversation() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded = seen.clone();
    let router = Router::new().route("/openai/v1/chat/completions", post(move |headers: HeaderMap| {
        let recorded = recorded.clone();
        async move {
            recorded.lock().unwrap().push(headers["x-opencode-session"].to_str().unwrap().to_owned());
            sse(OPENAI_TEXT)
        }
    }));
    let (base, server) = serve(router).await;
    let config = Config { base_url: base, model: "kimi-k3".into(), api_key: "go-fixture-key".into(), kind: ProviderKind::OpenCodeGo, ..Default::default() };
    let first = tempfile::tempdir().unwrap();
    let mut session = crate::Session::open(first.path()).unwrap();
    let (events, _receiver) = async_channel::unbounded();
    for prompt in ["first turn", "second turn"] {
        session.turn(config.clone(), prompt.into(), events.clone(), crate::CancellationToken::new()).await.unwrap();
    }
    let other = tempfile::tempdir().unwrap();
    let mut elsewhere = crate::Session::open(other.path()).unwrap();
    elsewhere.turn(config, "another conversation".into(), events, crate::CancellationToken::new()).await.unwrap();
    let ids = seen.lock().unwrap().clone();
    assert_eq!(ids.len(), 3);
    assert!(ids[0].starts_with("ses_"));
    assert_eq!(ids[0], ids[1], "one conversation keeps one session ID across turns");
    assert_ne!(ids[0], ids[2], "another conversation gets a different session ID");
    drop(session);
    drop(elsewhere);
    server.abort();
}

#[tokio::test]
async fn opencode_go_rate_limits_keep_the_retry_path() {
    let router = Router::new().route("/openai/v1/chat/completions", post(|| async {
        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "3")], "slow down")
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new(Config { base_url: base, model: "kimi-k3".into(), api_key: "go-retry-after-fixture-key".into(), kind: ProviderKind::OpenCodeGo, ..Default::default() }).unwrap();
    let error = provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap_err();
    assert!(can_fallback(&error), "ordinary 429s stay on the retry/fallback path");
    assert!(retry_until(&error).is_some());
    server.abort();
}

#[tokio::test]
async fn opencode_go_usage_authenticates_a_nonempty_key() {
    use axum::routing::get;
    let app = Router::new().route("/v1/usage", get(|| async {
        (StatusCode::BAD_REQUEST, [("www-authenticate", "Bearer error=\"invalid_token\"")], Json(json!({"error":{"message":"invalid token"}})))
    }));
    let (base, server) = serve(app).await;
    let provider = Provider::new(Config {
        base_url: base,
        model: "kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }).unwrap();
    let error = provider.opencode_go_usage().await.unwrap_err();
    assert_eq!(error.downcast_ref::<ProviderFailure>().unwrap().kind, FailureKind::Authentication);
    server.abort();
}

#[tokio::test]
async fn opencode_go_entitlement_failures_are_final_and_clear() {
    use std::sync::atomic::AtomicUsize;
    for (status, body, expected) in [
        (401, json!({"error":{"message":"Invalid API key"}}), "Invalid API key"),
        (403, json!({"error":{"type":"EntitlementError","message":"OpenCode Go subscription required."}}), "EntitlementError: OpenCode Go subscription required."),
        (400, json!({"error":{"message":"This model isn't included in OpenCode Go"}}), "isn't included in OpenCode Go"),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let router = Router::new().route("/openai/v1/chat/completions", post(move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                (StatusCode::from_u16(status).unwrap(), Json(body.clone()))
            }
        }));
        let (base, server) = serve(router).await;
        let provider = Provider::new(Config { base_url: base, model: "kimi-k3".into(), api_key: "go-fixture-key".into(), kind: ProviderKind::OpenCodeGo, ..Default::default() }).unwrap();
        let error = provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap_err();
        assert!(!can_fallback(&error), "entitlement errors stay on the selected provider");
        assert!(format!("{error:#}").contains(expected), "{error:#}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "entitlement errors are not retried");
        server.abort();
    }
}

#[test]
fn every_entitlement_phrase_and_the_400_guard_is_recognised() {
    for reason in [
        "EntitlementError from the workspace",
        "OpenCode Go subscription required",
        "This model isn't included in the plan",
        "This model is not included in the plan",
        "This model is not included in OpenCode Go",
    ] {
        let error = opencode_go_entitlement_error(StatusCode::BAD_REQUEST, Some(reason), None)
            .unwrap_or_else(|| panic!("{reason} must be an entitlement error"));
        assert!(error.downcast_ref::<ProviderFailure>().is_none(), "{reason}");
    }
    assert!(opencode_go_entitlement_error(StatusCode::BAD_REQUEST, Some("bad request"), None).is_none());
    assert!(opencode_go_entitlement_error(StatusCode::UNAUTHORIZED, Some("bad key"), None).is_some());
    assert!(opencode_go_entitlement_error(StatusCode::FORBIDDEN, None, None).is_some());
}

const RESPONSES_TEXT: &str = concat!(
    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hi\"}]}]}}\n\n",
);

#[tokio::test]
async fn opencode_go_routes_each_native_protocol_from_catalog_metadata() {
    let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, HeaderMap, Value)>::new()));
    let record = |requests: &Arc<std::sync::Mutex<Vec<(String, HeaderMap, Value)>>>,
                  path: &'static str,
                  headers: HeaderMap,
                  body: Value| {
        requests.lock().unwrap().push((path.to_owned(), headers, body));
    };
    let chat_seen = requests.clone();
    let responses_seen = requests.clone();
    let messages_seen = requests.clone();
    let app = Router::new()
        .route("/openai/v1/chat/completions", post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = chat_seen.clone();
            async move { record(&seen, "/openai/v1/chat/completions", headers, body); sse(OPENAI_TEXT) }
        }))
        .route("/openai/v1/responses", post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = responses_seen.clone();
            async move { record(&seen, "/openai/v1/responses", headers, body); sse(RESPONSES_TEXT) }
        }))
        .route("/anthropic/v1/messages", post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = messages_seen.clone();
            async move { record(&seen, "/anthropic/v1/messages", headers, body); sse(ANTHROPIC_TEXT) }
        }));
    let (base, server) = serve(app).await;
    for (protocol, model, api_base) in [
        ("chat-completions", "deepseek-v4-pro", format!("{base}/openai/v1")),
        ("responses", "gpt-6-luna", format!("{base}/openai/v1")),
        ("messages", "claude-haiku-5-5", format!("{base}/anthropic/v1")),
    ] {
        let provider = Provider::new_with_options(Config {
            base_url: base.clone(),
            model: model.into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        }, crate::models::GenerationOptions {
            api_protocol: Some(protocol.into()),
            api_base_url: Some(api_base),
            session_id: "ses_native".into(),
            ..Default::default()
        }).unwrap();
        let mut text = String::new();
        provider.stream_with_tools(user_messages(), &[], |delta| { text.push_str(delta); Ok(()) }).await.unwrap();
        assert!(!text.is_empty(), "{protocol}");
        if protocol == "responses" {
            assert!(provider.aliases_reserved_tools());
        }
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for (path, headers, body) in requests.iter() {
        assert_eq!(headers["authorization"], "Bearer go-fixture-key");
        assert_eq!(headers["x-opencode-session"], "ses_native");
        assert!(headers["user-agent"].to_str().unwrap().starts_with("Mercury/"));
        assert!(body["model"].is_string());
        if path == "/anthropic/v1/messages" {
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            assert!(body["max_tokens"].as_u64().is_some_and(|tokens| tokens > 0));
        }
        if path == "/openai/v1/responses" {
            assert_eq!(body["store"], false);
            assert!(body["input"].is_array());
        }
    }
    let by_path = |path: &str| requests.iter().find(|(seen, _, _)| seen == path).unwrap();
    assert_eq!(by_path("/openai/v1/chat/completions").2["model"], "deepseek-v4-pro");
    assert_eq!(by_path("/openai/v1/responses").2["model"], "gpt-6-luna");
    assert_eq!(by_path("/anthropic/v1/messages").2["model"], "claude-haiku-5-5");
    server.abort();
}

#[tokio::test]
async fn opencode_go_clamps_explicit_output_to_the_catalog_limit() {
    use axum::routing::get;
    let seen = Arc::new(std::sync::Mutex::new(None::<Value>));
    let captured = seen.clone();
    let app = Router::new()
        .route("/v1/models", get(|| async {
            Json(json!({"data":[{"id":"kimi-k3","limit":{"output":128}}]}))
        }))
        .route("/openai/v1/chat/completions", post(move |Json(body): Json<Value>| {
            *captured.lock().unwrap() = Some(body);
            async move { sse(OPENAI_TEXT) }
        }));
    let (base, server) = serve(app).await;
    let provider = Provider::new_with_options(Config {
        base_url: base,
        model: "kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions {
        max_output_tokens: Some(4_096),
        ..Default::default()
    }).unwrap().with_model_route().await.unwrap();
    let mut text = String::new();
    provider.stream_with_tools(user_messages(), &[], |delta| { text.push_str(delta); Ok(()) }).await.unwrap();
    assert!(!text.is_empty());
    assert_eq!(seen.lock().unwrap().as_ref().unwrap()["max_tokens"], 128);
    server.abort();
}

#[tokio::test]
async fn opencode_go_ignores_a_zero_catalog_output_limit() {
    use axum::routing::get;
    let seen = Arc::new(std::sync::Mutex::new(None::<Value>));
    let captured = seen.clone();
    let app = Router::new()
        .route("/v1/models", get(|| async {
            Json(json!({"data":[{"id":"kimi-k3","limit":{"output":0}}]}))
        }))
        .route("/openai/v1/chat/completions", post(move |Json(body): Json<Value>| {
            *captured.lock().unwrap() = Some(body);
            async move { sse(OPENAI_TEXT) }
        }));
    let (base, server) = serve(app).await;
    let provider = Provider::new_with_options(Config {
        base_url: base,
        model: "kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions {
        max_output_tokens: Some(4_096),
        ..Default::default()
    }).unwrap().with_model_route().await.unwrap();
    provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
    assert_eq!(seen.lock().unwrap().as_ref().unwrap()["max_tokens"], 4_096);
    server.abort();
}

#[test]
fn reserved_tool_aliases_apply_only_to_opencode_go_responses() {
    let provider = |kind: ProviderKind, protocol: &str| Provider::new_with_options(Config {
        base_url: "http://127.0.0.1:9/proxy".into(),
        model: "kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind,
        ..Default::default()
    }, crate::models::GenerationOptions {
        api_protocol: Some(protocol.into()),
        ..Default::default()
    }).unwrap();
    assert!(provider(ProviderKind::OpenCodeGo, "responses").aliases_reserved_tools());
    assert!(!provider(ProviderKind::OpenCodeGo, "chat-completions").aliases_reserved_tools());
    assert!(!provider(ProviderKind::OpenCodeGo, "messages").aliases_reserved_tools());
    assert!(!provider(ProviderKind::Auto, "responses").aliases_reserved_tools());
}

#[test]
fn opencode_go_unknown_protocols_fall_back_to_chat_completions() {
    for (protocol, api_base) in [
        (None, None),
        (Some("interactions"), Some("https://opencode.ai/inference/go/google/v1beta")),
        (Some("generate-content"), Some("https://opencode.ai/inference/go/google/v1beta")),
        (Some("future-protocol"), None),
    ] {
        let provider = Provider::new_with_options(Config {
            base_url: OPENCODE_GO.into(),
            model: "gemini-4-argon".into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        }, crate::models::GenerationOptions {
            api_protocol: protocol.map(str::to_owned),
            api_base_url: api_base.map(str::to_owned),
            ..Default::default()
        }).unwrap();
        assert_eq!(provider.protocol, Protocol::OpenAi);
        assert_eq!(provider.endpoint.path(), "/inference/go/openai/v1/chat/completions");
    }
    // `GenerationOptions::validate` still rejects a malformed persisted value.
    let invalid = crate::models::GenerationOptions {
        api_protocol: Some(String::new()),
        ..Default::default()
    };
    assert!(invalid.validate().is_err());

    // A catalog base URL from another host never redirects the configured endpoint.
    let guarded = Provider::new_with_options(Config {
        base_url: "http://127.0.0.1:9".into(),
        model: "gpt-6-luna".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions {
        api_protocol: Some("responses".into()),
        api_base_url: Some("https://evil.example/openai/v1".into()),
        ..Default::default()
    }).unwrap();
    assert_eq!(guarded.endpoint.host_str(), Some("127.0.0.1"));
    assert_eq!(guarded.endpoint.path(), "/openai/v1/responses");
}

#[tokio::test]
async fn opencode_go_reasoning_uses_family_rules_and_the_catalog_field() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen = bodies.clone();
    let messages_seen = bodies.clone();
    let app = Router::new()
        .route("/openai/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            async move { seen.lock().unwrap().push(body); sse(OPENAI_TEXT) }
        }))
        .route("/anthropic/v1/messages", post(move |Json(body): Json<Value>| {
            let seen = messages_seen.clone();
            async move { seen.lock().unwrap().push(body); sse(ANTHROPIC_TEXT) }
        }));
    let (base, server) = serve(app).await;
    let run = |model: &str, protocol: &str, effort: &str, field: Option<&str>, efforts: &[&str]| {
        let provider = Provider::new_with_options(Config {
            base_url: base.clone(),
            model: model.into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        }, crate::models::GenerationOptions {
            api_protocol: Some(protocol.into()),
            reasoning_effort: Some(effort.into()),
            reasoning_field: field.map(str::to_owned),
            reasoning_efforts: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
            ..Default::default()
        }).unwrap();
        async move {
            provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
        }
    };
    run("kimi-k3", "chat-completions", "high", Some("reasoning_content"), &["low", "high", "max"]).await;
    run("deepseek-v4-pro", "chat-completions", "none", Some("reasoning_content"), &["high", "max"]).await;
    run("glm-5.4", "chat-completions", "xhigh", Some("reasoning_content"), &["low", "high", "max"]).await;
    run("claude-haiku-5-5", "messages", "medium", None, &["low", "medium", "high"]).await;
    run("kimi-k3", "chat-completions", "low", Some("reasoning_content"), &["max"]).await;
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies[0]["reasoning_effort"], "high");
    assert!(bodies[0].get("thinking").is_none(), "Kimi accepts effort or toggle, not both");
    assert_eq!(bodies[1]["thinking"], json!({"type":"disabled"}));
    assert!(bodies[1].get("reasoning_effort").is_none());
    assert_eq!(bodies[2]["reasoning_effort"], "high", "unsupported GLM effort clamps to the catalog");
    assert_eq!(bodies[3]["thinking"]["type"], "enabled");
    assert!(bodies[3]["thinking"]["budget_tokens"].as_u64().unwrap() >= 1024);
    assert!(!bodies[3].get("temperature").is_some());
    assert_eq!(bodies[4]["thinking"], json!({"type":"enabled"}));
    assert!(bodies[4].get("reasoning_effort").is_none());
    server.abort();
}

#[test]
fn opencode_go_reasoning_field_is_configurable() {
    let mut stream = OpenAiStream { reasoning_field: "reasoning_text".into(), ..OpenAiStream::default() };
    stream.accept(r#"{"choices":[{"index":0,"delta":{"reasoning_text":"private"},"finish_reason":null}]}"#, &mut |_| Ok(())).unwrap();
    stream.accept(r#"{"choices":[{"index":0,"delta":{"content":"Answer"},"finish_reason":"stop"}]}"#, &mut |_| Ok(())).unwrap();
    assert_eq!(stream.reasoning_content.as_deref(), Some("private"));
    assert!(stream.finish().unwrap().is_empty());
    let mut default = OpenAiStream::default();
    default.accept(r#"{"choices":[{"index":0,"delta":{"reasoning_content":"standard"},"finish_reason":null}]}"#, &mut |_| Ok(())).unwrap();
    assert_eq!(default.reasoning_content.as_deref(), Some("standard"));
}

#[test]
fn anthropic_reasoning_uses_the_documented_budgets() {
    for (effort, expected) in [
        ("minimal", 1_024),
        ("low", 1_024),
        ("medium", 4_096),
        ("high", 10_240),
        ("xhigh", 24_576),
    ] {
        let mut body = json!({"max_tokens": 100_000, "temperature": 0.5});
        apply_opencode_go_anthropic_reasoning(&mut body, effort, &[]);
        assert_eq!(body["thinking"]["budget_tokens"], expected, "{effort}");
        assert!(body.get("temperature").is_none(), "{effort}");
    }
}

#[tokio::test]
async fn the_configured_reasoning_field_is_read_from_the_wire() {
    let router = Router::new().route("/v1/chat/completions", post(|| async {
        sse(concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_text\":\"private\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ))
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new_with_options(config(format!("{base}/v1")), crate::models::GenerationOptions {
        reasoning_field: Some("reasoning_text".into()),
        ..Default::default()
    }).unwrap();
    let output = provider.stream_with_evidence(user_messages(), &[], |_| Ok(())).await.unwrap();
    assert_eq!(output.continuation.unwrap().reasoning_content, "private");
    server.abort();
}

#[tokio::test]
async fn the_responses_stream_restores_aliased_tool_names() {
    let router = Router::new().route("/openai/v1/responses", post(|| async {
        sse(concat!(
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"mercury_search_files\",\"arguments\":\"{}\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"mercury_search_files\",\"arguments\":\"{}\"}]}}\n\n",
        ))
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new_with_options(Config {
        base_url: base.clone(),
        model: "gpt-6-luna".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions {
        api_protocol: Some("responses".into()),
        api_base_url: Some(format!("{base}/openai/v1")),
        ..Default::default()
    }).unwrap();
    let output = provider.stream_with_evidence(user_messages(), &[], |_| Ok(())).await.unwrap();
    assert_eq!(output.calls[0].name, "search_files");
    server.abort();
}

#[test]
fn opencode_reserved_response_tools_are_aliased_and_restored() {
    let messages = vec![
        json!({"role":"user","content":"Find it"}),
        json!({"role":"assistant","content":"","tool_calls":[{"id":"call-1","type":"function",
            "function":{"name":"search_files","arguments":"{}"}}]}),
        json!({"role":"tool","tool_call_id":"call-1","content":"ok"}),
    ];
    let tools = vec![
        json!({"type":"function","function":{"name":"web_search","description":"Search","parameters":{"type":"object"}}}),
        json!({"type":"function","function":{"name":"search_files","description":"Files","parameters":{"type":"object"}}}),
        json!({"type":"function","function":{"name":"read_file","description":"Read","parameters":{"type":"object"}}}),
    ];
    let body = responses_body_aliased("grok-4.7", messages.clone(), &tools, true);
    let names: Vec<_> = body["tools"].as_array().unwrap().iter().filter_map(|tool| tool["name"].as_str()).collect();
    assert_eq!(names, ["mercury_web_search", "mercury_search_files", "read_file"]);
    let call = body["input"].as_array().unwrap().iter().find(|item| item["type"] == "function_call").unwrap();
    assert_eq!(call["name"], "mercury_search_files");
    let plain = responses_body_aliased("grok-4.7", messages, &tools, false);
    assert_eq!(plain["tools"][0]["name"], "web_search");

    let mut stream = ResponsesStream { aliases: true, ..ResponsesStream::default() };
    let call = json!({"type":"function_call","call_id":"call-1","name":"mercury_search_files","arguments":"{}"});
    for event in [
        json!({"type":"response.output_item.done","item":call}),
        json!({"type":"response.completed","response":{"output":[call]}}),
    ] {
        stream.accept(&event.to_string(), &mut |_| Ok(())).unwrap();
    }
    let calls = stream.finish().unwrap();
    assert_eq!(calls[0].name, "search_files");
}

#[tokio::test]
async fn opencode_go_window_limits_are_distinct_quota_errors() {
    for (body, quota) in [
        (json!({"error":{"type":"usage_limit_reached","message":"Go usage limit reached for the rolling window"}}), true),
        (json!({"error":{"message":"Too many requests per minute for this model"}}), false),
    ] {
        let router = Router::new().route("/openai/v1/chat/completions", post(move || {
            let body = body.clone();
            async move { (StatusCode::TOO_MANY_REQUESTS, Json(body)) }
        }));
        let (base, server) = serve(router).await;
        let provider = Provider::new(Config { base_url: base, model: "glm-5.4".into(), api_key: "go-fixture-key".into(), kind: ProviderKind::OpenCodeGo, ..Default::default() }).unwrap();
        let error = provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap_err();
        assert!(can_fallback(&error));
        let message = format!("{error:#}");
        if quota {
            assert!(message.contains("OpenCode Go usage limit reached"), "{message}");
        } else {
            assert!(!message.contains("OpenCode Go usage limit reached"), "{message}");
            assert!(message.contains("HTTP 429"), "{message}");
        }
        server.abort();
    }
}

#[tokio::test]
async fn opencode_go_messages_route_streams_tool_calls_with_bearer_auth() {
    let captured = Arc::new(std::sync::Mutex::new(None::<(HeaderMap, Value)>));
    let seen = captured.clone();
    let router = Router::new().route("/anthropic/v1/messages", post(move |headers: HeaderMap, Json(body): Json<Value>| {
        let seen = seen.clone();
        async move { *seen.lock().unwrap() = Some((headers, body)); sse(ANTHROPIC_TOOLS) }
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new_with_options(Config {
        base_url: base,
        model: "claude-haiku-5-5".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions {
        api_protocol: Some("messages".into()),
        ..Default::default()
    }).unwrap();
    let calls = provider.stream_with_tools(user_messages(), &crate::tools::tool_specs(), |_| Ok(())).await.unwrap();
    assert!(!calls.is_empty());
    let (headers, body) = captured.lock().unwrap().clone().unwrap();
    assert_eq!(headers["authorization"], "Bearer go-fixture-key");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert_eq!(body["model"], "claude-haiku-5-5");
    assert!(body["max_tokens"].as_u64().is_some_and(|tokens| tokens > 0));
    assert!(body["tools"].as_array().is_some_and(|tools| !tools.is_empty()));
    server.abort();
}

#[tokio::test]
async fn opencode_go_responses_sends_catalog_effort() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen = bodies.clone();
    let router = Router::new().route("/openai/v1/responses", post(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move { seen.lock().unwrap().push(body); sse(RESPONSES_TEXT) }
    }));
    let (base, server) = serve(router).await;
    for effort in ["max", "none"] {
        let provider = Provider::new_with_options(Config {
            base_url: base.clone(),
            model: "gpt-6-luna".into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        }, crate::models::GenerationOptions {
            api_protocol: Some("responses".into()),
            reasoning_effort: Some(effort.into()),
            reasoning_efforts: ["none", "low", "medium", "high", "xhigh", "max"].iter().map(|effort| (*effort).to_owned()).collect(),
            ..Default::default()
        }).unwrap();
        provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
    }
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies[0]["reasoning"]["effort"], "max");
    assert_eq!(bodies[1]["reasoning"]["effort"], "none");
    server.abort();
}

mod commandcode_tests {
    use super::*;
    use axum::routing::get;

    fn cc_config(base_url: impl Into<String>) -> Config {
        Config {
            base_url: base_url.into(),
            model: "claude-sonnet-5-5".into(),
            api_key: "cc-fixture-key".into(),
            kind: ProviderKind::CommandCode,
            commandcode_env_zdr: None,
            cliproxyapi: None,
        }
    }

    #[test]
    fn commandcode_unsupported_model_needs_both_commandcode_and_a_400_rejection() {
        let provider = |kind: ProviderKind| Provider::new_with_options(
            Config { kind, ..cc_config("https://api.commandcode.ai/provider/v1") },
            crate::models::GenerationOptions::default(),
        ).unwrap();
        let failure = |status: Option<StatusCode>, kind: FailureKind| -> anyhow::Error {
            ProviderFailure {
                message: "fixture".into(),
                kind,
                status,
                retry_until: None,
                cooldown_route: None,
                plan_limit: None,
                committed: false,
                usage: None,
            }.into()
        };
        let cc = provider(ProviderKind::CommandCode);
        assert!(cc.unsupported_model(&failure(Some(StatusCode::BAD_REQUEST), FailureKind::Rejection)));
        assert!(!cc.unsupported_model(&failure(Some(StatusCode::BAD_REQUEST), FailureKind::Transient)));
        assert!(!cc.unsupported_model(&failure(Some(StatusCode::FORBIDDEN), FailureKind::Rejection)));
        assert!(!cc.unsupported_model(&failure(None, FailureKind::Rejection)));
        assert!(!cc.unsupported_model(&anyhow!("plain error")));
        let opencode = provider(ProviderKind::OpenCodeGo);
        assert!(!opencode.unsupported_model(&failure(Some(StatusCode::BAD_REQUEST), FailureKind::Rejection)),
            "only Command Code re-resolves its route");
    }

    #[test]
    fn commandcode_keeps_response_reasoning_only_for_responses_on_supported_kinds() {
        let kind = |kind: ProviderKind| {
            let mut provider = Provider::new_with_options(
                Config { kind, ..cc_config("https://api.commandcode.ai/provider/v1") },
                crate::models::GenerationOptions::default(),
            ).unwrap();
            provider.protocol = Protocol::Responses;
            provider.keeps_response_reasoning()
        };
        assert!(kind(ProviderKind::CommandCode));
        assert!(kind(ProviderKind::CliProxyApi));
        assert!(!kind(ProviderKind::OpenCodeGo));
        assert!(!kind(ProviderKind::Auto));

        let mut provider = Provider::new_with_options(cc_config("https://api.commandcode.ai/provider/v1"), crate::models::GenerationOptions::default()).unwrap();
        for (protocol, expected) in [
            (Protocol::OpenAi, false),
            (Protocol::Anthropic, false),
            (Protocol::Responses, true),
        ] {
            provider.protocol = protocol;
            assert_eq!(provider.keeps_response_reasoning(), expected, "{protocol:?}");
        }
        // Only OpenAi and response-reasoning routes carry a continuation.
        provider.protocol = Protocol::Anthropic;
        assert_eq!(provider.continuation_route(), None);
        provider.protocol = Protocol::OpenAi;
        assert!(provider.continuation_route().is_some());
        provider.protocol = Protocol::Responses;
        assert!(provider.continuation_route().is_some());
    }

    #[test]
    fn commandcode_official_key_env_covers_both_provider_paths() {
        for base in [
            "https://api.commandcode.ai/provider",
            "https://api.commandcode.ai/provider/",
            "https://api.commandcode.ai/provider/v1",
            "https://api.commandcode.ai/provider/v1/",
        ] {
            assert_eq!(official_key_env(base), Some("COMMAND_CODE_API_KEY"), "{base}");
        }
        assert_eq!(official_key_env("https://api.commandcode.ai/provider/v2"), None);
    }

    #[test]
    fn commandcode_kind_serializes_and_reports_its_names() {
        assert_eq!(ProviderKind::CommandCode.as_str(), "commandcode");
        assert!(ProviderKind::CommandCode.is_commandcode());
        assert!(ProviderKind::CommandCode.uses_catalog_route());
        assert!(!ProviderKind::OpenCodeGo.is_commandcode());
        let json = serde_json::to_string(&ProviderKind::CommandCode).unwrap();
        assert_eq!(json, "\"commandcode\"");
        assert_eq!(serde_json::from_str::<ProviderKind>("\"commandcode\"").unwrap(), ProviderKind::CommandCode);
    }

    #[test]
    fn commandcode_urls_use_the_documented_provider_prefix() {
        for (base, expected) in [
            ("https://api.commandcode.ai", "https://api.commandcode.ai/provider/v1"),
            ("https://api.commandcode.ai/", "https://api.commandcode.ai/provider/v1"),
            ("https://api.commandcode.ai/provider/v1/", "https://api.commandcode.ai/provider/v1"),
        ] {
            let config = cc_config(base);
            assert_eq!(config.commandcode_base().unwrap().as_str(), expected);
            assert_eq!(config.commandcode_catalog_url().unwrap().as_str(), format!("{expected}/models"));
        }
        let config = cc_config("https://api.commandcode.ai/provider/v1");
        for protocol in [None, Some("chat-completions")] {
            let (wire, url) = config.commandcode_native_endpoint(protocol).unwrap();
            assert_eq!(wire, Protocol::OpenAi);
            assert_eq!(url.as_str(), "https://api.commandcode.ai/provider/v1/chat/completions");
        }
        let (wire, url) = config.commandcode_native_endpoint(Some("responses")).unwrap();
        assert_eq!(wire, Protocol::Responses);
        assert_eq!(url.as_str(), "https://api.commandcode.ai/provider/v1/responses");
        let (wire, url) = config.commandcode_native_endpoint(Some("messages")).unwrap();
        assert_eq!(wire, Protocol::Anthropic);
        assert_eq!(url.as_str(), "https://api.commandcode.ai/provider/v1/messages");
        // A compatible proxy keeps its own path.
        assert_eq!(
            cc_config("https://proxy.example/cc").commandcode_base().unwrap().path(),
            "/cc"
        );
    }

    #[test]
    fn commandcode_sends_bearer_on_every_route_with_anthropic_version() {
        for (protocol, path) in [
            (Protocol::OpenAi, "/provider/v1/chat/completions"),
            (Protocol::Responses, "/provider/v1/responses"),
            (Protocol::Anthropic, "/provider/v1/messages"),
        ] {
            let provider = Provider::new_with_options(cc_config(COMMANDCODE), crate::models::GenerationOptions {
                api_protocol: Some(match protocol {
                    Protocol::OpenAi => "chat-completions",
                    Protocol::Responses => "responses",
                    Protocol::Anthropic => "messages",
                }.into()),
                ..Default::default()
            }).unwrap();
            assert_eq!(provider.endpoint.path(), path);
            let request = provider.post(provider.endpoint(), &json!({"model":"claude-sonnet-5-5"}), "application/json", "cc-fixture-key");
            let built = request.build().unwrap();
            assert_eq!(built.headers()["authorization"], "Bearer cc-fixture-key", "{protocol:?}");
            assert!(built.headers().get("x-api-key").is_none(), "{protocol:?}");
            if protocol == Protocol::Anthropic {
                assert_eq!(built.headers()["anthropic-version"], "2023-06-01");
            }
        }
    }

    #[test]
    fn commandcode_route_preference_prefers_responses_for_gpt_and_messages_for_claude() {
        let api = |id: &str, endpoints: &[&str]| {
            crate::models::Model { id: id.into(), supported_endpoints: endpoints.iter().map(|e| (*e).to_owned()).collect(), ..Default::default() }
        };
        assert_eq!(api("m", &["/chat/completions"]).derived_api(), Some("chat-completions"));
        assert_eq!(api("m", &["/responses"]).derived_api(), Some("responses"));
        assert_eq!(api("m", &["/messages"]).derived_api(), Some("messages"));
        assert_eq!(api("gpt-6-luna", &["/chat/completions", "/responses"]).derived_api(), Some("responses"));
        assert_eq!(api("deepseek/x", &["/chat/completions", "/responses"]).derived_api(), Some("chat-completions"));
        assert_eq!(api("claude-sonnet-5-5", &["/chat/completions", "/messages"]).derived_api(), Some("messages"));
        assert_eq!(api("deepseek/x", &["/chat/completions", "/messages"]).derived_api(), Some("chat-completions"));
        assert_eq!(api("m", &[]).derived_api(), None);
    }

    #[test]
    fn commandcode_reasoning_translates_none_to_off_and_omits_unknown_disable() {
        let chat = |effort: &str, efforts: &[&str]| {
            let mut body = json!({"model":"m"});
            apply_commandcode_chat_reasoning(&mut body, effort, &efforts.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>());
            body
        };
        assert_eq!(chat("none", &[] as &[&str]).get("reasoning_effort"), None);
        assert_eq!(chat("none", &["off", "low"]).get("reasoning_effort").unwrap(), "off");
        assert_eq!(chat("high", &[]).get("reasoning_effort").unwrap(), "high");
        assert_eq!(chat("ultra", &[]).get("reasoning_effort").unwrap(), "max");
        // Clamp down to the nearest advertised level.
        assert_eq!(chat("high", &["low", "medium"]).get("reasoning_effort").unwrap(), "medium");

        let mut responses = json!({});
        apply_generation_options_for_test(&mut responses, Protocol::Responses, "none", &[]);
        // Responses sets reasoning.effort; never "none".
        assert_eq!(responses["reasoning"]["effort"], "off");

        let mut anthropic = json!({"max_tokens": 100_000});
        apply_commandcode_anthropic_reasoning(&mut anthropic, "high", &[]);
        assert_eq!(anthropic["thinking"]["budget_tokens"], 10_240);
        let mut anthropic = json!({"max_tokens": 100_000});
        apply_commandcode_anthropic_reasoning(&mut anthropic, "none", &["off".into(), "low".into()]);
        assert_eq!(anthropic["thinking"]["type"], "disabled");
        let mut anthropic = json!({"max_tokens": 100_000});
        apply_commandcode_anthropic_reasoning(&mut anthropic, "none", &[]);
        assert!(anthropic.get("thinking").is_none(), "unknown capability omits the disable value");
    }

    #[test]
    fn commandcode_anthropic_budgets_scale_with_each_effort_arm() {
        let budget = |effort: &str| {
            let mut body = json!({"max_tokens": 100_000, "temperature": 0.5});
            apply_commandcode_anthropic_reasoning(&mut body, effort, &[]);
            (body["thinking"]["type"].clone(), body["thinking"]["budget_tokens"].clone(), body.get("temperature").cloned())
        };
        assert_eq!(budget("minimal"), (json!("enabled"), json!(1_024), None));
        assert_eq!(budget("low"), (json!("enabled"), json!(1_024), None));
        assert_eq!(budget("medium"), (json!("enabled"), json!(4_096), None));
        assert_eq!(budget("high"), (json!("enabled"), json!(10_240), None));
        assert_eq!(budget("max"), (json!("enabled"), json!(24_576), None));
        assert_eq!(budget("ultra"), (json!("enabled"), json!(24_576), None), "unknown efforts fall to the largest budget");
        // The budget never exceeds the response limit.
        let mut body = json!({"max_tokens": 2_000});
        apply_commandcode_anthropic_reasoning(&mut body, "high", &[]);
        assert_eq!(body["thinking"]["budget_tokens"], json!(1_999));
        // Below the minimum the thinking block is omitted entirely.
        let mut body = json!({"max_tokens": 1_000});
        apply_commandcode_anthropic_reasoning(&mut body, "low", &[]);
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn commandcode_effort_clamps_down_and_never_invents_a_value() {
        let efforts = |list: &[&str]| list.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>();
        assert_eq!(commandcode_effort("none"), "off");
        assert_eq!(commandcode_effort("ultra"), "max");
        assert_eq!(commandcode_effort("medium"), "medium");
        assert_eq!(commandcode_clamp_effort("ultra", &efforts(&["low", "medium"])), "medium");
        assert_eq!(commandcode_clamp_effort("low", &efforts(&["low", "medium"])), "low");
        assert_eq!(commandcode_clamp_effort("high", &efforts(&[])), "high", "an empty list keeps the request");
        assert_eq!(commandcode_clamp_effort("max", &efforts(&["off", "low"])), "low");
        assert_eq!(commandcode_clamp_effort("minimal", &efforts(&["high"])), "high", "falls back to the first advertised level");
        assert_eq!(commandcode_clamp_effort("nonsense", &efforts(&["low", "high"])), "low", "unknown ranks clamp as if medium");

        let mut body = json!({"model":"m"});
        apply_commandcode_chat_reasoning(&mut body, "medium", &efforts(&["low", "medium", "high"]));
        assert_eq!(body["reasoning_effort"], "medium");
        let mut body = json!({"model":"m"});
        apply_commandcode_chat_reasoning(&mut body, "high", &efforts(&["low"]));
        assert_eq!(body["reasoning_effort"], "low", "chat clamps down too");
    }

    #[test]
    fn commandcode_overflow_needs_either_a_413_or_a_known_too_large_code() {
        for (status, body) in [
            (Some(StatusCode::PAYLOAD_TOO_LARGE), json!({})),
            (Some(StatusCode::PAYLOAD_TOO_LARGE), json!({"error":{"code":"request_too_large"}})),
            (Some(StatusCode::BAD_REQUEST), json!({"error":{"code":"request_too_large"}})),
            (Some(StatusCode::BAD_REQUEST), json!({"error":{"code":"payload_too_large"}})),
            (Some(StatusCode::BAD_REQUEST), json!({"error":{"code":"content_too_large"}})),
        ] {
            assert_eq!(classify_failure(status, &body, "", true), FailureKind::BodyTooLarge, "{status:?} {body}");
        }
        // A 413 with no recognized code still overflows; a 400 with an unrelated code does not.
        assert_eq!(classify_failure(Some(StatusCode::BAD_REQUEST), &json!({"error":{"code":"invalid_request_error"}}), "", true), FailureKind::Rejection);
        assert_eq!(classify_failure(Some(StatusCode::BAD_REQUEST), &json!({}), "", true), FailureKind::Rejection);
    }

    fn apply_generation_options_for_test(body: &mut Value, protocol: Protocol, effort: &str, efforts: &[&str]) {
        match protocol {
            Protocol::Responses => {
                let effort = commandcode_effort(effort);
                let mut reasoning = json!({"effort": effort});
                if effort != "off" { reasoning["summary"] = json!("auto"); }
                body["reasoning"] = reasoning;
            }
            Protocol::Anthropic => apply_commandcode_anthropic_reasoning(body, effort, &efforts.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>()),
            Protocol::OpenAi => apply_commandcode_chat_reasoning(body, effort, &efforts.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>()),
        }
    }

    #[tokio::test]
    async fn commandcode_errors_classify_by_status_and_code() {
        for (status, body, expected) in [
            (StatusCode::UNAUTHORIZED, json!({"error":{"message":"bad","type":"authentication_error","code":"UNAUTHORIZED"}}), FailureKind::Authentication),
            (StatusCode::FORBIDDEN, json!({"success":false,"error":{"code":"upgrade_required","status":403,"message":"Go plan needs credits"}}), FailureKind::Quota),
            (StatusCode::FORBIDDEN, json!({"success":false,"error":{"code":"model_region_unavailable","message":"region"}}), FailureKind::Rejection),
            (StatusCode::FORBIDDEN, json!({"error":{"code":"content_policy_refused"}}), FailureKind::Rejection),
            (StatusCode::BAD_REQUEST, json!({"error":{"code":"unsupported_model","message":"wrong endpoint"}}), FailureKind::Rejection),
            (StatusCode::PAYLOAD_TOO_LARGE, json!({"error":{"code":"request_too_large"}}), FailureKind::BodyTooLarge),
            (StatusCode::UNPROCESSABLE_ENTITY, json!({"error":{"code":"cmd_zdr_no_providers","message":"no zdr"}}), FailureKind::Rejection),
            (StatusCode::TOO_MANY_REQUESTS, json!({"error":{"type":"rate_limit_error"}}), FailureKind::RateLimit),
            (StatusCode::BAD_GATEWAY, json!({"error":{"code":"model_temporarily_unavailable"}}), FailureKind::Transient),
            (StatusCode::SERVICE_UNAVAILABLE, json!({"error":{"type":"overloaded_error"}}), FailureKind::Transient),
        ] {
            let kind = classify_failure(Some(status), &body, body.pointer("/error/message").and_then(Value::as_str).unwrap_or_default(), true);
            assert_eq!(kind, expected, "{status} {body}");
        }
        // The actionable messages are surfaced verbatim by `commandcode_error`.
        let quota = commandcode_error(StatusCode::FORBIDDEN, None, Some(&json!({"error":{"code":"upgrade_required"}}))).unwrap();
        assert!(quota.to_string().contains("commandcode.ai/studio"));
        let zdr = commandcode_error(StatusCode::UNPROCESSABLE_ENTITY, Some("no zdr for this model"), Some(&json!({"error":{"code":"cmd_zdr_no_providers"}}))).unwrap();
        assert!(zdr.to_string().contains("no ZDR-capable upstream"));
        assert!(zdr.to_string().contains("commandcode.ai/docs/resources/zdr"));
    }

    #[tokio::test]
    async fn commandcode_200_with_finish_error_is_transient() {
        let router = Router::new().route("/provider/v1/chat/completions", post(|| async {
            sse(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"error\"}]}\n\n",
                "data: [DONE]\n\n",
            ))
        }));
        let (base, server) = serve(router).await;
        let provider = Provider::new_with_options(cc_config(format!("{base}/provider/v1")), crate::models::GenerationOptions::default()).unwrap();
        let mut shown = String::new();
        let error = provider.stream_with_tools(user_messages(), &[], |delta| { shown.push_str(delta); Ok(()) }).await.unwrap_err();
        // A 200 with finish_reason "error" is transient (retryable), never permanent. Partial
        // text was already emitted, so it is committed and cannot be replayed to a fallback.
        let failure = error.downcast_ref::<ProviderFailure>().expect("classified provider failure");
        assert_eq!(failure.kind, FailureKind::Transient);
        assert!(!can_fallback(&error), "already-streamed text is not replayed to a fallback");
        assert!(format!("{error:#}").contains("failed mid-response"));
        assert_eq!(shown, "partial", "partial text is preserved");
        server.abort();
    }

    #[tokio::test]
    async fn commandcode_catalog_reads_supported_endpoints_and_derives_routes() {
        let router = Router::new().route("/provider/v1/models", get(|| async {
            Json(json!({"object":"list","data":[
                {"id":"claude-sonnet-5-5","object":"model","created":1796506526,"owned_by":"command-code","name":"Claude Sonnet 5.5","context_length":1000000,"supported_endpoints":["/messages"]},
                {"id":"gpt-6-luna","object":"model","owned_by":"command-code","name":"GPT 6 Luna","context_length":400000,"supported_endpoints":["/chat/completions","/responses"]},
                {"id":"deepseek/deepseek-v4-flash","name":"DeepSeek V4 Flash","supported_endpoints":["/chat/completions"]},
                {"id":"free-model:free","name":"Free","supported_endpoints":["/chat/completions"]}
            ]}))
        }));
        let (base, server) = serve(router).await;
        let models = crate::models::discover(cc_config(format!("{base}/provider/v1"))).await.unwrap();
        let claude = models.iter().find(|m| m.id == "claude-sonnet-5-5").unwrap();
        assert_eq!(claude.supported_endpoints, ["/messages"]);
        assert_eq!(claude.recommended_api.as_deref(), Some("messages"));
        assert_eq!(claude.context_length, Some(1_000_000));
        let gpt = models.iter().find(|m| m.id == "gpt-6-luna").unwrap();
        assert_eq!(gpt.recommended_api.as_deref(), Some("responses"));
        assert!(models.iter().find(|m| m.id == "free-model:free").unwrap().free);
        // No capability block, but reasoning is advertised so the effort menu appears.
        assert_eq!(claude.supports_reasoning, Some(true));
        assert!(claude.supports("reasoning_effort"));
        server.abort();
    }

    #[tokio::test]
    async fn commandcode_catalog_is_public_but_inference_requires_a_key() {
        let router = Router::new().route("/provider/v1/models", get(|| async {
            Json(json!({"data":[{"id":"m","supported_endpoints":["/chat/completions"]}]}))
        }));
        let (base, server) = serve(router).await;
        let keyless = Config { api_key: String::new(), ..cc_config(format!("{base}/provider/v1")) };
        let models = crate::models::discover(keyless.clone()).await.unwrap();
        assert_eq!(models.len(), 1);
        // Inference still refuses to build without a key.
        let error = Provider::new_with_options(keyless, crate::models::GenerationOptions::default())
            .map(|_| ())
            .unwrap_err();
        assert!(error.to_string().contains("Command Code API key"), "{error}");
        server.abort();
    }

    #[test]
    fn commandcode_native_route_persists_with_the_endpoint_and_zdr() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".sealed-in-tests"), []).unwrap();
        let store = crate::credentials::EndpointStore::open(dir.path()).unwrap();
        let saved = store.save(None, "Command Code", &cc_config(COMMANDCODE)).unwrap();
        assert!(store.native_route(&saved.id).unwrap().is_none(), "a fresh endpoint has no route row");
        store.set_route(&saved.id, Some(&crate::models::NativeRoute {
            protocol: Some("messages".into()),
            ..Default::default()
        })).unwrap();
        let route = store.native_route(&saved.id).unwrap().unwrap();
        assert_eq!(route.protocol.as_deref(), Some("messages"));
        assert!(route.zdr, "ZDR defaults on for a new endpoint");
        let reloaded = store.config(&saved.id).unwrap();
        assert_eq!(reloaded.kind, ProviderKind::CommandCode);
        // `native_route_for_config` matches the Command Code kind and model exactly.
        assert!(store.native_route_for_config(&cc_config(COMMANDCODE)).unwrap().is_some());
        let mut other = cc_config(COMMANDCODE);
        other.kind = ProviderKind::Auto;
        assert!(store.native_route_for_config(&other).unwrap().is_none());
    }

    #[test]
    fn commandcode_zdr_is_on_by_default_and_sends_the_header() {
        let provider = |zdr: bool| Provider::new_with_options(cc_config(COMMANDCODE), crate::models::GenerationOptions {
            zdr,
            ..Default::default()
        }).unwrap();
        let on = provider(true).post(provider(true).endpoint(), &json!({"model":"m"}), "application/json", "k").build().unwrap();
        assert_eq!(on.headers()["x-cmd-zdr"], "1");
        let off = provider(false).post(provider(false).endpoint(), &json!({"model":"m"}), "application/json", "k").build().unwrap();
        assert!(off.headers().get("x-cmd-zdr").is_none());
        // A new GenerationOptions defaults ZDR on.
        assert!(crate::models::GenerationOptions::default().zdr);
        // No other kind ever emits the header.
        let other = Provider::new_with_options(Config {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o".into(),
            api_key: "k".into(),
            ..Default::default()
        }, crate::models::GenerationOptions::default()).unwrap();
        let built = other.post(other.endpoint(), &json!({"model":"gpt-4o"}), "application/json", "k").build().unwrap();
        assert!(built.headers().get("x-cmd-zdr").is_none());
    }

    #[test]
    fn commandcode_zdr_rejects_builtin_tools() {
        let provider = Provider::new_with_options(cc_config(COMMANDCODE), crate::models::GenerationOptions {
            zdr: true,
            ..Default::default()
        }).unwrap();
        let mut body = json!({"tools":[{"type":"function","function":{"name":"read_file","parameters":{}}}]});
        provider.apply_generation_options(&mut body).unwrap();
        let mut builtin = json!({"tools":[{"type":"web_search"}]});
        assert!(provider.apply_generation_options(&mut builtin).is_err());
    }

    #[test]
    fn commandcode_messages_accepts_registered_tools_with_zdr() {
        let provider = Provider::new_with_options(cc_config(COMMANDCODE), crate::models::GenerationOptions {
            api_protocol: Some("messages".into()),
            ..Default::default()
        }).unwrap();
        let tools = crate::tools::tool_specs();
        let mut body = provider.stream_body(&user_messages(), &tools).unwrap();
        provider.apply_generation_options(&mut body).unwrap();
        let native = body["tools"].as_array().unwrap();
        assert_eq!(native.len(), tools.len());
        assert!(native.iter().any(|tool| tool["name"] == "read_file" && tool["input_schema"].is_object()));
        assert!(native.iter().all(|tool| tool.get("type").is_none()));
        let request = provider.post(provider.endpoint(), &body, "text/event-stream", "fixture-key").build().unwrap();
        assert_eq!(request.headers()["x-cmd-zdr"], "1");

        let mut builtin = json!({"tools":[{"type":"web_search_20250305","name":"web_search","input_schema":{}}]});
        assert!(provider.apply_generation_options(&mut builtin).is_err());
    }

    #[tokio::test]
    async fn commandcode_zdr_no_providers_is_actionable_and_does_not_flip_the_setting() {
        let router = Router::new().route("/provider/v1/chat/completions", post(|| async {
            (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"error":{"code":"cmd_zdr_no_providers","message":"model has no zdr upstream"}})))
        }));
        let (base, server) = serve(router).await;
        let options = crate::models::GenerationOptions { zdr: true, ..Default::default() };
        // Building a Command Code provider consults the headless ZDR env, so serialize the build
        // with the tests that mutate it; the lock is released before the request.
        let provider = {
            let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            Provider::new_with_options(cc_config(format!("{base}/provider/v1")), options.clone()).unwrap()
        };
        let error = provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("no ZDR-capable upstream"), "{text}");
        assert!(provider.options().zdr, "the setting is untouched after a refusal");
        server.abort();
    }

    #[test]
    fn commandcode_is_not_resolved_as_portal_or_account() {
        assert!(skips_provider_resolution(ProviderKind::CommandCode));
        assert!(skips_provider_resolution(ProviderKind::OpenCodeGo));
        assert!(!skips_provider_resolution(ProviderKind::Auto));
    }

    #[tokio::test]
    async fn commandcode_reasoning_reaches_each_wire() {
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        // Chat Completions
        let seen = bodies.clone();
        let router = Router::new().route("/provider/v1/chat/completions", post(move |Json(body): Json<Value>| {
            seen.lock().unwrap().push(body);
            async move { sse(OPENAI_TEXT) }
        }));
        let (base, server) = serve(router).await;
        let provider = Provider::new_with_options(cc_config(format!("{base}/provider/v1")), crate::models::GenerationOptions {
            api_protocol: Some("chat-completions".into()),
            reasoning_effort: Some("high".into()),
            ..Default::default()
        }).unwrap();
        provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
        assert_eq!(bodies.lock().unwrap()[0]["reasoning_effort"], "high");
        server.abort();

        // Responses: reasoning.effort + encrypted reasoning include
        let seen = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let captured = seen.clone();
        let router = Router::new().route("/provider/v1/responses", post(move |Json(body): Json<Value>| {
            captured.lock().unwrap().push(body);
            async move { sse(concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hi\"}]}]}}\n\n",
            )) }
        }));
        let (base, server) = serve(router).await;
        let provider = Provider::new_with_options(cc_config(format!("{base}/provider/v1")), crate::models::GenerationOptions {
            api_protocol: Some("responses".into()),
            reasoning_effort: Some("medium".into()),
            ..Default::default()
        }).unwrap();
        provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
        let body = &seen.lock().unwrap()[0];
        assert_eq!(body["reasoning"]["effort"], "medium");
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        server.abort();
    }

    #[tokio::test]
    async fn commandcode_unsupported_model_reresolves_the_route_once() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chat = calls.clone();
        let router = Router::new()
            .route("/provider/v1/models", get(|| async {
                Json(json!({"data":[{"id":"claude-sonnet-5-5","supported_endpoints":["/messages"]}]}))
            }))
            .route("/provider/v1/chat/completions", post(move || {
                chat.fetch_add(1, Ordering::SeqCst);
                async move { (StatusCode::BAD_REQUEST, Json(json!({"error":{"code":"unsupported_model","message":"use /messages"}}))) }
            }))
            .route("/provider/v1/messages", post(|| async {
                sse(ANTHROPIC_TEXT)
            }));
        let (base, server) = serve(router).await;
        // The saved route is stale: Chat Completions for a Messages-only model.
        let provider = Provider::new_with_options(cc_config(format!("{base}/provider/v1")), crate::models::GenerationOptions {
            api_protocol: Some("chat-completions".into()),
            ..Default::default()
        }).unwrap();
        provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one attempt on the stale wire");
        server.abort();
    }

    #[tokio::test]
    async fn commandcode_stream_with_replay_sets_the_route_only_on_continuation_wires() {
        let router = Router::new()
            .route("/provider/v1/chat/completions", post(|| async { sse(OPENAI_TEXT) }))
            .route("/provider/v1/responses", post(|| async { sse(RESPONSES_TEXT) }))
            .route("/provider/v1/messages", post(|| async { sse(ANTHROPIC_TEXT) }));
        let (base, server) = serve(router).await;
        for (protocol, expect_route) in [
            (Protocol::OpenAi, true),
            (Protocol::Responses, true),
            (Protocol::Anthropic, false),
        ] {
            let config = Config { model: "gpt-6-luna".into(), ..cc_config(format!("{base}/provider/v1")) };
            let provider = Provider::new_with_options(config, crate::models::GenerationOptions {
                api_protocol: Some(commandcode_protocol_id(protocol).to_owned()),
                ..Default::default()
            }).unwrap();
            assert_eq!(provider.protocol, protocol, "{protocol:?} honoured the saved route");
            let output = provider.stream_with_evidence(user_messages(), &[], |_| Ok(())).await.unwrap();
            assert_eq!(output.replay_route.is_some(), expect_route, "{protocol:?} replay route");
        }
        server.abort();
    }

    #[tokio::test]
    async fn commandcode_reresolve_retries_on_the_responses_wire() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chat = calls.clone();
        let router = Router::new()
            .route("/provider/v1/models", get(|| async {
                Json(json!({"data":[{"id":"gpt-6-luna","supported_endpoints":["/chat/completions","/responses"]}]}))
            }))
            .route("/provider/v1/chat/completions", post(move || {
                chat.fetch_add(1, Ordering::SeqCst);
                async move { (StatusCode::BAD_REQUEST, Json(json!({"error":{"code":"unsupported_model","message":"use /responses"}}))) }
            }))
            .route("/provider/v1/responses", post(|| async { sse(RESPONSES_TEXT) }));
        let (base, server) = serve(router).await;
        // A `gpt-*` model that lists both wires derives Responses, so the saved chat route drifts.
        let config = Config { model: "gpt-6-luna".into(), ..cc_config(format!("{base}/provider/v1")) };
        let provider = Provider::new_with_options(config, crate::models::GenerationOptions {
            api_protocol: Some("chat-completions".into()),
            ..Default::default()
        }).unwrap();
        let mut text = String::new();
        provider.stream_with_evidence(user_messages(), &[], |delta| { text.push_str(delta); Ok(()) }).await.unwrap();
        assert!(!text.is_empty(), "the retry produced the streamed text");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one attempt on the stale wire");
        server.abort();
    }

    #[tokio::test]
    async fn commandcode_reresolve_to_chat_completions_still_records_the_replay_route() {
        // Responses -> Chat Completions is the case where `keep_items` is false on the retry and
        // only the OpenAi half of the replay-route condition can be true.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chat = calls.clone();
        let router = Router::new()
            .route("/provider/v1/models", get(|| async {
                Json(json!({"data":[{"id":"deepseek/deepseek-v4.1-flash","supported_endpoints":["/chat/completions"]}]}))
            }))
            .route("/provider/v1/responses", post(|| async {
                (StatusCode::BAD_REQUEST, Json(json!({"error":{"code":"unsupported_model","message":"use chat"}})))
            }))
            .route("/provider/v1/chat/completions", post(move || {
                chat.fetch_add(1, Ordering::SeqCst);
                async { sse(OPENAI_TEXT) }
            }));
        let (base, server) = serve(router).await;
        let config = Config { model: "deepseek/deepseek-v4.1-flash".into(), ..cc_config(format!("{base}/provider/v1")) };
        let provider = Provider::new_with_options(config, crate::models::GenerationOptions {
            api_protocol: Some("responses".into()),
            ..Default::default()
        }).unwrap();
        let output = provider.stream_with_evidence(user_messages(), &[], |_| Ok(())).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the retry used chat completions");
        assert!(output.replay_route.is_some(), "an OpenAi-wire retry still records its route");
        assert!(output.continuation.is_none(), "chat completions keeps no response items");
        server.abort();
    }

    #[tokio::test]
    async fn commandcode_reresolve_to_messages_records_no_replay_route() {
        // A Messages retry keeps neither response items nor an OpenAi wire, so it must not
        // advertise a continuation route the next turn could replay against.
        let router = Router::new()
            .route("/provider/v1/models", get(|| async {
                Json(json!({"data":[{"id":"claude-sonnet-5-5","supported_endpoints":["/messages"]}]}))
            }))
            .route("/provider/v1/responses", post(|| async {
                (StatusCode::BAD_REQUEST, Json(json!({"error":{"code":"unsupported_model","message":"use messages"}})))
            }))
            .route("/provider/v1/messages", post(|| async { sse(ANTHROPIC_TEXT) }));
        let (base, server) = serve(router).await;
        let provider = Provider::new_with_options(cc_config(format!("{base}/provider/v1")), crate::models::GenerationOptions {
            api_protocol: Some("responses".into()),
            ..Default::default()
        }).unwrap();
        let mut text = String::new();
        let output = provider.stream_with_evidence(user_messages(), &[], |delta| { text.push_str(delta); Ok(()) }).await.unwrap();
        assert!(!text.is_empty(), "the retry streamed on the messages wire");
        assert!(output.replay_route.is_none(), "a Messages retry records no OpenAi replay route");
        assert!(output.continuation.is_none(), "a Messages retry captures no response items");
        server.abort();
    }

    #[tokio::test]
    async fn commandcode_unsupported_model_retry_is_limited_to_commandcode() {
        // A custom endpoint can produce the same 400/rejection shape, but it must fail after
        // exactly one attempt instead of re-resolving a Command Code route.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let models = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (chat, catalog) = (calls.clone(), models.clone());
        let router = Router::new()
            .route("/v1/models", get(move || {
                catalog.fetch_add(1, Ordering::SeqCst);
                async { Json(json!({"data":[{"id":"custom-model","supported_endpoints":["/responses"]}]})) }
            }))
            .route("/v1/chat/completions", post(move || {
                chat.fetch_add(1, Ordering::SeqCst);
                async { (StatusCode::BAD_REQUEST, Json(json!({"error":{"code":"unsupported_model","message":"wrong wire"}}))) }
            }));
        let (base, server) = serve(router).await;
        let provider = Provider::new_with_options(Config {
            kind: ProviderKind::Auto,
            base_url: format!("{base}/v1"),
            model: "custom-model".into(),
            api_key: "fixture-key".into(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
        }, crate::models::GenerationOptions::default()).unwrap();
        let error = match provider.stream_with_evidence(user_messages(), &[], |_| Ok(())).await {
            Ok(_) => panic!("the unsupported wire must fail"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("wrong wire"), "{error}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry for a non-Command-Code provider");
        assert_eq!(models.load(Ordering::SeqCst), 0, "the catalog is never consulted");
        server.abort();
    }

    #[tokio::test]
    async fn commandcode_reresolve_does_not_retry_when_the_protocol_is_unchanged() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chat = calls.clone();
        let router = Router::new()
            .route("/provider/v1/models", get(|| async {
                Json(json!({"data":[{"id":"claude-sonnet-5-5","supported_endpoints":["/messages"]}]}))
            }))
            .route("/provider/v1/messages", post(move || {
                chat.fetch_add(1, Ordering::SeqCst);
                async move { (StatusCode::BAD_REQUEST, Json(json!({"error":{"code":"unsupported_model","message":"still unsupported"}}))) }
            }));
        let (base, server) = serve(router).await;
        let provider = Provider::new_with_options(cc_config(format!("{base}/provider/v1")), crate::models::GenerationOptions {
            api_protocol: Some("messages".into()),
            ..Default::default()
        }).unwrap();
        let error = match provider.stream_with_evidence(user_messages(), &[], |_| Ok(())).await {
            Ok(_) => panic!("the unchanged wire must report the original error"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("still unsupported"), "{error}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no blind retry on the same wire");
        server.abort();
    }

    #[test]
    fn commandcode_zdr_env_parses_every_truthy_and_falsy_spelling() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let _cmd = EnvVar::remove("CMD_ZDR");
        for value in ["1", "true", "on", " true "] {
            let _mercury = EnvVar::set("MERCURY_COMMANDCODE_ZDR", value);
            assert_eq!(commandcode_zdr_env(), Some(true), "{value}");
        }
        for value in ["0", "false", "off"] {
            let _mercury = EnvVar::set("MERCURY_COMMANDCODE_ZDR", value);
            assert_eq!(commandcode_zdr_env(), Some(false), "{value}");
        }
        let _mercury = EnvVar::set("MERCURY_COMMANDCODE_ZDR", "junk");
        assert_eq!(commandcode_zdr_env(), None, "unrecognized values leave the default alone");
        let _mercury = EnvVar::remove("MERCURY_COMMANDCODE_ZDR");
        assert_eq!(commandcode_zdr_env(), None);
        let _cmd = EnvVar::set("CMD_ZDR", "on");
        assert_eq!(commandcode_zdr_env(), Some(true), "falls back to CMD_ZDR");
    }

    #[test]
    fn commandcode_zdr_defaults_on_from_env() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let _kind = EnvVar::set("MERCURY_PROVIDER_KIND", "commandcode");
        let _model = EnvVar::set("MERCURY_MODEL", "claude-sonnet-5-5");
        let _key = EnvVar::remove("MERCURY_API_KEY");
        let _base = EnvVar::remove("MERCURY_BASE_URL");
        let _official = EnvVar::set("COMMAND_CODE_API_KEY", "cc-env-key");
        let _cmd = EnvVar::remove("CMD_ZDR");
        let _mercury = EnvVar::remove("MERCURY_COMMANDCODE_ZDR");
        let config = Config::from_profile_env(None);
        assert_eq!(config.kind, ProviderKind::CommandCode);
        assert_eq!(config.api_key, "cc-env-key");
        let provider = Provider::new_with_options(config, crate::models::GenerationOptions::default()).unwrap();
        assert!(provider.options().zdr);

        for env_choice in [false, true] {
            let _choice = EnvVar::set("MERCURY_COMMANDCODE_ZDR", if env_choice { "1" } else { "0" });
            let config = Config::from_profile_env(None);
            let provider = Provider::new_with_options(config.clone(), crate::models::GenerationOptions::default()).unwrap();
            assert_eq!(provider.options().zdr, env_choice);

            // Loading the same connection from disk never inherits the environment's posture.
            let home = tempfile::tempdir().unwrap();
            let store = crate::credentials::EndpointStore::open(home.path()).unwrap();
            let id = store.save(None, "Saved Command Code", &config).unwrap().id;
            store.set_route(&id, Some(&crate::models::NativeRoute {
                protocol: Some("messages".into()),
                zdr: !env_choice,
                ..Default::default()
            })).unwrap();
            let mut options = crate::models::GenerationOptions::default();
            options.set_native_route(&store.native_route(&id).unwrap().unwrap());
            let saved = Provider::new_with_options(store.config(&id).unwrap(), options).unwrap();
            let request = saved.post(saved.endpoint(), &json!({}), "application/json", "fixture-key").build().unwrap();
            assert_eq!(request.headers().contains_key("x-cmd-zdr"), !env_choice);
        }
    }

    #[test]
    fn commandcode_headless_default_model_is_documented() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let _kind = EnvVar::set("MERCURY_PROVIDER_KIND", "commandcode");
        let _model = EnvVar::remove("MERCURY_MODEL");
        let _base = EnvVar::remove("MERCURY_BASE_URL");
        let config = Config::from_profile_env(None);
        assert_eq!(config.base_url, COMMANDCODE);
        assert_eq!(config.model, "deepseek/deepseek-v4.1-flash");
    }
}

mod commandcode_live_tests {
    use super::*;

    fn live_key() -> String {
        std::env::var("COMMAND_CODE_API_KEY").expect("set COMMAND_CODE_API_KEY to run the live tests")
    }

    fn live_config(model: &str, _protocol: &str) -> Config {
        Config {
            base_url: COMMANDCODE.into(),
            model: model.into(),
            api_key: live_key(),
            kind: ProviderKind::CommandCode,
            commandcode_env_zdr: None,
            cliproxyapi: None,
        }
    }

    #[tokio::test]
    #[ignore = "requires COMMAND_CODE_API_KEY and network access"]
    async fn commandcode_live_discovers_the_public_catalog() {
        let models = crate::models::discover(Config { api_key: String::new(), ..live_config("x", "chat-completions") })
            .await
            .unwrap();
        assert!(!models.is_empty(), "the catalog is public and non-empty");
        assert!(
            models.iter().all(|model| !model.supported_endpoints.is_empty()),
            "every row advertises a route"
        );
    }

    #[tokio::test]
    #[ignore = "requires COMMAND_CODE_API_KEY and network access"]
    async fn commandcode_live_streams_on_each_route() {
        // One short prompt per wire the picked model supports.
        let models = crate::models::discover(Config { api_key: String::new(), ..live_config("x", "chat-completions") })
            .await
            .unwrap();
        let picked = models.iter().find(|model| model.id.starts_with("deepseek/"))
            .or_else(|| models.first())
            .expect("a model");
        for protocol in &picked.supported_endpoints {
            let api = match protocol.as_str() {
                "/responses" => "responses",
                "/messages" => "messages",
                _ => "chat-completions",
            };
            let provider = Provider::new_with_options(live_config(&picked.id, api), crate::models::GenerationOptions {
                api_protocol: Some(api.into()),
                max_output_tokens: Some(64),
                ..Default::default()
            })
            .unwrap();
            let mut text = String::new();
            provider
                .stream_with_tools(vec![json!({"role":"user","content":"Say hello in one word."})], &[], |delta| {
                    text.push_str(delta);
                    Ok(())
                })
                .await
                .unwrap_or_else(|error| panic!("{protocol} failed: {error:#}"));
            assert!(!text.trim().is_empty(), "{protocol} returned text");
        }
    }

    #[tokio::test]
    #[ignore = "requires COMMAND_CODE_API_KEY and network access"]
    async fn commandcode_live_reports_a_tool_call() {
        let provider = Provider::new_with_options(live_config("claude-sonnet-5-5", "messages"), crate::models::GenerationOptions {
            api_protocol: Some("messages".into()),
            ..Default::default()
        })
        .unwrap();
        let tools = vec![json!({"type":"function","function":{
            "name":"get_weather","description":"Get the weather for a city",
            "parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}
        }})];
        let (_text, calls) = {
            let mut text = String::new();
            let calls = provider
                .stream_with_tools(vec![json!({"role":"user","content":"What is the weather in Paris? Use the tool."})], &tools, |delta| {
                    text.push_str(delta);
                    Ok(())
                })
                .await
                .unwrap();
            (text, calls)
        };
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "get_weather");
        assert!(serde_json::from_str::<Value>(&calls[0].arguments).unwrap()["city"].is_string());
    }

    #[tokio::test]
    #[ignore = "requires network access"]
    async fn commandcode_live_auth_error_is_classified() {
        let provider = Provider::new_with_options(Config {
            api_key: "sk-live-invalid".into(),
            ..live_config("claude-sonnet-5-5", "messages")
        }, crate::models::GenerationOptions { api_protocol: Some("messages".into()), ..Default::default() })
        .unwrap();
        let error = provider
            .stream_with_tools(vec![json!({"role":"user","content":"hi"})], &[], |_| Ok(()))
            .await
            .unwrap_err();
        let failure = error.downcast_ref::<ProviderFailure>().expect("classified");
        assert_eq!(failure.kind, FailureKind::Authentication);
        assert!(format!("{error:#}").contains("HTTP 401"));
    }

    #[tokio::test]
    #[ignore = "requires COMMAND_CODE_API_KEY and network access"]
    async fn commandcode_live_zdr_is_accepted_or_explained() {
        // A ZDR request either succeeds or fails closed with the documented 422; never a silent
        // fallback.
        let provider = Provider::new_with_options(live_config("deepseek/deepseek-v4-flash", "chat-completions"), crate::models::GenerationOptions {
            zdr: true,
            ..Default::default()
        })
        .unwrap();
        match provider.stream_with_tools(vec![json!({"role":"user","content":"hi"})], &[], |_| Ok(())).await {
            Ok(_) => {}
            Err(error) => {
                let text = format!("{error:#}");
                assert!(
                    text.contains("no ZDR-capable upstream") || text.contains("cmd_zdr_no_providers"),
                    "ZDR failure must be the documented fail-closed refusal: {text}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_stream_without_a_content_type_is_read_and_a_named_other_type_is_refused() {
    fn reply(content_type: Option<&'static str>) -> Response {
        let mut response = Response::builder();
        if let Some(value) = content_type {
            response = response.header("content-type", value);
        }
        response.body(Body::from(OPENAI_TEXT)).unwrap()
    }
    for (content_type, accepted) in [
        (None, true),
        (Some("application/octet-stream"), true),
        (Some("Text/Event-Stream; charset=utf-8"), true),
        (Some("application/json"), false),
        (Some("text/html; charset=utf-8"), false),
    ] {
        let router = Router::new().route("/v1/chat/completions", post(move || async move { reply(content_type) }));
        let (base, server) = serve(router).await;
        let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
        let mut text = String::new();
        let result = provider
            .stream(user_messages(), |delta| {
                text.push_str(delta);
                Ok(())
            })
            .await;
        if accepted {
            result.unwrap_or_else(|error| panic!("{content_type:?}: {error:#}"));
            assert_eq!(text, "Hello", "{content_type:?}");
        } else {
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("did not return a server-sent event stream"), "{content_type:?}: {error}");
            assert!(error.contains(content_type.unwrap().split(';').next().unwrap()), "names what came back: {error}");
        }
        server.abort();
    }
}

#[test]
fn every_stream_shape_reports_the_tokens_its_request_used() {
    let mut chat = OpenAiStream::default();
    for data in OPENAI_TOOLS.lines().filter_map(|line| line.strip_prefix("data: ")) {
        chat.accept(data, &mut |_| Ok(())).unwrap();
    }
    assert_eq!(chat.usage, Some(crate::usage::Usage { input: 91, output: 38, cache_read: 0, cache_write: 0 }));

    let mut anthropic = AnthropicStream::default();
    let cached = ANTHROPIC_TEXT.replace(
        r#""usage":{"input_tokens":12,"output_tokens":1}"#,
        r#""usage":{"input_tokens":12,"output_tokens":1,"cache_read_input_tokens":300,"cache_creation_input_tokens":20}"#,
    );
    for data in cached.lines().filter_map(|line| line.strip_prefix("data: ")) {
        anthropic.accept(data, &mut |_| Ok(())).unwrap();
    }
    assert_eq!(anthropic.usage, Some(crate::usage::Usage { input: 12, output: 4, cache_read: 300, cache_write: 20 }));

    let mut responses = ResponsesStream::default();
    let completed = RESPONSES_TEXT.replace(
        r#""response":{"output""#,
        r#""response":{"usage":{"input_tokens":50,"output_tokens":3,"input_tokens_details":{"cached_tokens":40}},"output""#,
    );
    for data in completed.lines().filter_map(|line| line.strip_prefix("data: ")) {
        responses.accept(data, &mut |_| Ok(())).unwrap();
    }
    assert_eq!(responses.usage, Some(crate::usage::Usage { input: 10, output: 3, cache_read: 40, cache_write: 0 }));

    let mut silent = ResponsesStream::default();
    for data in RESPONSES_TEXT.lines().filter_map(|line| line.strip_prefix("data: ")) {
        silent.accept(data, &mut |_| Ok(())).unwrap();
    }
    assert_eq!(silent.usage, None, "a provider that reports nothing has no usage");
}

#[test]
fn only_hosts_known_to_accept_it_are_asked_to_stream_usage() {
    let body = |base: &str| {
        let config = Config { api_key: "fixture-key".into(), ..config(base) };
        Provider::new(config).unwrap().stream_body(&user_messages(), &[]).unwrap()
    };
    for base in ["https://api.openai.com/v1", "https://openrouter.ai/api/v1"] {
        assert_eq!(body(base)["stream_options"], json!({"include_usage": true}), "{base}");
    }
    assert!(body("http://127.0.0.1:9/v1").get("stream_options").is_none());
}

#[tokio::test]
async fn unmarked_and_fallback_streams_do_not_retain_a_cache_body() {
    let router = Router::new()
        .route("/v1/chat/completions", post(|| async { sse(OPENAI_TEXT) }))
        .route("/v1/messages", post(|| async { sse(ANTHROPIC_TEXT) }));
    let (base, server) = serve(router).await;
    let plain = Provider::new(config(format!("{base}/v1"))).unwrap();
    let fallback = Provider::new(config(format!("{base}/v1/messages")))
        .unwrap()
        .protect_fallback(vec!["test-key".into()]);
    assert!(plain.cache_marks().is_none());
    assert!(fallback.cache_marks().is_some());
    for provider in [plain, fallback] {
        let output = provider.stream_with_evidence(user_messages(), &[], |_| Ok(())).await.unwrap();
        assert!(output.cache_body.is_none());
    }
    server.abort();
}

#[tokio::test]
async fn a_streamed_reply_carries_its_usage_to_the_caller() {
    let (base, server) =
        serve(Router::new().route("/v1/messages", post(|| async { sse(ANTHROPIC_TEXT) }))).await;
    let provider = Provider::new(config(format!("{base}/v1/messages"))).unwrap();
    let output = provider.stream_with_evidence(user_messages(), &[], |_| Ok(())).await.unwrap();
    assert_eq!(output.usage, Some(crate::usage::Usage { input: 12, output: 4, cache_read: 0, cache_write: 0 }));
    server.abort();
}

#[tokio::test]
async fn openrouter_length_preserves_usage_only_for_a_cache_refresh() {
    let provider = Provider::new(Config {
        model: "anthropic/claude-fixture".into(),
        api_key: "unused-fixture".into(),
        ..config("https://openrouter.ai/api/v1")
    }).unwrap();
    assert!(provider.cache_marks().is_some());
    let wire = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"A\"},\"finish_reason\":\"length\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4012,\"completion_tokens\":1,",
        "\"prompt_tokens_details\":{\"cached_tokens\":4000}}}\n\n",
        "data: [DONE]\n\n"
    );
    let response = || axum::http::Response::builder()
        .header("content-type", "text/event-stream")
        .body(wire).unwrap().into();
    let normal = provider.read_stream_with_items(response(), &mut |_| Ok(()), false, "", false).await;
    assert!(normal.is_err());
    let output = provider.read_stream_with_items(response(), &mut |_| Ok(()), false, "", true)
        .await.unwrap();
    let usage = output.usage.unwrap();
    assert_eq!((usage.cache_read, usage.input, usage.output), (4000, 12, 1));
    assert!(output.calls.is_empty());
    // A one-token refresh is expected to hit its limit. A provider refusal
    // still carries the bill, but cannot count as a successful refresh.
    assert!(output.maintenance_error.is_none());
    let refused = axum::http::Response::builder()
        .header("content-type", "text/event-stream")
        .body(wire.replace("length", "content_filter")).unwrap().into();
    let failed = provider.read_stream_with_items(refused, &mut |_| Ok(()), false, "", true)
        .await.unwrap();
    assert_eq!(failed.usage.unwrap().cache_read, 4000);
    assert!(failed.calls.is_empty());
    assert!(failed.maintenance_error.unwrap().to_string().contains("content filter"));
}

/// One recorded request per protocol, for a message that carries a one-second WAV.
async fn clip_request(protocol: &str, audio_input: crate::settings::AudioInput, model: &str) -> (Value, String) {
    use base64::Engine as _;
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let record = |reply: &'static str| {
        let seen = bodies.clone();
        post(move |Json(body): Json<Value>| {
            seen.lock().unwrap().push(body);
            async move { sse(reply) }
        })
    };
    let catalog = axum::routing::get(|| async {
        Json(json!({"data":[
            {"id":"hears","architecture":{"input_modalities":["text","audio"]}},
            {"id":"reads","architecture":{"input_modalities":["text","image"]}},
        ]}))
    });
    let app = Router::new()
        .route("/v1/chat/completions", record(OPENAI_TEXT))
        .route("/provider/v1/responses", record(RESPONSES_TEXT))
        .route("/v1/messages", record(ANTHROPIC_TEXT))
        .route("/v1/models", catalog);
    let (base, server) = serve(app).await;
    // A plain endpoint is Chat Completions unless its path names Anthropic Messages. Responses
    // is a native route of the providers that publish one.
    let (mut config, api_protocol) = match protocol {
        "responses" => (
            Config { kind: ProviderKind::CommandCode, api_key: "fixture-key".into(), ..config(format!("{base}/provider/v1")) },
            Some("responses".to_owned()),
        ),
        "messages" => (config(format!("{base}/v1/messages")), None),
        _ => (config(format!("{base}/v1")), None),
    };
    config.model = model.into();
    let options = crate::models::GenerationOptions { api_protocol, audio_input, ..Default::default() };
    let session = tempfile::tempdir().unwrap();
    let wav = crate::attachment::audio::fixtures::wav(1, 8000);
    let clip = crate::Attachment::capture_bytes(session.path(), "note.wav".into(), &wav).unwrap();
    let content = crate::Attachment::user_content(session.path(), "Listen to this", &[clip]).unwrap();
    Provider::new_with_options(config, options).unwrap()
        .stream(vec![json!({"role":"user","content":content})], |_| Ok(()))
        .await
        .unwrap();
    server.abort();
    let body = bodies.lock().unwrap().pop().expect("one request");
    (body, base64::engine::general_purpose::STANDARD.encode(wav))
}

#[tokio::test]
async fn a_tool_pdf_rechecks_the_active_fallback_before_another_request() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen = bodies.clone();
    let app = Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
        seen.lock().unwrap().push(body);
        async { sse(OPENAI_TEXT) }
    }));
    let (base, server) = serve(app).await;
    let route = Provider::new(config(format!("{base}/v1"))).unwrap().with_fallback_pdf(Some(false));
    let mut messages = vec![json!({"role":"user","content":"Read the report"})];
    route.stream(messages.clone(), |_| Ok(())).await.unwrap();
    let tool = |parts: Value| json!({"role":"tool","tool_call_id":"report","content":"Report","tool_media":{"parts":parts}});
    messages.push(tool(json!([{"type":"media","mime":"application/pdf","data":"JVBERi0="}])));
    let error = route.stream(messages.clone(), |_| Ok(())).await.unwrap_err();
    assert!(can_fallback(&error));
    assert!(error.to_string().contains("PDF input"));
    messages[1] = tool(json!([{"type":"text","text":"The saved tool attachment is unavailable."}]));
    route.stream(messages, |_| Ok(())).await.unwrap();
    server.abort();
    let sent = bodies.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent.iter().all(|body| !body.to_string().contains("JVBERi0=")));
}

#[tokio::test]
async fn an_attached_clip_is_sent_once_in_each_protocols_audio_part() {
    use crate::settings::AudioInput::{Auto, Native};
    // Chat Completions takes the clip as `input_audio`, on a model whose catalog entry lists audio.
    for mode in [Auto, Native] {
        let (body, clip) = clip_request("chat-completions", mode, "hears").await;
        let parts = body["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap();
        assert_eq!(parts[0], json!({"type":"text","text":"Listen to this"}));
        assert_eq!(parts[1], json!({"type":"input_audio","input_audio":{"data":clip,"format":"wav"}}));
        assert_eq!((parts.len(), body.to_string().matches(&clip).count()), (2, 1), "one copy of the clip");
    }
    // Responses takes the same clip as an `input_audio` part with an `audio_url`.
    let (body, clip) = clip_request("responses", Native, "hears").await;
    let parts = body["input"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap();
    assert_eq!(parts[0], json!({"type":"input_text","text":"Listen to this"}));
    assert_eq!(parts[1], json!({"type":"input_audio","audio_url":format!("data:audio/wav;base64,{clip}")}));
    assert_eq!((parts.len(), body.to_string().matches(&clip).count()), (2, 1), "one copy of the clip");
    // `native` sends it without asking the catalog.
    let (body, clip) = clip_request("chat-completions", Native, "unlisted").await;
    assert_eq!(body.to_string().matches(&clip).count(), 1);
}

#[tokio::test]
async fn a_clip_a_route_cannot_take_is_named_as_left_out_and_never_dropped() {
    use crate::settings::AudioInput::{Auto, Native, Text};
    let note = |reason: &str| format!("[audio omitted: {reason}]");
    for (protocol, mode, model, reason) in [
        ("chat-completions", Text, "hears", "audio input is set to text for this profile"),
        ("responses", Text, "hears", "audio input is set to text for this profile"),
        ("chat-completions", Auto, "reads", "this model is not known to accept audio"),
        ("chat-completions", Auto, "unlisted", "this model is not known to accept audio"),
        ("messages", Native, "hears", "this model's API does not accept audio"),
        ("messages", Auto, "hears", "this model's API does not accept audio"),
    ] {
        let (body, clip) = clip_request(protocol, mode, model).await;
        let sent = body.to_string();
        assert!(!sent.contains(&clip), "{protocol} {mode:?} {model}: the clip stays here");
        assert_eq!(sent.matches(&note(reason)).count(), 1, "{protocol} {mode:?} {model}: {sent}");
        assert!(sent.contains("Listen to this"));
    }
}

#[tokio::test]
async fn google_ai_studio_tool_call_without_index_stop_finish_and_thought_signature() {
    let extra = json!({"google": {"thought_signature": "sig-abc123"}});
    let stream_body: &'static str = Box::leak(
        format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_gemini_1",
                            "type": "function",
                            "function": {"name": "get_time", "arguments": "{}"},
                            "extra_content": extra
                        }]
                    }
                }]
            }),
            json!({
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant"},
                    "finish_reason": "stop"
                }]
            })
        )
        .into_boxed_str(),
    );
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || async move { sse(stream_body) }),
    );
    let (base, server) = serve(app).await;
    let route = Provider::new(config(format!("{base}/v1"))).unwrap();
    let output = route
        .stream_with_evidence(vec![json!({"role": "user", "content": "What time is it?"})], &[], |_| Ok(()))
        .await
        .unwrap();
    server.abort();

    assert_eq!(output.calls.len(), 1);
    assert_eq!(output.calls[0].id, "call_gemini_1");
    assert_eq!(output.calls[0].name, "get_time");
    assert_eq!(output.calls[0].arguments, "{}");

    let saved = output.continuation.expect("expected continuation with extra_content");
    assert_eq!(saved.call_extra_content.get("call_gemini_1"), Some(&extra));

    let mut history = History::default();
    history.turns.push(crate::history::Turn {
        attachments: Vec::new(),
        prompt: "What time is it?".into(),
        context: String::new(),
        model: "models/gemini-4-helium".into(),
        entries: vec![Entry::Assistant {
            text: String::new(),
            calls: output.calls.clone(),
            continuation: Some(saved.clone()),
        }],
        status: Status::Complete,
        message_times: Vec::new(),
    });
    let same_route = conversation_messages(&history, std::path::Path::new("."), Some(saved.route.as_str())).unwrap();
    assert_eq!(same_route[2]["tool_calls"][0]["extra_content"], extra);

    let other_route = conversation_messages(&history, std::path::Path::new("."), Some("https://other.example/v1")).unwrap();
    assert!(other_route[2]["tool_calls"][0].get("extra_content").is_none());
    let mut saved = Some(saved);
    crate::history::ProviderContinuation::clear_reasoning(&mut saved, true);
    assert!(saved.is_none());
}

#[test]
fn indexless_parallel_tool_calls_and_argument_continuations_preserve_order() {
    let mut stream = OpenAiStream::default();
    let first = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [
                    {"id": "call_a", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":"}},
                ]
            }
        }]
    })
    .to_string();
    let cont = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [
                    {"function": {"arguments": "\"a.txt\"}"}}
                ]
            }
        }]
    })
    .to_string();
    let second = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [
                    {"id": "call_b", "type": "function", "function": {"name": "list_dir", "arguments": "{}"}}
                ]
            },
            "finish_reason": "stop"
        }]
    })
    .to_string();

    assert!(!stream.accept(&first, &mut |_| Ok(())).unwrap());
    assert!(!stream.accept(&cont, &mut |_| Ok(())).unwrap());
    assert!(!stream.accept(&second, &mut |_| Ok(())).unwrap());
    let calls = stream.finish().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!((calls[0].id.as_str(), calls[0].name.as_str(), calls[0].arguments.as_str()), ("call_a", "read_file", "{\"path\":\"a.txt\"}"));
    assert_eq!((calls[1].id.as_str(), calls[1].name.as_str(), calls[1].arguments.as_str()), ("call_b", "list_dir", "{}"));
}

#[test]
fn indexless_fragments_follow_the_last_addressed_call() {
    let mut stream = OpenAiStream::default();
    for part in [
        json!({"id":"a","function":{"name":"read_file","arguments":"{\"path\":"}}),
        json!({"id":"b","function":{"name":"list_dir","arguments":"{}"}}),
        json!({"id":"a","function":{"arguments":"\"a"}}),
        json!({"function":{"arguments":".txt\"}"}}),
    ] {
        stream.accept_call(serde_json::from_value(part).unwrap()).unwrap();
    }
    stream.finish = Some("stop".into());
    let calls = stream.finish().unwrap();
    assert_eq!(calls[0].id, "a");
    assert_eq!(calls[0].arguments, r#"{"path":"a.txt"}"#);
    assert_eq!(calls[1].arguments, "{}");
}

#[test]
fn indexless_calls_reject_orphans_excess_calls_and_oversize_metadata() {
    let mut stream = OpenAiStream::default();
    let part = |value| serde_json::from_value(value).unwrap();
    assert!(stream.accept_call(part(json!({"function":{"arguments":"{}"}}))).is_err());
    for i in 0..MAX_TOOL_CALLS {
        stream.accept_call(part(json!({"id":i.to_string()}))).unwrap();
    }
    assert!(stream.accept_call(part(json!({"id":"another"}))).is_err());
    assert!(stream.accept_call(part(json!({"id":"0","extra_content":"x".repeat(MAX_ARGUMENT_BYTES)}))).is_err());
}

#[test]
fn indexed_tool_call_with_stop_is_still_incomplete() {
    let mut stream = OpenAiStream::default();
    let event = json!({"choices":[{"index":0,"finish_reason":"stop","delta":{"tool_calls":[
        {"index":0,"id":"a","function":{"name":"list_dir"}}
    ]}}]});
    stream.accept(&event.to_string(), &mut |_| Ok(())).unwrap();
    assert!(stream.finish().is_err());
}
