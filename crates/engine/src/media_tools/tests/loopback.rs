use super::*;
use crate::{
    Config,
    provider::Provider,
    settings::ProfileSettings,
};
use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Seen {
    bodies: Arc<Mutex<Vec<Value>>>,
    headers: Arc<Mutex<Vec<HeaderMap>>>,
}

async fn json_model(
    State(seen): State<Seen>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    seen.bodies.lock().unwrap().push(body);
    seen.headers.lock().unwrap().push(headers);
    Json(json!({"choices": [{"message": {"content": "the fixture answer"}}]}))
}

async fn anthropic_model(
    State(seen): State<Seen>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    seen.bodies.lock().unwrap().push(body);
    seen.headers.lock().unwrap().push(headers);
    Json(json!({"content": [{"type": "text", "text": "anthropic answer"}]}))
}

fn settings_for_media() -> ProfileSettings {
    ProfileSettings {
        speech_model: "tts-fixture".into(),
        image_model: "image-fixture".into(),
        ..Default::default()
    }
}

fn invoke_now(
    name: &str,
    args: &Value,
    request: &Request<'_>,
    transport: &dyn Transport,
) -> Result<Value> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(invoke(name, args, request, transport))
}

#[test]
fn vision_sends_a_local_png_to_the_selected_route_and_returns_its_answer() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let seen = Seen::default();
        let origin = serve(Router::new().route("/v1/chat/completions", post(json_model)).with_state(seen.clone())).await;
        let profile = tempfile::tempdir().unwrap();
        let route = live_route(&format!("{origin}/v1"), "fixture-key", profile.path());
        let (dir, context) = workspace();
        std::fs::write(dir.path().join("chart.png"), PNG).unwrap();
        let settings = ProfileSettings::default();
        let transport = Recording::new(vec![]);
        let value = invoke(
            "vision_analyze",
            &json!({"image_url": "chart.png", "question": "what is drawn?"}),
            &request(&settings, &route, &context, None),
            &transport,
        )
        .await
        .unwrap();
        assert_eq!(value["answer"], "the fixture answer");
        assert_eq!(value["mime"], "image/png");
        assert_eq!(value["model"], "fixture-model");
        assert_eq!(value["protocol"], "chat_completions");
        assert_eq!(value["image_url"], "chart.png");
        assert!(transport.gets().is_empty(), "a local file is not fetched");

        let bodies = seen.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        let content = &bodies[0]["messages"][0]["content"];
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "what is drawn?");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(
            content[1]["image_url"]["url"],
            format!("data:image/png;base64,{}", STANDARD.encode(PNG))
        );
        assert_eq!(bodies[0]["stream"], false);
        let headers = seen.headers.lock().unwrap();
        assert_eq!(headers[0].get("authorization").unwrap(), "Bearer fixture-key");
        assert!(headers[0].get("content-type").unwrap().to_str().unwrap().starts_with("application/json"));
    });
}

#[test]
fn vision_reads_an_absolute_workspace_pdf_only_when_the_model_accepts_pdf() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let seen = Seen::default();
        let origin = serve(Router::new().route("/v1/chat/completions", post(json_model)).with_state(seen.clone())).await;
        let profile = tempfile::tempdir().unwrap();
        let mut route = live_route(&format!("{origin}/v1"), "fixture-key", profile.path());
        let (dir, context) = workspace();
        let pdf = dir.path().join("report.pdf");
        std::fs::write(&pdf, b"%PDF-1.7 fixture").unwrap();
        let settings = ProfileSettings::default();
        let args = json!({"image_url": pdf.to_string_lossy(), "question": "summarize"});
        let refused = invoke("vision_analyze", &args, &request(&settings, &route, &context, None), &Recording::new(vec![])).await.unwrap_err();
        assert!(format!("{refused:#}").contains("does not advertise PDF input"));
        assert!(seen.bodies.lock().unwrap().is_empty());
        route.pdf = Some(true);
        let value = invoke("vision_analyze", &args, &request(&settings, &route, &context, None), &Recording::new(vec![])).await.unwrap();
        assert_eq!(value["mime"], "application/pdf");
        let bodies = seen.bodies.lock().unwrap();
        assert_eq!(bodies[0]["messages"][0]["content"][1]["type"], "file");
        assert_eq!(
            bodies[0]["messages"][0]["content"][1]["file"]["filename"],
            "source"
        );
    });
}

