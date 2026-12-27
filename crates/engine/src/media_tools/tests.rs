use super::route::fixture_route;
use super::*;
use crate::{
    Config,
    provider::{Protocol, Provider},
    settings::ProfileSettings,
};
use anyhow::{Context as _, Result};
use base64::Engine as _;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::Mutex,
};

mod loopback;

pub(super) const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
];
pub(super) const WAV: &[u8] = b"RIFF\x24\0\0\0WAVEfmt ";
pub(super) const MP3: &[u8] = b"ID3\x04\0\0\0\0\0\0fixture";

pub(super) struct Recording {
    replies: Mutex<VecDeque<Reply>>,
    gets: Mutex<Vec<(String, Scope, Vec<(String, String)>)>>,
}

impl Recording {
    pub(super) fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            gets: Mutex::default(),
        }
    }

    pub(super) fn reply(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Reply {
        Reply {
            status,
            content_type: content_type.into(),
            body: body.into(),
        }
    }

    pub(super) fn gets(&self) -> Vec<(String, Scope, Vec<(String, String)>)> {
        self.gets.lock().unwrap().clone()
    }
}

impl Transport for Recording {
    fn get<'a>(
        &'a self,
        url: String,
        scope: Scope,
        headers: Vec<(String, String)>,
    ) -> Pin<Box<dyn Future<Output = Result<Reply>> + Send + 'a>> {
        Box::pin(async move {
            self.gets.lock().unwrap().push((url, scope, headers));
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .context("no fixture reply")
        })
    }
}

pub(super) fn workspace() -> (tempfile::TempDir, Context) {
    let dir = tempfile::tempdir().unwrap();
    let context = Context::new(dir.path()).unwrap();
    (dir, context)
}

pub(super) fn live_provider(base_url: &str, api_key: &str) -> Provider {
    Provider::new(Config {
        base_url: base_url.into(),
        api_key: api_key.into(),
        model: "fixture-model".into(),
        ..Default::default()
    })
    .unwrap()
}

pub(super) fn live_route(base_url: &str, api_key: &str, profile: &std::path::Path) -> Route {
    Route::of(&live_provider(base_url, api_key), profile)
}

pub(super) fn request<'a>(
    settings: &'a ProfileSettings,
    route: &'a Route,
    context: &'a Context,
    plugin: Option<ImagePlugin>,
) -> Request<'a> {
    Request {
        settings,
        route,
        context,
        plugin,
    }
}

pub(super) async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{address}")
}

pub(super) fn route_config(base_url: &str) -> Config {
    Config {
        base_url: base_url.into(),
        model: "fixture-model".into(),
        api_key: "fixture-key".into(),
        ..Default::default()
    }
}

#[test]
fn capabilities_name_the_tools_and_media_delivery() {
    for (name, cap) in [
        ("web_search", Capability::Search),
        ("web_extract", Capability::Extract),
        ("vision_analyze", Capability::Vision),
        ("image_generate", Capability::Image),
        ("text_to_speech", Capability::Speech),
    ] {
        assert_eq!(Capability::of(name), Some(cap));
        assert_eq!(cap.tool(), name);
    }
    assert_eq!(Capability::of("read_file"), None);
    assert_eq!(Capability::Search.as_str(), "web_search");
    assert_eq!(Capability::Extract.as_str(), "web_extract");
    assert_eq!(Capability::Vision.as_str(), "vision");
    assert_eq!(Capability::Image.as_str(), "image_generation");
    assert_eq!(Capability::Speech.as_str(), "speech");
    assert!(delivers_media("image_generate"));
    assert!(delivers_media("text_to_speech"));
    assert!(!delivers_media("web_search"));
    assert!(!delivers_media("vision_analyze"));
    assert!(!delivers_media("read_file"));
}

#[test]
fn every_tool_has_a_static_schema() {
    for name in TOOLS {
        let spec = spec(name).unwrap();
        assert_eq!(spec["type"], "function");
        assert_eq!(spec["function"]["name"], name);
        assert_eq!(spec["function"]["parameters"]["type"], "object");
        assert_eq!(spec["function"]["parameters"]["additionalProperties"], false);
        assert!(spec["function"]["description"].as_str().is_some_and(|d| !d.is_empty()));
    }
    assert!(spec("read_file").is_none());
    assert_eq!(spec("web_search").unwrap()["function"]["parameters"]["required"], json!(["query"]));
    assert_eq!(spec("web_extract").unwrap()["function"]["parameters"]["required"], json!(["url"]));
    assert_eq!(spec("vision_analyze").unwrap()["function"]["parameters"]["required"], json!(["image_url", "question"]));
    assert_eq!(spec("image_generate").unwrap()["function"]["parameters"]["required"], json!(["prompt"]));
    assert_eq!(spec("text_to_speech").unwrap()["function"]["parameters"]["required"], json!(["text"]));
}

