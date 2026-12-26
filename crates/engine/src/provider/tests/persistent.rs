use super::*;
use std::sync::atomic::AtomicI64;
use crate::provider::responses_reasoning::{
    self, check_input_deadline, enable_persistent, expired_message, is_timing, turn_deadline, parse_deadline,
    persistent_model, persistent_reasoning, timing_item, timing_items,
};

const DEADLINE: &str = "2026-12-20 12:00:00 UTC";
const NEXT_DEADLINE: &str = "2026-12-21 12:00:00 UTC";

fn persistent_config(base: &str, key: &str, model: &str) -> Config {
    Config { base_url: base.into(), model: model.into(), api_key: key.into(), ..Default::default() }
}

fn options(effort: &str) -> crate::models::GenerationOptions {
    crate::models::GenerationOptions { reasoning_effort: Some(effort.into()), ..Default::default() }
}

fn provider_at(base: &str, effort: &str) -> Provider {
    let mut provider = Provider::new_with_options(persistent_config(base, "fixture-key", "gpt-6.3-astra"), options(effort)).unwrap();
    // Model the sign-in retained by renewing() without ever sending a request outside loopback.
    provider.unresolved = Some(persistent_config("https://chatgpt.com/backend-api/codex", "", "gpt-6.3-astra"));
    provider.protocol = Protocol::Responses;
    provider.endpoint = format!("{base}/responses").parse().unwrap();
    provider
}

fn tools() -> Vec<Value> {
    vec![json!({"type":"function","function":{"name":"read_file","description":"Read a file","parameters":{"type":"object"}}})]
}

fn json_sse(value: &Value) -> Response {
    Response::builder().header("content-type", "text/event-stream")
        .body(Body::from(format!("data: {value}\n\n"))).unwrap()
}

fn completed(output: Vec<Value>) -> Response {
    json_sse(&json!({"type":"response.completed","response":{"output":output}}))
}

fn timing_output(deadline: &str) -> Vec<Value> {
    vec![
        json!({"type":"reasoning_deadline","id":"rd_1","deadline":deadline,"reason":"activated","extra":"ignored"}),
        json!({"type":"current_time_reminder","id":"ctr_1","current_time":"2026-12-19 12:00:00 UTC"}),
        json!({"type":"reasoning","id":"rs_1","encrypted_content":"enc-1","summary":[]}),
        json!({"type":"clock_call","id":"cc_1","call_id":"call_clock","status":"completed"}),
        json!({"type":"clock_call_output","id":"cco_1","call_id":"call_clock","output":"2026-12-19 12:20:00 UTC","status":"completed"}),
    ]
}

fn timing_types_in(input: &Value) -> Vec<&Value> {
    input.as_array().unwrap().iter().filter(|item| is_timing(item)).collect()
}

fn conversation(continuation: Option<crate::history::ProviderContinuation>, tool: bool) -> crate::History {
    let entries = vec![
        Entry::Assistant { text: String::new(), calls: vec![ToolCall { id: "call_lookup".into(), name: "read_file".into(), arguments: "{}".into() }], continuation },
        Entry::Tool { id: "call_lookup".into(), name: "read_file".into(), approved: true, result: "ok".into(), content: None },
    ];
    let mut entries = entries;
    if !tool { entries.pop(); }
    serde_json::from_value(json!({"version":1,"turns":[{"prompt":"Hello","model":"gpt-6.3-astra",
        "status":{"state":"complete"},"entries":entries}]})).unwrap()
}

#[test]
fn persistent_timing_items_keep_required_ids_and_whitelist_fields() {
    let full = vec![
        json!({"type":"reasoning_deadline","id":"rd_1","deadline":DEADLINE,"reason":"activated","extra":"x"}),
        json!({"type":"current_time_reminder","id":"ctr_1","current_time":"2026-12-19 12:00:00 UTC"}),
        json!({"type":"clock_call","id":"cc_1","call_id":"clock-1","status":"completed"}),
        json!({"type":"clock_call_output","id":"cco_1","call_id":"clock-1","output":"now","status":"completed"}),
    ];
    let cleaned = timing_items(&full);
    assert_eq!(cleaned.len(), 4);
    assert_eq!(cleaned[0], json!({"type":"reasoning_deadline","id":"rd_1","deadline":DEADLINE,"reason":"activated"}));
    assert_eq!(cleaned[1], full[1]);
    assert_eq!(cleaned[2], full[2]);
    assert_eq!(cleaned[3], full[3]);
    assert!(is_timing(&full[0]) && is_timing(&full[1]) && is_timing(&full[2]) && is_timing(&full[3]));
    assert!(!is_timing(&json!({"type":"reasoning","encrypted_content":"x"})));
    assert!(!is_timing(&json!(null)));
    for (item, required) in [
        (full[0].clone(), &["id", "deadline"] as &[&str]),
        (full[1].clone(), &["id", "current_time"]),
        (full[2].clone(), &["id", "call_id"]),
        (full[3].clone(), &["id", "call_id"]),
    ] {
        assert!(timing_item(&item).is_some());
        for field in required {
            let mut missing = item.clone();
            missing.as_object_mut().unwrap().remove(*field);
            assert!(timing_item(&missing).is_none(), "missing {field}");
            let mut empty = item.clone();
            empty[*field] = json!("");
            assert!(timing_item(&empty).is_none(), "empty {field}");
        }
    }
    assert!(timing_item(&json!({"type":"unknown","id":"x"})).is_none());
    let optional = timing_item(&json!({"type":"reasoning_deadline","id":"rd","deadline":DEADLINE,"reason":7})).unwrap();
    assert_eq!(optional, json!({"type":"reasoning_deadline","id":"rd","deadline":DEADLINE}));
}