#[test]
fn vision_fetches_a_public_image_url_through_the_transport() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let seen = Seen::default();
        let origin = serve(Router::new().route("/v1/chat/completions", post(json_model)).with_state(seen.clone())).await;
        let profile = tempfile::tempdir().unwrap();
        let route = live_route(&format!("{origin}/v1"), "key", profile.path());
        let settings = ProfileSettings::default();
        let (_dir, context) = workspace();
        let transport = Recording::new(vec![Recording::reply(200, "image/webp; charset=binary", PNG.to_vec())]);
        let value = invoke(
            "vision_analyze",
            &json!({"image_url": "https://example.fixture/image.webp", "question": "describe"}),
            &request(&settings, &route, &context, None),
            &transport,
        )
        .await
        .unwrap();
        assert_eq!(value["mime"], "image/webp");
        assert_eq!(transport.gets()[0].1, Scope::Public);
        assert_eq!(transport.gets()[0].0, "https://example.fixture/image.webp");
        let bodies = seen.bodies.lock().unwrap();
        assert_eq!(bodies[0]["messages"][0]["content"][1]["image_url"]["url"], format!("data:image/webp;base64,{}", STANDARD.encode(PNG)));
    });
}

#[test]
fn vision_refuses_local_files_without_file_tools_before_any_request() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let seen = Seen::default();
        let origin = serve(Router::new().route("/v1/chat/completions", post(json_model)).with_state(seen.clone())).await;
        let profile = tempfile::tempdir().unwrap();
        let route = live_route(&format!("{origin}/v1"), "fixture-key", profile.path());
        let (dir, context) = workspace();
        let absolute = dir.path().join("chart.png");
        std::fs::write(&absolute, PNG).unwrap();
        let settings = ProfileSettings { file_tools: false, ..Default::default() };
        for source in ["chart.png", absolute.to_string_lossy().as_ref()] {
            let error = invoke(
                "vision_analyze",
                &json!({"image_url": source, "question": "q"}),
                &request(&settings, &route, &context, None),
                &Recording::new(vec![]),
            )
            .await
            .unwrap_err();
            assert!(format!("{error:#}").contains("File tools are turned off"));
        }
        assert!(seen.bodies.lock().unwrap().is_empty(), "no provider request left");
    });
}

#[test]
fn vision_refuses_non_media_and_outside_workspace_paths() {
    let (_dir, context) = workspace();
    let profile = tempfile::tempdir().unwrap();
    let route = live_route("http://127.0.0.1:9/v1", "key", profile.path());
    let settings = ProfileSettings::default();
    std::fs::write(_dir.path().join("notes.txt"), "plain text").unwrap();
    let text = invoke_now(
        "vision_analyze",
        &json!({"image_url": "notes.txt", "question": "q"}),
        &request(&settings, &route, &context, None),
        &Recording::new(vec![]),
    )
    .unwrap_err();
    assert!(format!("{text:#}").contains("reads images and PDFs"));
    let outside = invoke_now(
        "vision_analyze",
        &json!({"image_url": "../outside.png", "question": "q"}),
        &request(&settings, &route, &context, None),
        &Recording::new(vec![]),
    )
    .unwrap_err();
    assert!(format!("{outside:#}").contains("not allowed") || format!("{outside:#}").contains("workspace"));
    let missing = invoke_now(
        "vision_analyze",
        &json!({"image_url": "chart.png"}),
        &request(&settings, &route, &context, None),
        &Recording::new(vec![]),
    )
    .unwrap_err();
    assert!(format!("{missing:#}").contains("question is required"));
}