#[test]
fn web_routes_publish_disabled_unconfigured_and_available_states() {
    let route = fixture_route("m", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[]);
    let mut settings = ProfileSettings::default();
    assert_eq!(super::report("web_search", &settings, &route, false).unwrap().state, UNCONFIGURED);
    assert_eq!(super::report("web_extract", &settings, &route, false).unwrap().state, UNCONFIGURED);
    settings.web_tools = false;
    settings.web_search_url = "http://search.fixture".into();
    assert_eq!(super::report("web_search", &settings, &route, false).unwrap().state, DISABLED);
    assert_eq!(super::report("web_extract", &settings, &route, false).unwrap().state, DISABLED);
    settings.web_tools = true;
    let search = super::report("web_search", &settings, &route, false).unwrap();
    assert!(search.available());
    assert_eq!(search.provider, "searxng");
    assert_eq!(search.entitlement, "not_required");
    let json = search.to_json();
    assert_eq!(json["state"], AVAILABLE);
    assert_eq!(json["fallback"], "none");
    assert_eq!(json["capability"], "web_search");
    assert_eq!(json["tool"], "web_search");
    let extract = super::report("web_extract", &settings, &route, false).unwrap();
    assert_eq!(extract.provider, "direct-http");
    assert!(extract.available());
}

#[test]
fn vision_route_states_follow_switch_provider_capability_and_credential() {
    let mut settings = ProfileSettings::default();
    let unavailable = fixture_route("m", Protocol::OpenAi, None, None, false, "http://fixture/v1/chat/completions", &[]);
    let unsupported = fixture_route("fixture-model", Protocol::OpenAi, Some(false), None, true, "http://fixture/v1/chat/completions", &[]);
    let available = fixture_route("fixture-model", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[]);
    assert_eq!(super::report("vision_analyze", &settings, &unavailable, false).unwrap().state, UNENTITLED);
    let report = super::report("vision_analyze", &settings, &unsupported, false).unwrap();
    assert_eq!(report.state, UNSUPPORTED);
    let report = super::report("vision_analyze", &settings, &available, false).unwrap();
    assert_eq!(report.state, AVAILABLE);
    assert_eq!(report.entitlement, "entitled");
    assert_eq!(report.provider, "fixture-host");
    assert_eq!(report.model, "fixture-model");
    assert_eq!(report.capability, "vision");
    let empty = fixture_route("m", Protocol::OpenAi, None, None, true, "", &[]);
    assert_eq!(super::report("vision_analyze", &settings, &empty, false).unwrap().state, UNCONFIGURED);
    settings.media_tools = false;
    assert_eq!(super::report("vision_analyze", &settings, &available, false).unwrap().state, DISABLED);
}

#[test]
fn native_media_permissions_are_independent_of_mcp() {
    for enabled in [true, false] {
        let settings = ProfileSettings { media_tools: enabled, web_tools: !enabled, mcp_tools: !enabled, ..Default::default() };
        for name in ["vision_analyze", "text_to_speech"] {
            assert_eq!(settings.tool_enabled(name), enabled, "{name}");
        }
        let settings = ProfileSettings { mcp_tools: enabled, ..settings };
        for name in ["web_search", "web_extract"] {
            assert_eq!(settings.tool_enabled(name), !enabled, "{name}");
        }
    }
}