#[test]
fn persistent_mode_is_limited_to_astra_mount_aliases() {
    for model in ["gpt-6.3-astra", "GPT-6.3-Astra", "openai/gpt-6.3-astra", "gpt-6.3-astra-900k", "vendor/gpt-6.3-astra-900k"] {
        assert!(persistent_model(model), "{model}");
    }
    for model in ["gpt-6.2-astra", "gpt-6.3-astra-900", "gpt-6.3-sol", ""] {
        assert!(!persistent_model(model), "{model}");
    }
}

#[test]
fn deadlines_parse_absolute_utc_and_expire_at_the_cutoff() {
    let rfc = parse_deadline("2026-12-20T12:00:00Z").unwrap();
    assert_eq!(parse_deadline(DEADLINE), Some(rfc));
    assert_eq!(parse_deadline("2026-12-20T14:00:00+02:00"), Some(rfc));
    assert!(parse_deadline("not a deadline").is_none());
    let input = json!([
        {"type":"message","role":"user","content":"x"},
        {"type":"reasoning_deadline","id":"new","deadline":DEADLINE}
    ]);
    assert_eq!(turn_deadline(input.as_array().unwrap()), Some(rfc));
    assert!(check_input_deadline(&input, rfc - 1).is_ok());
    assert!(check_input_deadline(&input, rfc).is_err());
    assert!(check_input_deadline(&input, rfc + 1).is_err());
    assert!(check_input_deadline(&json!("not an array"), rfc).is_ok());
    assert!(check_input_deadline(&json!([]), rfc).is_ok());
    for later in [NEXT_DEADLINE, "unreadable"] {
        let mut replay = input.clone();
        replay.as_array_mut().unwrap().extend([
            json!({"type":"function_call_output","call_id":"lookup","output":"ok"}),
            json!({"type":"message","role":"user","content":"steer"}),
            json!({"type":"reasoning_deadline","id":"next","deadline":later}),
        ]);
        assert_eq!(turn_deadline(replay.as_array().unwrap()), Some(rfc));
        assert!(check_input_deadline(&replay, rfc).is_err());
    }
    let shorter = json!([
        {"type":"reasoning_deadline","id":"original","deadline":NEXT_DEADLINE},
        {"type":"reasoning_deadline","id":"tighter","deadline":DEADLINE}
    ]);
    assert!(check_input_deadline(&shorter, rfc - 1).is_ok());
    assert!(check_input_deadline(&shorter, rfc).is_err());
    let unreadable = json!([{"type":"reasoning_deadline","id":"new","deadline":"later"}]);
    assert_eq!(turn_deadline(unreadable.as_array().unwrap()), None);
    assert!(check_input_deadline(&unreadable, rfc).is_ok());
}

#[test]
fn persistent_body_omits_fixed_effort_and_adds_the_hosted_clock_once() {
    let existing = json!({"tools":[{"type":"function","name":"read_file"},{"type":"clock"}]});
    let mut body = existing.clone();
    enable_persistent(&mut body).unwrap();
    assert_eq!(body["reasoning"], persistent_reasoning());
    assert_eq!(body["reasoning"]["experimental"]["persistent"]["deadline"], "24h");
    assert_eq!(body["reasoning"]["summary"], "auto");
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["parallel_tool_calls"], true);
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["tools"], existing["tools"], "an existing hosted clock is not duplicated");
    let mut fresh = json!({"tools":[{"type":"function","name":"read_file"}]});
    enable_persistent(&mut fresh).unwrap();
    assert_eq!(fresh["tools"].as_array().unwrap().last().unwrap(), &json!({"type":"clock"}));
    assert!(enable_persistent(&mut json!({"input":[]})).is_err());
}