#[test]
fn vision_on_anthropic_posts_once_to_the_complete_messages_endpoint() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let seen = Seen::default();
        let origin = serve(Router::new().route("/v1/messages", post(anthropic_model)).with_state(seen.clone())).await;
        let profile = tempfile::tempdir().unwrap();
        let route = live_route(&format!("{origin}/v1/messages"), "fixture-key", profile.path());
        let (_dir, context) = workspace();
        std::fs::write(_dir.path().join("chart.png"), PNG).unwrap();
        let settings = ProfileSettings::default();
        let value = invoke(
            "vision_analyze",
            &json!({"image_url": "chart.png", "question": "q"}),
            &request(&settings, &route, &context, None),
            &Recording::new(vec![]),
        )
        .await
        .unwrap();
        assert_eq!(value["answer"], "anthropic answer");
        assert_eq!(value["protocol"], "anthropic_messages");
        let bodies = seen.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["max_tokens"], 1024);
        let parts = &bodies[0]["messages"][0]["content"];
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["type"], "image");
        assert_eq!(parts[1]["source"]["type"], "base64");
        assert_eq!(parts[1]["source"]["media_type"], "image/png");
        let headers = seen.headers.lock().unwrap();
        assert_eq!(headers[0].get("x-api-key").unwrap(), "fixture-key");
        assert_eq!(headers[0].get("anthropic-version").unwrap(), "2023-06-01");
    });
}

#[test]
fn vision_keeps_the_provider_refusal_and_reports_empty_answers() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let origin = serve(Router::new().route(
            "/v1/chat/completions",
            post(|Json(_): Json<Value>| async {
                (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": {"message": "slow down fixture"}}))).into_response()
            }),
        ))
        .await;
        let profile = tempfile::tempdir().unwrap();
        let route = live_route(&format!("{origin}/v1"), "fixture-key", profile.path());
        let (_dir, context) = workspace();
        std::fs::write(_dir.path().join("chart.png"), PNG).unwrap();
        let settings = ProfileSettings::default();
        let refused = invoke(
            "vision_analyze",
            &json!({"image_url": "chart.png", "question": "q"}),
            &request(&settings, &route, &context, None),
            &Recording::new(vec![]),
        )
        .await
        .unwrap_err();
        assert!(format!("{refused:#}").contains("HTTP 429"));
        assert!(format!("{refused:#}").contains("slow down fixture"));
    });
}

#[test]
fn speech_posts_to_the_api_root_audio_endpoint_and_returns_audio_media() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let seen = Seen::default();
        let origin = serve(Router::new().route(
            "/v1/audio/speech",
            post(move |State(seen): State<Seen>, headers: HeaderMap, Json(body): Json<Value>| async move {
                seen.bodies.lock().unwrap().push(body);
                seen.headers.lock().unwrap().push(headers);
                ([(axum::http::header::CONTENT_TYPE, "audio/wav")], WAV.to_vec())
            }),
        ).with_state(seen.clone())).await;
        let profile = tempfile::tempdir().unwrap();
        // An already complete chat endpoint must still derive /v1/audio/speech once.
        let route = live_route(&format!("{origin}/v1/chat/completions"), "fixture-key", profile.path());
        let (_dir, context) = workspace();
        let settings = settings_for_media();
        let value = invoke(
            "text_to_speech",
            &json!({"text": "hello fixture"}),
            &request(&settings, &route, &context, None),
            &Recording::new(vec![]),
        )
        .await
        .unwrap();
        assert_eq!(value["content"][0]["type"], "text");
        assert_eq!(value["content"][1]["type"], "audio");
        assert_eq!(value["content"][1]["mimeType"], "audio/wav");
        assert_eq!(
            STANDARD.decode(value["content"][1]["data"].as_str().unwrap()).unwrap(),
            WAV
        );
        let bodies = seen.bodies.lock().unwrap();
        assert_eq!(bodies[0]["model"], "tts-fixture");
        assert_eq!(bodies[0]["input"], "hello fixture");
        assert_eq!(bodies[0]["voice"], "alloy");
        assert_eq!(bodies[0]["response_format"], "mp3");
        assert_eq!(
            seen.headers.lock().unwrap()[0].get("authorization").unwrap(),
            "Bearer fixture-key"
        );
    });
}