#[test]
fn image_route_states_follow_plugin_switch_wire_capability_and_model() {
    let mut settings = ProfileSettings::default();
    let route = fixture_route("m", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[]);
    assert_eq!(super::report("image_generate", &settings, &route, false).unwrap().state, DISABLED);
    assert_eq!(super::report("image_generate", &settings, &route, true).unwrap().state, UNCONFIGURED);
    settings.image_model = "fixture-image".into();
    let report = super::report("image_generate", &settings, &route, true).unwrap();
    assert_eq!(report.state, AVAILABLE);
    assert_eq!(report.model, "fixture-image");
    assert_eq!(report.capability, "image_generation");
    assert_eq!(report.entitlement, "entitled");
    settings.image_generation = false;
    assert_eq!(super::report("image_generate", &settings, &route, true).unwrap().state, DISABLED);
    assert!(!settings.tool_enabled("image_generate"));
    assert!(settings.tool_enabled("vision_analyze") && settings.tool_enabled("text_to_speech"));
    settings.image_generation = true;
    // A catalog row that denies image output refuses the model.
    let denied = fixture_route("m", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[("fixture-image", Some(false))]);
    assert_eq!(super::report("image_generate", &settings, &denied, true).unwrap().state, UNCONFIGURED);
    // The selected model is used when the catalog advertises image output.
    settings.image_model.clear();
    let capable = fixture_route("image-chat", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[("image-chat", Some(true))]);
    let report = super::report("image_generate", &settings, &capable, true).unwrap();
    assert_eq!(report.state, AVAILABLE);
    assert_eq!(report.model, "image-chat");
    // A text-only or unknown selected model without image_model is unconfigured.
    assert_eq!(super::report("image_generate", &settings, &route, true).unwrap().state, UNCONFIGURED);
    let anthropic = fixture_route("m", Protocol::Anthropic, None, None, true, "http://fixture/v1/messages", &[]);
    settings.image_model = "fixture-image".into();
    assert_eq!(super::report("image_generate", &settings, &anthropic, true).unwrap().state, UNSUPPORTED);
    let unpaid = fixture_route("m", Protocol::OpenAi, None, None, false, "http://fixture/v1/chat/completions", &[]);
    assert_eq!(super::report("image_generate", &settings, &unpaid, true).unwrap().state, UNENTITLED);
    let empty = fixture_route("m", Protocol::OpenAi, None, None, true, "", &[]);
    assert_eq!(super::report("image_generate", &settings, &empty, true).unwrap().state, UNCONFIGURED);
    settings.media_tools = false;
    assert_eq!(super::report("image_generate", &settings, &route, true).unwrap().state, DISABLED);
}

#[test]
fn speech_route_states_follow_model_wire_and_route() {
    let mut settings = ProfileSettings::default();
    let route = fixture_route("m", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[]);
    assert_eq!(super::report("text_to_speech", &settings, &route, false).unwrap().state, UNCONFIGURED);
    settings.speech_model = "tts-fixture".into();
    let report = super::report("text_to_speech", &settings, &route, false).unwrap();
    assert_eq!(report.state, AVAILABLE);
    assert_eq!(report.model, "tts-fixture");
    assert_eq!(report.provider, "fixture-host");
    assert_eq!(report.capability, "speech");
    let anthropic = fixture_route("m", Protocol::Anthropic, None, None, true, "http://fixture/v1/messages", &[]);
    assert_eq!(super::report("text_to_speech", &settings, &anthropic, false).unwrap().state, UNSUPPORTED);
    let unpaid = fixture_route("m", Protocol::OpenAi, None, None, false, "http://fixture/v1/chat/completions", &[]);
    assert_eq!(super::report("text_to_speech", &settings, &unpaid, false).unwrap().state, UNENTITLED);
    settings.media_tools = false;
    assert_eq!(super::report("text_to_speech", &settings, &route, false).unwrap().state, DISABLED);
}

#[test]
fn advertised_lists_only_available_routes_and_reports_every_tool() {
    let route = fixture_route("image-chat", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[("image-chat", Some(true))]);
    let mut settings = ProfileSettings::default();
    settings.web_search_url = "http://search.fixture".into();
    settings.image_model = "image-fixture".into();
    settings.speech_model = "tts-fixture".into();
    let all = reports(&settings, &route, true);
    assert_eq!(all.len(), 5);
    assert_eq!(all.iter().map(|r| r.tool).collect::<Vec<_>>(), TOOLS);
    let names = |settings: &ProfileSettings, plugin: bool| -> Vec<&'static str> {
        advertised(settings, &route, plugin)
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str())
            .map(|name| TOOLS.iter().find(|tool| **tool == name).copied().unwrap())
            .collect()
    };
    assert_eq!(names(&settings, true), TOOLS.to_vec());
    assert_eq!(names(&settings, false), vec!["web_search", "web_extract", "vision_analyze", "text_to_speech"]);
    settings.web_tools = false;
    settings.media_tools = false;
    assert!(names(&settings, true).is_empty());
    assert!(!available("web_search", &settings, &route, true));
    assert_eq!(super::report("unknown", &settings, &route, true), None);
}