#[test]
fn timing_parts_replay_only_when_the_request_opts_in() {
    let saved = responses_reasoning::capture("route", timing_output(DEADLINE)).unwrap();
    assert_eq!(saved.parts.len(), 5, "timing items are captured even without text");
    let mut message = json!({"role":"assistant","content":"Answer"});
    responses_reasoning::attach(&mut message, &saved.parts, true, false);
    let mut replay = Vec::new();
    responses_reasoning::append_assistant(&mut replay, &message);
    assert!(replay.iter().all(|item| !is_timing(item)), "a finished turn drops timing items");
    let mut message = json!({"role":"assistant","content":"Answer"});
    responses_reasoning::attach(&mut message, &saved.parts, true, true);
    let mut stripped = message.clone();
    responses_reasoning::strip_timing_replay(std::slice::from_mut(&mut stripped));
    let mut replay = Vec::new();
    responses_reasoning::append_assistant(&mut replay, &stripped);
    assert!(replay.iter().all(|item| !is_timing(item)), "a non-persistent request drops timing items");
    assert!(replay.iter().any(|item| item["type"] == "reasoning"));
    let mut replay = Vec::new();
    responses_reasoning::append_assistant(&mut replay, &message);
    assert_eq!(replay.iter().filter(|item| is_timing(item)).count(), 4);
    assert_eq!(replay[0]["type"], "reasoning_deadline");
    assert_eq!(replay[0]["id"], "rd_1");
    assert_eq!(replay[0]["deadline"], DEADLINE);
}