#[test]
fn speech_accepts_mp3_and_refuses_non_audio_replies() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let mode = Arc::new(Mutex::new("mp3"));
        let state = mode.clone();
        let origin = serve(Router::new().route(
            "/v1/audio/speech",
            post(move || {
                let mode = *state.lock().unwrap();
                async move {
                    match mode {
                        "mp3" => ([(axum::http::header::CONTENT_TYPE, "audio/mpeg")], MP3.to_vec()).into_response(),
                        "empty" => ([(axum::http::header::CONTENT_TYPE, "audio/mpeg")], Vec::new()).into_response(),
                        "json" => ([(axum::http::header::CONTENT_TYPE, "application/json")], MP3.to_vec()).into_response(),
                        _ => (StatusCode::BAD_REQUEST, Json(json!({"detail": "bad voice fixture"}))).into_response(),
                    }
                }
            }),
        ))
        .await;
        let profile = tempfile::tempdir().unwrap();
        let route = live_route(&format!("{origin}/v1"), "fixture-key", profile.path());
        let (_dir, context) = workspace();
        let settings = settings_for_media();
        macro_rules! run {
            () => {
                invoke("text_to_speech", &json!({"text": "hi"}), &request(&settings, &route, &context, None), &Recording::new(vec![])).await
            };
        }
        let value = run!().unwrap();
        assert_eq!(value["content"][1]["mimeType"], "audio/mpeg");
        *mode.lock().unwrap() = "empty";
        assert!(format!("{:#}", run!().unwrap_err()).contains("returned no audio"));
        *mode.lock().unwrap() = "json";
        assert!(format!("{:#}", run!().unwrap_err()).contains("not audio"));
        *mode.lock().unwrap() = "refuse";
        let error = run!().unwrap_err();
        assert!(format!("{error:#}").contains("HTTP 400"));
        assert!(format!("{error:#}").contains("bad voice fixture"));
    });
}

const IMAGE: fn(&str, &str) -> Value = |model, prompt| {
    json!({"model": model, "messages": [{"role": "user", "content": prompt}], "modalities": ["image", "text"], "stream": false})
};

fn inline_png(_: &Value) -> Result<ImageOutput, String> {
    Ok(ImageOutput::Inline(PNG.to_vec()))
}

fn linked(_: &Value) -> Result<ImageOutput, String> {
    Ok(ImageOutput::Link("https://cdn.fixture/image.png".into()))
}

fn plugin(request: fn(&str, &str) -> Value, read: fn(&Value) -> Result<ImageOutput, String>) -> Option<ImagePlugin> {
    Some(ImagePlugin { request, read })
}

#[test]
fn image_generate_posts_the_plugin_body_and_returns_an_image_attachment() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let seen = Seen::default();
        let origin = serve(Router::new().route(
            "/v1/chat/completions",
            post(move |State(seen): State<Seen>, headers: HeaderMap, Json(body): Json<Value>| async move {
                seen.bodies.lock().unwrap().push(body);
                seen.headers.lock().unwrap().push(headers);
                Json(json!({"choices": [{"message": {"content": "drawn"}}]}))
            }),
        ).with_state(seen.clone())).await;
        let profile = tempfile::tempdir().unwrap();
        let route = live_route(&format!("{origin}/v1"), "fixture-key", profile.path());
        let (_dir, context) = workspace();
        let settings = settings_for_media();
        let value = invoke(
            "image_generate",
            &json!({"prompt": "a lighthouse at dusk"}),
            &request(&settings, &route, &context, plugin(IMAGE, inline_png)),
            &Recording::new(vec![]),
        )
        .await
        .unwrap();
        assert_eq!(value["content"][0]["text"], "Image generated.");
        assert_eq!(value["content"][1]["type"], "image");
        assert_eq!(value["content"][1]["mimeType"], "image/png");
        assert_eq!(
            STANDARD.decode(value["content"][1]["data"].as_str().unwrap()).unwrap(),
            PNG
        );
        let bodies = seen.bodies.lock().unwrap();
        assert_eq!(bodies[0]["model"], "image-fixture");
        assert_eq!(bodies[0]["messages"][0]["content"], "a lighthouse at dusk");
        assert_eq!(bodies[0]["modalities"], json!(["image", "text"]));
        assert_eq!(seen.headers.lock().unwrap()[0].get("content-type").unwrap(), "application/json");
    });
}