#[test]
fn image_model_prefers_an_explicit_model_and_accepts_unknown_rows() {
    let route = fixture_route("chat", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[("chat", Some(true)), ("denied", Some(false))]);
    let mut settings = ProfileSettings::default();
    assert_eq!(route.image_model(&settings).as_deref(), Some("chat"));
    settings.image_model = "other-image".into();
    assert_eq!(route.image_model(&settings).as_deref(), Some("other-image"));
    settings.image_model = "denied".into();
    assert_eq!(route.image_model(&settings), None);
}

#[test]
fn route_capture_records_endpoint_protocol_and_credentials() {
    let profile = tempfile::tempdir().unwrap();
    let route = live_route("http://127.0.0.1:9/v1/messages", "secret-token", profile.path());
    assert_eq!(route.endpoint, "http://127.0.0.1:9/v1/messages");
    assert_eq!(route.protocol(), Protocol::Anthropic);
    assert_eq!(route.model, "fixture-model");
    assert_eq!(route.host, "127.0.0.1");
    assert!(route.credentialed);
    assert!(route.client.is_some());

    let unresolved = Route::unresolved(&Config { base_url: "http://127.0.0.1:9/v1".into(), model: "m".into(), ..Default::default() });
    assert!(!unresolved.credentialed);
    assert!(unresolved.client.is_none());
    assert_eq!(unresolved.protocol(), Protocol::OpenAi);

    let listing = Route::from_config(&route_config("http://127.0.0.1:9/v1"));
    assert!(listing.client.is_none());
    assert!(listing.credentialed, "a loopback route needs no key");
    let invalid = Route::from_config(&Config { base_url: "http://127.0.0.1:9/v1".into(), model: String::new(), ..Default::default() });
    assert_eq!(invalid.endpoint, "http://127.0.0.1:9/v1");
    assert_eq!(invalid.host, "127.0.0.1");
    let portal = Route::from_config(&Config { base_url: "https://inference-api.nousresearch.com/v1".into(), model: "nous/fixture".into(), ..Default::default() });
    assert!(!portal.credentialed || crate::portal::is_available());
    let codex = Route::from_config(&Config {
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        model: "gpt-5.5".into(),
        api_key: String::new(),
        ..Default::default()
    });
    assert!(codex.credentialed, "a managed account does not require a separate Portal login");
}

#[test]
fn a_waited_approval_refuses_changed_route_settings() {
    let profile = tempfile::tempdir().unwrap();
    let route = live_route("http://127.0.0.1:9/v1", "key", profile.path());
    let base = ProfileSettings::default();
    let mut edit = base.clone();
    edit.web_tools = false;
    assert!(route_changed(&base, &edit, &route, profile.path()));
    let mut edit = base.clone();
    edit.web_search_url = "http://other.fixture".into();
    assert!(route_changed(&base, &edit, &route, profile.path()));
    let mut edit = base.clone();
    edit.media_tools = false;
    assert!(route_changed(&base, &edit, &route, profile.path()));
    let mut edit = base.clone();
    edit.image_generation = false;
    assert!(route_changed(&base, &edit, &route, profile.path()));
    let mut edit = base.clone();
    edit.image_model = "image".into();
    assert!(route_changed(&base, &edit, &route, profile.path()));
    let mut edit = base.clone();
    edit.speech_model = "speech".into();
    assert!(route_changed(&base, &edit, &route, profile.path()));
    let mut edit = base.clone();
    edit.speech_voice = "voice".into();
    assert!(route_changed(&base, &edit, &route, profile.path()));
    let mut edit = base.clone();
    edit.file_tools = false;
    assert!(route_changed(&base, &edit, &route, profile.path()));
    assert!(!route_changed(&base, &base, &route, profile.path()));

    // A provider record written during approval changes the recorded destination.
    let store = crate::credentials::EndpointStore::open(&profile.path().join("providers")).unwrap();
    store
        .save(Some("active"), "Remote provider", &route_config("http://127.0.0.1:10/v1"))
        .unwrap();
    assert!(route_changed(&base, &base, &route, profile.path()));
}