#[tokio::test]
async fn persistent_turn_replays_required_timing_ids_and_original_deadline() {
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = requests.clone();
    let router = Router::new().route("/responses", post(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move {
            let index = { let mut log = seen.lock().unwrap(); log.push(body); log.len() - 1 };
            match index {
                0 => {
                    let mut out = timing_output(DEADLINE);
                    out.push(json!({"type":"function_call","call_id":"call_lookup","name":"read_file","arguments":"{}"}));
                    completed(out)
                }
                1 => (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response(),
                _ => completed(vec![json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Finished."}]})]),
            }
        }
    }));
    let (base, server) = serve(router).await;
    let clock = Arc::new(AtomicI64::new(parse_deadline(DEADLINE).unwrap() - 60));
    let provider = provider_at(&base, "persistent").with_clock(crate::provider::test_clock(clock));
    let route = provider.continuation_route().unwrap();
    let mut text = String::new();
    let root = provider.stream_with_replay(user_messages(), &tools(), Some(&route), false, |delta| {
        text.push_str(delta); Ok(())
    }).await.unwrap();
    assert_eq!(root.calls.len(), 1);
    let history = conversation(root.continuation.clone(), true);
    let directory = tempfile::tempdir().unwrap();
    let (store, _) = crate::history::Store::open(directory.path()).unwrap();
    store.save(&history).unwrap();
    drop(store);
    let (_, reopened) = crate::history::Store::open(directory.path()).unwrap();
    let messages = conversation_messages(&reopened, directory.path(), Some(&route)).unwrap();
    let output = provider.stream_with_replay(messages, &tools(), Some(&route), false, |delta| {
        text.push_str(delta); Ok(())
    }).await.unwrap();
    assert_eq!(text, "Finished.");
    assert!(output.calls.is_empty());
    server.abort();
    let log = requests.lock().unwrap();
    assert_eq!(log.len(), 3);
    for body in log.iter() {
        assert_eq!(body["store"], false);
        assert_eq!(body["reasoning"], json!({"experimental":{"persistent":{"deadline":"24h"}},"summary":"auto"}));
        assert!(body["reasoning"].get("effort").is_none());
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert!(body["tools"].as_array().unwrap().iter().any(|tool| tool["type"] == "clock"));
    }
    assert!(timing_types_in(&log[0]["input"]).is_empty());
    assert_eq!(log[1], log[2], "a transient retry resends the same timing state");
    let kinds: Vec<_> = log[1]["input"].as_array().unwrap().iter().map(|item| item["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["message","reasoning_deadline","current_time_reminder","reasoning","clock_call","clock_call_output","function_call","function_call_output"], "input={}", log[1]["input"]);
    for body in &log[1..] {
        let timing = timing_types_in(&body["input"]);
        assert_eq!(timing.iter().map(|item| item["id"].as_str().unwrap()).collect::<Vec<_>>(), ["rd_1","ctr_1","cc_1","cco_1"]);
        assert_eq!(timing[0]["deadline"], DEADLINE);
        assert_eq!(timing[0]["reason"], "activated");
        assert_eq!(timing[2]["call_id"], timing[3]["call_id"]);
        assert_eq!(timing[3]["output"], "2026-12-19 12:20:00 UTC");
    }
}

#[tokio::test]
async fn an_expired_continuation_stops_through_the_722_error_without_sending() {
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let router = Router::new().route("/responses", post(move || {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            let mut out = timing_output(DEADLINE);
            out.push(json!({"type":"reasoning_deadline","id":"rd_later","deadline":NEXT_DEADLINE}));
            out.push(json!({"type":"function_call","call_id":"call_lookup","name":"read_file","arguments":"{}"}));
            completed(out)
        }
    }));
    let (base, server) = serve(router).await;
    let clock = Arc::new(AtomicI64::new(parse_deadline(DEADLINE).unwrap() - 60));
    let provider = provider_at(&base, "persistent").with_clock(crate::provider::test_clock(clock.clone()));
    let route = provider.continuation_route().unwrap();
    let root = provider.stream_with_replay(user_messages(), &tools(), Some(&route), false, |_| Ok(())).await.unwrap();
    let history = conversation(root.continuation, true);
    let directory = tempfile::tempdir().unwrap();
    let messages = conversation_messages(&history, directory.path(), Some(&route)).unwrap();
    clock.store(parse_deadline(DEADLINE).unwrap(), Ordering::SeqCst);
    let error = provider.stream_with_replay(messages, &tools(), Some(&route), false, |_| Ok(())).await.err().expect("expected an error");
    server.abort();
    assert!(error.to_string().contains(&expired_message()), "{error}");
    assert!(!can_fallback(&error));
    assert_eq!(requests.load(Ordering::SeqCst), 1, "the expired continuation never reaches the provider");
}

#[tokio::test]
async fn an_expired_retry_neither_resends_nor_gains_time() {
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let clock = Arc::new(AtomicI64::new(parse_deadline(DEADLINE).unwrap() - 60));
    let ticking = clock.clone();
    let router = Router::new().route("/responses", post(move || {
        let seen = seen.clone();
        let ticking = ticking.clone();
        async move {
            let index = seen.fetch_add(1, Ordering::SeqCst);
            if index == 0 {
                let mut out = timing_output(DEADLINE);
                out.push(json!({"type":"function_call","call_id":"call_lookup","name":"read_file","arguments":"{}"}));
                completed(out)
            } else {
                ticking.store(parse_deadline(DEADLINE).unwrap() + 1, Ordering::SeqCst);
                (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response()
            }
        }
    }));
    let (base, server) = serve(router).await;
    let provider = provider_at(&base, "persistent").with_clock(crate::provider::test_clock(clock));
    let route = provider.continuation_route().unwrap();
    let root = provider.stream_with_replay(user_messages(), &tools(), Some(&route), false, |_| Ok(())).await.unwrap();
    let history = conversation(root.continuation, true);
    let directory = tempfile::tempdir().unwrap();
    let messages = conversation_messages(&history, directory.path(), Some(&route)).unwrap();
    let error = provider.stream_with_replay(messages, &tools(), Some(&route), false, |_| Ok(())).await.err().expect("expected an error");
    server.abort();
    assert!(error.to_string().contains(&expired_message()), "{error}");
    assert!(!can_fallback(&error));
    assert_eq!(requests.load(Ordering::SeqCst), 2, "the transient retry is not sent after the cutoff");
}

#[tokio::test]
async fn persistent_encrypted_item_rejection_preserves_timing_and_checks_the_retry_cutoff() {
    for expires in [false, true] {
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = requests.clone();
        let cutoff = parse_deadline(DEADLINE).unwrap();
        let clock = Arc::new(AtomicI64::new(cutoff - 1));
        let ticking = clock.clone();
        let router = Router::new().route("/responses", post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            let ticking = ticking.clone();
            async move {
                let mut log = seen.lock().unwrap();
                log.push(body);
                if log.len() == 1 {
                    if expires { ticking.store(cutoff, Ordering::SeqCst); }
                    return (StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"Invalid encrypted_content"}}))).into_response();
                }
                completed(vec![json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]})])
            }
        }));
        let (base, server) = serve(router).await;
        let provider = provider_at(&base, "persistent").with_clock(crate::provider::test_clock(clock));
        let route = provider.continuation_route().unwrap();
        let saved = responses_reasoning::capture(&route, timing_output(DEADLINE));
        let messages = conversation_messages(&conversation(saved, true), std::path::Path::new("."), Some(&route)).unwrap();
        let result = provider.stream_with_replay(messages, &tools(), Some(&route), false, |_| Ok(())).await;
        server.abort();
        let log = requests.lock().unwrap();
        if expires {
            let error = result.err().expect("expired retry");
            assert!(error.to_string().contains(&expired_message()), "{error}");
            assert!(!can_fallback(&error));
            assert_eq!(log.len(), 1);
        } else {
            assert!(result.unwrap().rejected_reasoning);
            assert_eq!(log.len(), 2);
            let mut expected = log[0].clone();
            expected["input"].as_array_mut().unwrap().retain(|item| item["type"] != "reasoning");
            assert_eq!(log[1], expected, "only the rejected opaque item should be removed");
        }
    }
}