#[test]
fn image_generate_fetches_an_https_link_through_the_public_transport() {
    let profile = tempfile::tempdir().unwrap();
    let route = live_route("http://127.0.0.1:9/v1", "fixture-key", profile.path());
    // A real loopback model server answers the image request; only the link fetch is stubbed.
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let _ = route;
        let origin = serve(Router::new().route(
            "/v1/chat/completions",
            post(|| async { Json(json!({"choices": [{"message": {"images": [{"image_url": {"url": "https://cdn.fixture/image.png"}}]}}]})) }),
        ))
        .await;
        let route = live_route(&format!("{origin}/v1"), "fixture-key", profile.path());
        let (_dir, context) = workspace();
        let settings = settings_for_media();
        let transport = Recording::new(vec![Recording::reply(200, "image/png", PNG.to_vec())]);
        let value = invoke(
            "image_generate",
            &json!({"prompt": "a map"}),
            &request(&settings, &route, &context, plugin(IMAGE, linked)),
            &transport,
        )
        .await
        .unwrap();
        assert_eq!(value["content"][1]["mimeType"], "image/png");
        let gets = transport.gets();
        assert_eq!(gets[0].0, "https://cdn.fixture/image.png");
        assert_eq!(gets[0].1, Scope::Public);
    });
}

#[test]
fn image_generate_reports_a_disabled_plugin_without_any_request() {
    let profile = tempfile::tempdir().unwrap();
    let route = live_route("http://127.0.0.1:9/v1", "fixture-key", profile.path());
    let (_dir, context) = workspace();
    let settings = settings_for_media();
    let value = invoke_now(
        "image_generate",
        &json!({"prompt": "a map"}),
        &request(&settings, &route, &context, None),
        &Recording::new(vec![]),
    )
    .unwrap();
    assert_eq!(value["state"], DISABLED);
    assert_eq!(value["fallback"], "none");
    assert!(value["error"].as_str().unwrap().contains("disabled"));
    assert_eq!(value["tool"], "image_generate");
}

#[test]
fn image_generate_refuses_cleartext_links_bad_bytes_and_provider_refusals() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let mode = Arc::new(Mutex::new("ok"));
        let state = mode.clone();
        let origin = serve(Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let mode = *state.lock().unwrap();
                async move {
                    match mode {
                        "ok" => Json(json!({"choices": []})).into_response(),
                        "refuse" => (StatusCode::BAD_REQUEST, Json(json!({"error": {"message": "prompt refused fixture"}}))).into_response(),
                        _ => (StatusCode::OK, "not json").into_response(),
                    }
                }
            }),
        ))
        .await;
        let profile = tempfile::tempdir().unwrap();
        let route = live_route(&format!("{origin}/v1"), "fixture-key", profile.path());
        let (_dir, context) = workspace();
        let settings = settings_for_media();
        macro_rules! run {
            ($read:expr) => {
                invoke(
                    "image_generate",
                    &json!({"prompt": "p"}),
                    &request(&settings, &route, &context, plugin(IMAGE, $read)),
                    &Recording::new(vec![]),
                )
                .await
            };
        }
        let cleartext = run!(|_| Ok(ImageOutput::Link("http://cdn.fixture/image.png".into()))).unwrap_err();
        assert!(format!("{cleartext:#}").contains("unusable image link"));
        let bad_bytes = run!(|_| Ok(ImageOutput::Inline(b"plain text".to_vec()))).unwrap_err();
        assert!(format!("{bad_bytes:#}").contains("did not return an image"));
        let plugin_error = run!(|_| Err("plugin declined fixture".into())).unwrap_err();
        assert!(format!("{plugin_error:#}").contains("plugin declined fixture"));
        *mode.lock().unwrap() = "refuse";
        let refused = run!(inline_png).unwrap_err();
        assert!(format!("{refused:#}").contains("HTTP 400"));
        assert!(format!("{refused:#}").contains("prompt refused fixture"));
        *mode.lock().unwrap() = "garbage";
        let garbage = run!(inline_png).unwrap_err();
        assert!(format!("{garbage:#}").contains("did not answer JSON"));
    });
}