#[test]
fn an_unsupported_tool_name_is_refused() {
    let settings = ProfileSettings::default();
    let route = fixture_route("m", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[]);
    let (_dir, context) = workspace();
    let error = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(invoke("read_file", &json!({}), &request(&settings, &route, &context, None), &Http))
        .unwrap_err();
    assert!(format!("{error:#}").contains("not a web or media tool"));
}

#[test]
fn search_returns_cited_results_and_escapes_the_query() {
    let (_dir, context) = workspace();
    let route = fixture_route("m", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[]);
    let settings = ProfileSettings { web_search_url: "http://search.fixture/base".into(), ..Default::default() };
    let body = json!({"results": [
        {"title": "First", "url": "https://example.fixture/one", "content": "  one excerpt  "},
        {"title": "", "url": "https://example.fixture/two"},
        {"title": "No link"},
        {"title": "Blank link", "url": "  "},
    ]});
    let transport = Recording::new(vec![Recording::reply(200, "application/json", body.to_string())]);
    let value = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
        invoke("web_search", &json!({"query": "mercury rewrite", "limit": 2}), &request(&settings, &route, &context, None), &transport),
    ).unwrap();
    assert_eq!(value["provider"], "searxng");
    assert_eq!(value["count"], 2);
    assert_eq!(value["citations"], json!(["https://example.fixture/one", "https://example.fixture/two"]));
    assert_eq!(value["results"][0]["excerpt"], "one excerpt");
    assert_eq!(value["results"][1]["title"], "https://example.fixture/two");
    assert!(value["summary"].as_str().unwrap().contains("1. First — https://example.fixture/one"));
    let gets = transport.gets();
    assert_eq!(gets.len(), 1);
    assert_eq!(gets[0].1, Scope::Configured);
    let url = reqwest::Url::parse(&gets[0].0).unwrap();
    assert_eq!(url.path(), "/base/search");
    assert_eq!(url.query_pairs().find(|(k, _)| k == "q").unwrap().1, "mercury rewrite");
    assert_eq!(url.query_pairs().find(|(k, _)| k == "format").unwrap().1, "json");
}

#[test]
fn search_clamps_the_limit_and_reports_provider_failures() {
    let (_dir, context) = workspace();
    let route = fixture_route("m", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[]);
    let settings = ProfileSettings { web_search_url: "http://search.fixture/".into(), ..Default::default() };
    let results: Vec<Value> = (1..=12).map(|n| json!({"title": format!("T{n}"), "url": format!("https://example.fixture/{n}"), "content": "x"})).collect();
    let body = json!({"results": results});
    let transport = Recording::new(vec![Recording::reply(200, "application/json", body.to_string())]);
    let value = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
        invoke("web_search", &json!({"query": "q", "limit": 99}), &request(&settings, &route, &context, None), &transport),
    ).unwrap();
    assert_eq!(value["count"], 10);
    let transport = Recording::new(vec![Recording::reply(200, "application/json", body.to_string())]);
    let value = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
        invoke("web_search", &json!({"query": "q", "limit": 0}), &request(&settings, &route, &context, None), &transport),
    ).unwrap();
    assert_eq!(value["count"], 1);

    let run = |transport: &Recording, args: Value| {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
            invoke("web_search", &args, &request(&settings, &route, &context, None), transport),
        )
    };
    let denied = run(&Recording::new(vec![Recording::reply(503, "text/plain", "busy")]), json!({"query": "q"})).unwrap_err();
    assert!(format!("{denied:#}").contains("HTTP 503"));
    let not_json = run(&Recording::new(vec![Recording::reply(200, "text/html", "<html>")]), json!({"query": "q"})).unwrap_err();
    assert!(format!("{not_json:#}").contains("did not answer JSON"));
    let empty = run(&Recording::new(vec![Recording::reply(200, "application/json", "{\"results\":[]}")]), json!({"query": "q"})).unwrap_err();
    assert!(format!("{empty:#}").contains("no results"));
    let missing = run(&Recording::new(vec![]), json!({})).unwrap_err();
    assert!(format!("{missing:#}").contains("query is required"));
    let long = run(&Recording::new(vec![]), json!({"query": "x".repeat(501)})).unwrap_err();
    assert!(format!("{long:#}").contains("longer than 500"));
}