#[tokio::test]
async fn persistent_checkpoint_refit_preserves_the_deadline_only_on_the_same_route() {
    use crate::provider::RefitRequired::{CredentialChanged, Rejected, Unavailable};
    let profile = tempfile::tempdir().unwrap();
    let mut session = crate::Session::open(profile.path()).unwrap();
    let (events, _rx) = async_channel::unbounded();
    for (reason, effort, changed_route, keep) in [
        (Rejected, "persistent", false, true),
        (Unavailable, "persistent", false, true),
        (CredentialChanged, "persistent", false, false),
        (Unavailable, "persistent", true, false),
        (Rejected, "high", false, false),
    ] {
        let mut provider = provider_at("http://127.0.0.1:9", effort);
        let mut route = if changed_route { Some("previous-account".into()) } else { provider.continuation_route() };
        let saved = responses_reasoning::capture(route.as_deref().unwrap(), timing_output(DEADLINE));
        let mut messages = conversation_messages(&conversation(saved, true), profile.path(), route.as_deref()).unwrap();
        session.refit_checkpoint(reason, &mut route, 0, &mut provider, &mut messages, &tools(), 96_000, &events, true).await.unwrap();
        let body = provider.stream_body(&messages, &tools()).unwrap();
        assert!(body["input"].as_array().unwrap().iter().all(|item| item["type"] != "reasoning"));
        let timing = timing_types_in(&body["input"]);
        if keep {
            assert_eq!(route, provider.continuation_route());
            assert_eq!(timing.len(), 4);
            assert_eq!(timing[0]["deadline"], DEADLINE);
        } else {
            assert!(route.is_none() && timing.is_empty());
        }
    }
}

#[tokio::test]
async fn an_expired_continuation_reply_uses_the_terminal_722_path() {
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let router = Router::new().route("/responses", post(move || {
        let seen = seen.clone();
        async move {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                let mut out = timing_output(DEADLINE);
                out.push(json!({"type":"function_call","call_id":"call_lookup","name":"read_file","arguments":"{}"}));
                completed(out)
            } else {
                (StatusCode::BAD_REQUEST, Json(json!({"error":{"code":"reasoning_deadline_exceeded","message":"deadline"}}))).into_response()
            }
        }
    }));
    let (base, server) = serve(router).await;
    let clock = Arc::new(AtomicI64::new(parse_deadline(DEADLINE).unwrap() - 60));
    let provider = provider_at(&base, "persistent").with_clock(crate::provider::test_clock(clock));
    let route = provider.continuation_route().unwrap();
    let root = provider.stream_with_replay(user_messages(), &tools(), Some(&route), false, |_| Ok(())).await.unwrap();
    let history = conversation(root.continuation, true);
    let directory = tempfile::tempdir().unwrap();
    let messages = conversation_messages(&history, directory.path(), Some(&route)).unwrap();
    let error = provider.stream_with_replay(messages, &tools(), Some(&route), false, |_| Ok(())).await.err().expect("expected an error");
    server.abort();
    assert!(error.to_string().contains(&expired_message()), "{error}");
    assert!(!can_fallback(&error));
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

#[test]
fn a_new_user_turn_drops_old_timing_items_and_keeps_its_own_across_compaction() {
    let provider = provider_at("http://127.0.0.1:9", "persistent");
    let route = provider.continuation_route().unwrap();
    let first = responses_reasoning::capture(&route, timing_output(DEADLINE));
    let mut history: crate::History = serde_json::from_value(json!({"version":1,"turns":[
        {"prompt":"First","model":"gpt-6.3-astra","status":{"state":"complete"},
         "entries":[Entry::Assistant{text:String::new(),calls:vec![],continuation:first}]},
        {"prompt":"Second","model":"gpt-6.3-astra","status":{"state":"complete"},"entries":[]}
    ]})).unwrap();
    let directory = std::path::Path::new(".");
    let body = provider.stream_body(&conversation_messages(&history, directory, Some(&route)).unwrap(), &tools()).unwrap();
    assert!(timing_types_in(&body["input"]).is_empty(), "a new user turn does not replay the previous deadline");
    let mut next = timing_output(NEXT_DEADLINE);
    next[0] = json!({"type":"reasoning_deadline","id":"rd_2","deadline":NEXT_DEADLINE,"reason":"turn_start"});
    let second = responses_reasoning::capture(&route, next);
    history.turns[1].entries.push(Entry::Assistant { text: String::new(), calls: vec![ToolCall { id: "call_lookup".into(), name: "read_file".into(), arguments: "{}".into() }], continuation: second.clone() });
    history.turns[1].entries.push(Entry::Tool { id: "call_lookup".into(), name: "read_file".into(), approved: true, result: "ok".into(), content: None });
    let body = provider.stream_body(&conversation_messages(&history, directory, Some(&route)).unwrap(), &tools()).unwrap();
    let timing = timing_types_in(&body["input"]);
    assert_eq!(timing.iter().map(|item| item["id"].as_str().unwrap()).collect::<Vec<_>>(), ["rd_2","ctr_1","cc_1","cco_1"]);
    assert_eq!(timing[0]["deadline"], NEXT_DEADLINE);
    assert!(check_input_deadline(&body["input"], parse_deadline(DEADLINE).unwrap()).is_ok(),
        "the previous turn's expired deadline cannot block a new turn");
    history.summary = Some(crate::history::Summary { through: 1, text: "Earlier work".into(), compressions: 1 });
    let body = provider.stream_body(&conversation_messages(&history, directory, Some(&route)).unwrap(), &tools()).unwrap();
    let timing = timing_types_in(&body["input"]);
    assert_eq!(timing[0]["id"], "rd_2", "summary compaction keeps the current turn deadline");
    assert_eq!(timing[0]["deadline"], NEXT_DEADLINE);
}