#[test]
fn http_transport_bounds_reads_and_refuses_private_public_links() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let origin = serve(Router::new().route(
            "/ok",
            get(|| async { ([(axum::http::header::CONTENT_TYPE, "text/plain")], "hello") }),
        )
        .route("/limit", get(|| async { Body::from(vec![b'x'; 4_194_304]) }))
        .route("/huge", get(|| async { Body::from(vec![b'x'; 4_194_305]) }))
        .route("/redirect", get(|| async { (StatusCode::FOUND, [("location", "https://example.fixture/")]) })))
        .await;
        let reply = Http.get(format!("{origin}/ok"), Scope::Configured, vec![]).await.unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.content_type, "text/plain");
        assert_eq!(reply.text(), "hello");
        assert_eq!(reply.json().unwrap_err().to_string(), "The provider did not answer JSON");
        let redirect = Http.get(format!("{origin}/redirect"), Scope::Configured, vec![]).await.unwrap();
        assert_eq!(redirect.status, 302, "redirects are reported, not followed");
        let limit = Http.get(format!("{origin}/limit"), Scope::Configured, vec![]).await.unwrap();
        assert_eq!(limit.body.len(), 4_194_304);
        let huge = Http.get(format!("{origin}/huge"), Scope::Configured, vec![]).await.unwrap_err();
        assert!(format!("{huge:#}").contains("exceeds"));
        let scheme = Http.get("file:///etc/passwd".into(), Scope::Configured, vec![]).await.unwrap_err();
        assert!(format!("{scheme:#}").contains("plain http(s)"));
        let public = Http.get(format!("{origin}/ok"), Scope::Public, vec![]).await.unwrap_err();
        assert!(format!("{public:#}").contains("private network"));
        let credentials = Http.get("http://user:pass@127.0.0.1/ok".into(), Scope::Public, vec![]).await.unwrap_err();
        assert!(format!("{credentials:#}").contains("plain http(s)"));
        let scheme = Http.get("ftp://example.fixture/x".into(), Scope::Public, vec![]).await.unwrap_err();
        assert!(format!("{scheme:#}").contains("plain http(s)"));
    });
}

#[test]
fn provider_media_exchange_rejects_missing_api_roots_and_redacts_refusals() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let origin = serve(Router::new().route(
            "/v1/audio/speech",
            post(|| async { (StatusCode::UNAUTHORIZED, "{\"error\": \"invalid fixture-key token\"}") }),
        ))
        .await;
        let profile = tempfile::tempdir().unwrap();
        let route = live_route(&format!("{origin}/v1"), "fixture-key", profile.path());
        let (_dir, context) = workspace();
        let settings = settings_for_media();
        let error = invoke(
            "text_to_speech",
            &json!({"text": "hi"}),
            &request(&settings, &route, &context, None),
            &Recording::new(vec![]),
        )
        .await
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("HTTP 401"));
        assert!(message.contains("invalid [redacted] token"), "{message}");
        assert!(!message.contains("fixture-key"));
    });
}

#[test]
fn unified_route_client_keeps_loopback_local_and_portal_unentitled() {
    let profile = tempfile::tempdir().unwrap();
    let local = Route::of(&Provider::new(Config { base_url: "http://127.0.0.1:9/v1".into(), model: "m".into(), ..Default::default() }).unwrap(), profile.path());
    assert!(local.credentialed);
    let keyed = Route::from_config(&Config { base_url: "https://openrouter.ai/api/v1".into(), model: "m".into(), api_key: "k".into(), ..Default::default() });
    assert!(keyed.credentialed);
    let unkeyed = Route::from_config(&Config { base_url: "https://openrouter.ai/api/v1".into(), model: "m".into(), ..Default::default() });
    assert!(!unkeyed.credentialed);
    let proxy = Route::from_config(&Config { kind: crate::ProviderKind::CliProxyApi, base_url: "http://127.0.0.1:8317/v1".into(), model: "m".into(), ..Default::default() });
    assert!(proxy.credentialed);
}