#[test]
fn extract_reads_html_as_text_with_its_source() {
    let (_dir, context) = workspace();
    let route = fixture_route("m", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[]);
    let settings = ProfileSettings { web_search_url: "http://search.fixture".into(), ..Default::default() };
    let html = "<html><head><title>Mercury Notes</title><script>secret()</script></head><body><h1>Notes</h1><p>Native &amp; fast</p></body></html>";
    let transport = Recording::new(vec![Recording::reply(200, "text/html; charset=utf-8", html)]);
    let value = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
        invoke("web_extract", &json!({"url": "https://example.fixture/page"}), &request(&settings, &route, &context, None), &transport),
    ).unwrap();
    assert_eq!(value["title"], "Mercury Notes");
    assert_eq!(value["citations"], json!(["https://example.fixture/page"]));
    let content = value["content"].as_str().unwrap();
    assert!(content.contains("Notes"));
    assert!(content.contains("Native & fast"));
    assert!(!content.contains("secret"));
    assert_eq!(value["content_type"], "text/html");
    let gets = transport.gets();
    assert_eq!(gets[0].1, Scope::Public);
    assert_eq!(gets[0].0, "https://example.fixture/page");
    assert_eq!(gets[0].2[0].0, "accept");
}

#[test]
fn extract_reads_plain_text_truncates_and_refuses_non_text() {
    let (_dir, context) = workspace();
    let route = fixture_route("m", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[]);
    let settings = ProfileSettings { web_search_url: "http://search.fixture".into(), ..Default::default() };
    let run = |transport: &Recording, args: Value| {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
            invoke("web_extract", &args, &request(&settings, &route, &context, None), transport),
        )
    };
    let exact = "a".repeat(60_000);
    let transport = Recording::new(vec![Recording::reply(200, "text/plain", exact.clone())]);
    let page = run(&transport, json!({"url": "https://example.fixture/exact"})).unwrap();
    assert_eq!(page["content"], exact);
    let prefix = "a".repeat(59_999);
    let long = format!("{prefix}界 more");
    let transport = Recording::new(vec![Recording::reply(200, "text/plain", long)]);
    let value = run(&transport, json!({"url": "https://example.fixture/plain"})).unwrap();
    assert_eq!(value["title"], "https://example.fixture/plain");
    assert_eq!(value["content"], format!("{prefix}\n… (truncated)"));
    let binary = run(&Recording::new(vec![Recording::reply(200, "image/png", PNG.to_vec())]), json!({"url": "https://example.fixture/image.png"})).unwrap_err();
    assert!(format!("{binary:#}").contains("HTML and text"));
    let http = run(&Recording::new(vec![Recording::reply(404, "text/html", "missing")]), json!({"url": "https://example.fixture/missing"})).unwrap_err();
    assert!(format!("{http:#}").contains("HTTP 404"));
    let blank = run(&Recording::new(vec![Recording::reply(200, "text/plain", "  \n ")]), json!({"url": "https://example.fixture/blank"})).unwrap_err();
    assert!(format!("{blank:#}").contains("no readable text"));
    let scheme = run(&Recording::new(vec![]), json!({"url": "file:///etc/passwd"})).unwrap_err();
    assert!(format!("{scheme:#}").contains("http(s) links only"));
}

#[test]
fn extract_prefers_a_content_type_and_sniffs_html_bodies() {
    let (_dir, context) = workspace();
    let route = fixture_route("m", Protocol::OpenAi, None, None, true, "http://fixture/v1/chat/completions", &[]);
    let settings = ProfileSettings { web_search_url: "http://search.fixture".into(), ..Default::default() };
    let transport = Recording::new(vec![Recording::reply(200, "", "<title>Sniffed</title><p>body</p>")]);
    let value = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
        invoke("web_extract", &json!({"url": "https://example.fixture/page"}), &request(&settings, &route, &context, None), &transport),
    ).unwrap();
    assert_eq!(value["title"], "Sniffed");
    assert!(value["content"].as_str().unwrap().contains("body"));
    let transport = Recording::new(vec![Recording::reply(200, "text/html", "<html><body><p>no title</p></body></html>")]);
    let value = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
        invoke("web_extract", &json!({"url": "https://example.fixture/page"}), &request(&settings, &route, &context, None), &transport),
    ).unwrap();
    assert_eq!(value["title"], "https://example.fixture/page");
}