#[test]
fn switching_effort_model_account_or_session_drops_timing_state() {
    let base = "http://127.0.0.1:9";
    let directory = std::path::Path::new(".");
    let persistent = provider_at(base, "persistent");
    let route = persistent.continuation_route().unwrap();
    let saved = responses_reasoning::capture(&route, timing_output(DEADLINE));
    let history = conversation(saved.clone(), true);
    let high = provider_at(base, "high");
    let mut body = high.stream_body(&conversation_messages(&history, directory, Some(&route)).unwrap(), &tools()).unwrap();
    high.apply_generation_options(&mut body).unwrap();
    assert!(timing_types_in(&body["input"]).is_empty(), "an effort switch drops timing items");
    assert_eq!(body["reasoning"], json!({"effort":"high"}));
    assert!(body["tools"].as_array().unwrap().iter().all(|tool| tool["type"] != "clock"));
    assert!(body.get("include").is_none());

    let mut other_model = Provider::new_with_options(persistent_config(base, "fixture-key", "gpt-6.2-astra"), options("persistent")).unwrap();
    other_model.unresolved = Some(persistent_config("https://chatgpt.com/backend-api/codex", "", "gpt-6.2-astra"));
    other_model.protocol = Protocol::Responses;
    other_model.endpoint = format!("{base}/responses").parse().unwrap();
    let other_route = other_model.continuation_route().unwrap();
    assert_ne!(other_route, route);
    let mut body = other_model.stream_body(&conversation_messages(&history, directory, Some(&route)).unwrap(), &tools()).unwrap();
    other_model.apply_generation_options(&mut body).unwrap();
    assert!(timing_types_in(&body["input"]).is_empty(), "a model switch drops timing items");
    assert_eq!(body["reasoning"], json!({"effort":"max"}));
    assert!(body["tools"].as_array().unwrap().iter().all(|tool| tool["type"] != "clock"));
    let mut switched = other_model.stream_body(&conversation_messages(&history, directory, Some(&other_route)).unwrap(), &tools()).unwrap();
    other_model.apply_generation_options(&mut switched).unwrap();
    assert!(timing_types_in(&switched["input"]).is_empty());

    let mut other_account = Provider::new_with_options(persistent_config(base, "other-account-key", "gpt-6.3-astra"), options("persistent")).unwrap();
    other_account.unresolved.clone_from(&persistent.unresolved);
    other_account.protocol = Protocol::Responses;
    other_account.endpoint = format!("{base}/responses").parse().unwrap();
    let account_route = other_account.continuation_route().unwrap();
    assert_ne!(account_route, route);
    let body = other_account.stream_body(&conversation_messages(&history, directory, Some(&account_route)).unwrap(), &tools()).unwrap();
    assert!(timing_types_in(&body["input"]).is_empty(), "an account switch drops timing items");
    let empty = crate::History::default();
    let body = persistent.stream_body(&conversation_messages(&empty, directory, Some(&route)).unwrap(), &tools()).unwrap();
    assert!(timing_types_in(&body["input"]).is_empty(), "a new session has no timing state");
    let mut wire = persistent.stream_body(&conversation_messages(&history, directory, Some(&route)).unwrap(), &tools()).unwrap();
    assert!(!timing_types_in(&wire["input"]).is_empty());
    persistent.discard_wire_continuation(&mut wire, false);
    assert!(timing_types_in(&wire["input"]).is_empty(), "a credential change drops wire timing state");
}

#[tokio::test]
async fn persistent_clock_calls_are_not_tool_calls_and_normal_tool_limits_remain() {
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let router = Router::new().route("/responses", post(move || {
        let seen = seen.clone();
        async move {
            let index = seen.fetch_add(1, Ordering::SeqCst);
            let count = if index == 0 { 8 } else { 9 };
            let mut out = timing_output(DEADLINE);
            for n in 0..count {
                out.push(json!({"type":"function_call","call_id":format!("c{n}"),"name":"read_file","arguments":"{}"}));
            }
            completed(out)
        }
    }));
    let (base, server) = serve(router).await;
    let provider = provider_at(&base, "persistent");
    let route = provider.continuation_route().unwrap();
    let output = provider.stream_with_replay(user_messages(), &tools(), Some(&route), false, |_| Ok(())).await.unwrap();
    assert_eq!(output.calls.len(), 8, "the hosted clock call is not a client tool call");
    assert_eq!(output.calls[0].id, "c0");
    assert_eq!(output.calls[0].name, "read_file");
    assert_eq!(output.calls[0].arguments, "{}");
    let continuation = output.continuation.unwrap();
    assert!(continuation.parts.iter().any(|part| matches!(part, ResponsePart::Timing { .. })));
    let error = provider.stream_with_replay(user_messages(), &tools(), Some(&route), false, |_| Ok(())).await.err().expect("expected an error");
    server.abort();
    assert!(error.to_string().contains("Too many tool calls in one response"), "{error}");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

#[test]
fn timing_only_output_is_captured_and_cleared_with_private_replay_state() {
    let only = vec![json!({"type":"reasoning_deadline","id":"rd_1","deadline":DEADLINE,"reason":"activated"})];
    let saved = responses_reasoning::capture("route", only).unwrap();
    assert!(saved.parts.iter().all(|part| matches!(part, ResponsePart::Timing { .. })));
    let mut message = json!({"role":"assistant","content":"Answer"});
    responses_reasoning::attach(&mut message, &saved.parts, false, true);
    let mut replay = Vec::new();
    responses_reasoning::append_assistant(&mut replay, &message);
    assert!(replay.iter().all(|item| !is_timing(item)), "a foreign route drops timing items");
    let timing = responses_reasoning::capture("route", timing_output(DEADLINE)).unwrap();
    let mut cleaned = Some(timing.clone());
    crate::history::ProviderContinuation::clear_reasoning(&mut cleaned, true);
    assert_eq!(cleaned.as_ref().unwrap().parts.len(), 4);
    assert!(cleaned.as_ref().unwrap().parts.iter().all(|part| matches!(part, ResponsePart::Timing { .. })));
    crate::history::ProviderContinuation::clear_reasoning(&mut cleaned, false);
    assert!(cleaned.is_none(), "clearing private replay drops timing items and the empty continuation");
    responses_reasoning::attach(&mut message, &timing.parts, true, true);
    responses_reasoning::clear_replay(std::slice::from_mut(&mut message));
    let mut replay = Vec::new();
    responses_reasoning::append_assistant(&mut replay, &message);
    assert!(replay.iter().all(|item| !is_timing(item)), "clear_replay drops timing items");
}

#[test]
fn persistent_effort_is_valid_and_falls_back_to_max_off_responses() {
    let options = options("persistent");
    options.validate().unwrap();
    let mut openai = json!({});
    options.apply(&mut openai, false).unwrap();
    assert_eq!(openai["reasoning_effort"], "max");
    let mut responses = json!({});
    options.apply_responses(&mut responses).unwrap();
    assert_eq!(responses["reasoning"], json!({"effort":"max"}));
}

#[test]
fn persistent_effort_on_a_typed_codex_route_uses_a_fixed_effort() {
    let base = "https://chatgpt.com/backend-api/codex";
    for model in ["gpt-6.3-astra", "gpt-6.3-astra-900k"] {
        let config = persistent_config(base, "explicit-key", model);
        let provider = Provider::new_with_options(config.clone(), options("persistent")).unwrap().renewing(&config);
        let route = provider.continuation_route().unwrap();
        let history = conversation(responses_reasoning::capture(&route, timing_output(DEADLINE)), true);
        let messages = conversation_messages(&history, std::path::Path::new("."), Some(&route)).unwrap();
        let mut body = provider.stream_body(&messages, &tools()).unwrap();
        provider.prepare_generation(&mut body, &tools()).unwrap();
        assert_eq!(body["reasoning"], json!({"effort":"max"}), "{model}");
        assert!(timing_types_in(&body["input"]).is_empty());
        assert!(body.get("include").is_none());
        assert!(body["tools"].as_array().unwrap().iter().all(|tool| tool["type"] != "clock"));

        // Same resolved endpoint and model, selected through a saved sign-in instead.
        let signed = provider.renewing(&persistent_config(base, "", model));
        let mut root = signed.stream_body(&user_messages(), &tools()).unwrap();
        signed.prepare_generation(&mut root, &tools()).unwrap();
        assert_eq!(root["reasoning"], persistent_reasoning());
        assert!(root["tools"].as_array().unwrap().iter().any(|tool| tool["type"] == "clock"));
    }
}

#[test]
fn an_explicit_catalog_can_withdraw_persistent_on_the_same_signed_in_model() {
    let original = persistent_config("https://chatgpt.com/backend-api/codex", "", "gpt-6.3-astra");
    let resolved = Config { api_key: "resolved-fixture".into(), ..original.clone() };
    for effort in ["persistent", "high"] {
        let mut requested = options(effort);
        requested.reasoning_efforts = vec!["high".into()];
        let provider = Provider::new_with_options(resolved.clone(), requested).unwrap().renewing(&original);
        let mut body = provider.stream_body(&user_messages(), &tools()).unwrap();
        provider.prepare_generation(&mut body, &tools()).unwrap();
        if effort == "persistent" {
            assert!(body.get("reasoning").is_none(), "use the provider default");
        } else {
            assert_eq!(body["reasoning"], json!({"effort":"high"}));
        }
        assert!(body["tools"].as_array().unwrap().iter().all(|tool| tool["type"] != "clock"));
    }
}

#[test]
fn a_responses_wire_override_does_not_opt_a_custom_endpoint_into_persistent() {
    let config = persistent_config("https://example.test/v1", "fixture-key", "gpt-6.3-astra");
    let typed = persistent_config("https://chatgpt.com/backend-api/codex", "explicit-key", "gpt-6.3-astra");
    // Renewal alone is insufficient: a non-Codex sign-in can also carry a Responses override.
    let managed = persistent_config("https://portal.qwen.ai/v1", "", "gpt-6.3-astra");
    for route in [config, typed, managed] {
        let mut resolved = route.clone();
        if route.api_key.is_empty() {
            resolved.api_key = "resolved-fixture".into();
        }
        for efforts in [vec![], vec!["high".into()]] {
            let mut requested = options("persistent");
            requested.reasoning_efforts = efforts;
            let provider = Provider::new_with_options(resolved.clone(), requested).unwrap().renewing(&route)
                .override_wire(Some(crate::cliproxyapi::Wire::CodexResponses)).unwrap();
            assert_eq!(provider.unresolved.is_some(), route.api_key.is_empty());
            let mut body = provider.stream_body(&user_messages(), &tools()).unwrap();
            provider.prepare_generation(&mut body, &tools()).unwrap();
            assert_eq!(body["reasoning"], json!({"effort":"max"}));
            assert!(body.get("include").is_none());
            assert!(body["tools"].as_array().unwrap().iter().all(|tool| tool["type"] != "clock"));
        }
    }
}

#[test]
fn persistent_effort_on_custom_routes_uses_the_supported_fixed_effort() {
    for kind in [ProviderKind::CliProxyApi, ProviderKind::OpenCodeGo, ProviderKind::CommandCode] {
        let mut provider = provider_at("http://127.0.0.1:9", "persistent");
        provider.config.kind = kind;
        for protocol in [Protocol::Responses, Protocol::OpenAi] {
            provider.protocol = protocol;
            let mut body = provider.stream_body(&user_messages(), &tools()).unwrap();
            provider.apply_generation_options(&mut body).unwrap();
            let effort = if protocol == Protocol::Responses { &body["reasoning"]["effort"] } else { &body["reasoning_effort"] };
            assert_eq!(effort, "max", "{kind:?} {protocol:?}");
        }
    }
}

#[test]
fn persistent_turn_requires_tools_a_direct_auto_responses_route_and_astra() {
    let persistent = provider_at("http://127.0.0.1:9", "persistent");
    let directory = std::path::Path::new(".");
    let route = persistent.continuation_route().unwrap();
    let saved = responses_reasoning::capture(&route, timing_output(DEADLINE));
    let history = conversation(saved, true);
    let body = persistent.stream_body(&conversation_messages(&history, directory, Some(&route)).unwrap(), &[]).unwrap();
    assert!(timing_types_in(&body["input"]).is_empty(), "a toolless request downgrades persistent");
    let mut proxy = persistent;
    proxy.config.kind = ProviderKind::CommandCode;
    proxy.options.reasoning_effort = Some("persistent".into());
    proxy.endpoint = "http://127.0.0.1:9/responses".parse().unwrap();
    let body = proxy.stream_body(&conversation_messages(&history, directory, Some(&route)).unwrap(), &tools()).unwrap();
    assert!(timing_types_in(&body["input"]).is_empty(), "a proxy route drops timing items");
    let mut chat = provider_at("http://127.0.0.1:9", "persistent");
    chat.protocol = Protocol::OpenAi;
    let body = chat.stream_body(&conversation_messages(&history, directory, Some(&route)).unwrap(), &tools()).unwrap();
    assert!(!body.to_string().contains("rd_1") && !body.to_string().contains("reasoning_deadline"), "a non-Responses route drops timing items");
}
