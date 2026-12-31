use super::*;
use axum::{Json, Router, routing::post};
use mercury_engine::credentials::EndpointStore;
use serde_json::Value;
use std::sync::{Arc, Mutex};

struct Fixture {
    home: tempfile::TempDir,
    route: String,
    calls: Arc<Mutex<Vec<Value>>>,
    cancel: CancellationToken,
}

/// Usage the fixture reports for a model. "silent" leaves it out and "zero" reports none used.
fn reported(model: &str) -> Option<Usage> {
    let (input, output) = match model {
        "silent" => return None,
        "zero" => (0, 0),
        "slow" => (30, 3),
        "invalid" => (50, 5),
        "extra" => (40, 4),
        "summary" => (90, 9),
        _ => (10, 1),
    };
    Some(Usage {
        input,
        output,
        ..Default::default()
    })
}

impl Fixture {
    async fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let cancel = CancellationToken::new();
        let seen = calls.clone();
        let token = cancel.clone();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let token = token.clone();
                let seen = seen.clone();
                async move {
                    let model = body["model"].as_str().unwrap().to_owned();
                    seen.lock().unwrap().push(body);
                    if model == "slow" {
                        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    }
                    if model == "cancel" {
                        token.cancel();
                        std::future::pending::<()>().await;
                    }
                    let response = match model.as_str() {
                        "invalid" => json!({"detail":"private diagnostics"}),
                        "extra" => json!({"answer":"discard me","error":"partial"}),
                        "large" => json!({"answer":"x".repeat(16385)}),
                        _ => json!({"answer":format!("from {model}")}),
                    };
                    let mut reply =
                        json!({"choices":[{"message":{"content":response.to_string()}}]});
                    if let Some(tokens) = reported(&model) {
                        reply["usage"] =
                            json!({"prompt_tokens":tokens.input,"completion_tokens":tokens.output});
                    }
                    Json(reply)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let saved = EndpointStore::open(&home.path().join("providers"))
            .unwrap()
            .save(
                None,
                "fixture",
                &Config {
                    base_url,
                    model: "default".into(),
                    api_key: "fixture".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        Self {
            home,
            calls,
            route: format!("endpoint:{}", saved.id),
            cancel,
        }
    }

    fn presets(&self, advisors: &[&str], aggregator: &str) -> Presets {
        let slot = |model: &str| json!({"provider":self.route,"model":model});
        serde_json::from_value(json!({"default_preset":"research","presets":{"research":{
            "reference_models":advisors.iter().map(|model|slot(model)).collect::<Vec<_>>(),
            "aggregator":slot(aggregator)
        }}}))
        .unwrap()
    }
}

#[tokio::test]
async fn aggregates_successful_answers_in_preset_order_without_exposing_errors_or_tools() {
    let f = Fixture::new().await;
    let preset = f.presets(&["slow", "invalid", "fast"], "summary");
    let result = preset
        .run(f.home.path(), Some("research"), "compare", &f.cancel)
        .await
        .unwrap();
    assert_eq!(
        result.advisors,
        [Outcome::Completed, Outcome::Failed, Outcome::Completed]
    );
    assert_eq!(result.aggregator, Outcome::Completed);
    assert_eq!(result.answer.as_deref(), Some("from summary"));
    let calls = f.calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert!(calls.iter().all(|call| call.get("tools").is_none()));
    let last = calls.last().unwrap();
    let input: Value =
        serde_json::from_str(last["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        input,
        json!({"question":"compare","advisors":[{"slot":0,"answer":"from slow"},{"slot":2,"answer":"from fast"}]})
    );
}

#[tokio::test]
async fn no_aggregate_request_after_all_failures_or_cancellation() {
    let f = Fixture::new().await;
    let result = f
        .presets(&["invalid", "large"], "summary")
        .run(f.home.path(), None, "test", &f.cancel)
        .await
        .unwrap();
    assert_eq!(result.advisors, [Outcome::Failed; 2]);
    assert_eq!(result.aggregator, Outcome::Skipped);
    let preset = f.presets(&["cancel"], "summary");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        preset.run(f.home.path(), None, "test", &f.cancel),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.advisors, [Outcome::Cancelled]);
    assert_eq!(result.aggregator, Outcome::Skipped);
    assert!(
        preset
            .run(f.home.path(), None, "test", &f.cancel)
            .await
            .is_err()
    );
    assert_eq!(f.calls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn wrong_profile_bad_preset_and_invalid_aggregator_send_nothing() {
    let f = Fixture::new().await;
    let other = tempfile::tempdir().unwrap();
    let mut preset = f.presets(&["one"], "summary");
    assert!(
        preset
            .run(other.path(), None, "test", &f.cancel)
            .await
            .is_err()
    );
    assert!(
        preset
            .run(f.home.path(), Some("missing"), "test", &f.cancel)
            .await
            .is_err()
    );
    preset
        .presets
        .get_mut("research")
        .unwrap()
        .aggregator
        .provider = "chat".into();
    assert!(
        preset
            .run(f.home.path(), None, "test", &f.cancel)
            .await
            .is_err()
    );
    for members in [vec![], vec!["one", "one"], vec!["one"; 9]] {
        assert!(
            f.presets(&members, "summary")
                .run(f.home.path(), None, "test", &f.cancel)
                .await
                .is_err()
        );
    }
    let store = EndpointStore::open(&f.home.path().join("providers")).unwrap();
    let config = store
        .config(f.route.strip_prefix("endpoint:").unwrap())
        .unwrap();
    store
        .save(Some("cpa-secondary"), "secondary", &config)
        .unwrap();
    let mut duplicate = f.presets(&["one", "one"], "summary");
    let slots = &mut duplicate
        .presets
        .get_mut("research")
        .unwrap()
        .reference_models;
    slots[0].provider = "endpoint:cpa-secondary".into();
    slots[1].provider = "cpa-secondary".into();
    assert!(
        duplicate
            .run(f.home.path(), None, "test", &f.cancel)
            .await
            .is_err()
    );
    let keyless = store
        .save(
            None,
            "keyless",
            &Config {
                api_key: String::new(),
                ..config
            },
        )
        .unwrap();
    let mut unavailable = f.presets(&["one"], "summary");
    unavailable
        .presets
        .get_mut("research")
        .unwrap()
        .aggregator
        .provider = format!("endpoint:{}", keyless.id);
    assert!(
        unavailable
            .run(f.home.path(), None, "test", &f.cancel)
            .await
            .is_err()
    );
    for alias in ["opencode/foo", "opencode-go/foo"] {
        assert!(
            f.presets(&["foo", alias], "summary")
                .run(f.home.path(), None, "test", &f.cancel)
                .await
                .is_err()
        );
    }
    assert!(f.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_during_aggregation_preserves_the_advisor_outcome() {
    let f = Fixture::new().await;
    let preset = f.presets(&["one"], "cancel");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        preset.run(f.home.path(), None, "test", &f.cancel),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.advisors, [Outcome::Completed]);
    assert_eq!(result.aggregator, Outcome::Cancelled);
    assert!(result.answer.is_none());
    assert_eq!(f.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn out_of_schema_replies_fail_without_losing_metered_usage() {
    let f = Fixture::new().await;
    let result = f
        .presets(&["extra", "one"], "extra")
        .run(f.home.path(), None, "test", &f.cancel)
        .await
        .unwrap();
    assert_eq!(result.advisors, [Outcome::Failed, Outcome::Completed]);
    assert_eq!(result.advisor_spend[0].tokens, reported("extra"));
    assert_eq!(result.aggregator, Outcome::Failed);
    assert_eq!(result.aggregator_spend.unwrap().tokens, reported("extra"));
    assert!(result.answer.is_none());
    let calls = f.calls.lock().unwrap();
    let input = calls.last().unwrap()["messages"][1]["content"]
        .as_str()
        .unwrap();
    assert!(!input.contains("discard me"));
    assert!(input.contains("from one"));
}

#[tokio::test]
async fn failed_aggregator_keeps_member_outcomes_and_returns_no_answer() {
    let f = Fixture::new().await;
    let result = f
        .presets(&["one"], "invalid")
        .run(f.home.path(), None, "test", &f.cancel)
        .await
        .unwrap();
    assert_eq!(result.advisors, [Outcome::Completed]);
    assert_eq!(result.aggregator, Outcome::Failed);
    assert!(result.answer.is_none());
}

#[tokio::test]
async fn spend_follows_each_member_and_tells_a_missing_report_from_zero() {
    let f = Fixture::new().await;
    let models = ["slow", "silent", "invalid", "zero"];
    let result = f
        .presets(&models, "summary")
        .run(f.home.path(), None, "compare", &f.cancel)
        .await
        .unwrap();
    // The rejected advisor was still billed, and preset order survives a slow first reply.
    assert_eq!(
        result.advisors,
        [
            Outcome::Completed,
            Outcome::Completed,
            Outcome::Failed,
            Outcome::Completed
        ]
    );
    let spend: Vec<_> = result
        .advisor_spend
        .iter()
        .map(|row| (row.provider.as_str(), row.model.as_str(), row.tokens))
        .collect();
    assert_eq!(
        spend,
        models.map(|model| (f.route.as_str(), model, reported(model)))
    );
    assert_eq!(result.advisor_spend[1].tokens, None);
    assert_eq!(result.advisor_spend[3].tokens, Some(Usage::default()));
    let aggregator = result.aggregator_spend.as_ref().unwrap();
    assert_eq!(aggregator.tokens, reported("summary"));
    // One request per advisor and one for the aggregator, each counted once.
    assert_eq!(f.calls.lock().unwrap().len(), 5);

    let row = serde_json::to_value(&result).unwrap();
    assert_eq!(row["advisor_spend"][1]["tokens"], Value::Null);
    assert_eq!(row["advisor_spend"][3]["tokens"]["input"], 0);
    assert_eq!(row["aggregator_spend"]["tokens"]["output"], 9);
}

#[tokio::test]
async fn cancelled_requests_have_no_reported_spend_and_keep_the_finished_ones() {
    let f = Fixture::new().await;
    let result = f
        .presets(&["one"], "cancel")
        .run(f.home.path(), None, "test", &f.cancel)
        .await
        .unwrap();
    assert_eq!(result.advisor_spend[0].tokens, reported("one"));
    assert_eq!(result.aggregator, Outcome::Cancelled);
    assert_eq!(result.aggregator_spend.unwrap().tokens, None);

    let f = Fixture::new().await;
    let result = f
        .presets(&["cancel"], "summary")
        .run(f.home.path(), None, "test", &f.cancel)
        .await
        .unwrap();
    assert_eq!(result.advisors, [Outcome::Cancelled]);
    assert_eq!(result.advisor_spend[0].tokens, None);
    assert_eq!(result.aggregator, Outcome::Skipped);
    assert_eq!(result.aggregator_spend, None);
}

#[tokio::test]
async fn cost_comes_only_from_the_profiles_own_rate_card() {
    let f = Fixture::new().await;
    let store = EndpointStore::open(&f.home.path().join("providers")).unwrap();
    let config = store
        .config(f.route.strip_prefix("endpoint:").unwrap())
        .unwrap();
    let card = json!({"prompt_cache_prices":[{"base_url":config.base_url,"model":"slow",
        "input":2.0,"output":10.0,"cache_read":0.2,"write_5m":2.5}]});
    mercury_engine::settings::ProfileSettings::update(f.home.path(), card.as_object().unwrap())
        .unwrap();
    let result = f
        .presets(&["slow", "fast"], "summary")
        .run(f.home.path(), None, "compare", &f.cancel)
        .await
        .unwrap();
    assert_eq!(result.advisor_spend[0].cost_micros, Some(30 * 2 + 3 * 10));
    assert_eq!(result.advisor_spend[1].cost_micros, None);
    assert_eq!(result.aggregator_spend.unwrap().cost_micros, None);
}

/// A Responses provider that stops at its output limit still reports, and bills, what it wrote.
#[tokio::test]
async fn a_member_cut_short_keeps_its_reported_usage_and_price() {
    for (usage, tokens, cost) in [
        (
            json!({"input_tokens":9,"output_tokens":4}),
            Some(Usage {
                input: 9,
                output: 4,
                ..Default::default()
            }),
            Some(9 * 2 + 4 * 10),
        ),
        (Value::Null, None, None),
    ] {
        let event = json!({"type":"response.incomplete","response":{
            "incomplete_details":{"reason":"max_output_tokens"},"usage":usage}});
        let router = Router::new().route(
            "/openai/v1/responses",
            post(move || async move {
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {event}\n\n"),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut f = Fixture::new().await;
        let config = Config {
            base_url: base_url.clone(),
            model: "cut".into(),
            api_key: "fixture".into(),
            kind: mercury_engine::ProviderKind::OpenCodeGo,
            ..Default::default()
        };
        let store = EndpointStore::open(&f.home.path().join("providers")).unwrap();
        let native = mercury_engine::models::NativeRoute {
            protocol: Some("responses".into()),
            ..Default::default()
        };
        let saved = store.save(None, "responses", &config).unwrap();
        store
            .save_with_route(&saved.id, "responses", &config, &native)
            .unwrap();
        let scope = store.config(&saved.id).unwrap().base_url;
        let card = json!({"prompt_cache_prices":[{"base_url":scope,"model":"cut",
            "input":2.0,"output":10.0,"cache_read":0.2,"write_5m":2.5}]});
        mercury_engine::settings::ProfileSettings::update(f.home.path(), card.as_object().unwrap())
            .unwrap();
        f.route = format!("endpoint:{}", saved.id);
        let result = f
            .presets(&["cut"], "summary")
            .run(f.home.path(), None, "compare", &f.cancel)
            .await
            .unwrap();
        assert_eq!(result.advisors, [Outcome::Failed]);
        assert_eq!(result.answer, None);
        assert_eq!(result.advisor_spend[0].tokens, tokens);
        assert_eq!(result.advisor_spend[0].cost_micros, cost);
    }
}

#[tokio::test]
async fn chat_uses_the_default_only_when_no_preset_was_requested() {
    let f = Fixture::new().await;
    let slot = |model: &str| json!({"provider": f.route, "model": model});
    let preset = json!({"reference_models": [slot("one")], "aggregator": slot("summary")});
    let file = f.home.path().join("moa.json");
    std::fs::write(
        &file,
        json!({"default_preset":"normal","presets":{"normal":preset}}).to_string(),
    )
    .unwrap();
    for invalid in [
        "/moa",
        "/other hello",
        "/moa --preset",
        "/moa --preset=wrong prompt",
        "/moa --preset normal",
        "/moa --preset unknown hello",
    ] {
        assert!(chat(f.home.path(), invalid, &f.cancel).await.is_err());
    }
    assert!(f.calls.lock().unwrap().is_empty());
    let stop = CancellationToken::new();
    stop.cancel();
    let interrupted = chat(f.home.path(), "/moa compare", &stop).await.unwrap();
    assert_eq!(interrupted.status, mercury_engine::Status::Interrupted);
    assert_eq!(interrupted.model, "moa/normal");
    let [mercury_engine::Entry::Assistant { text, .. }] = interrupted.entries.as_slice() else {
        panic!()
    };
    let usage: serde_json::Value = serde_json::from_str(text.lines().find(|line| line.starts_with('{')).unwrap()).unwrap();
    assert_eq!(usage["advisors"], json!([]));
    assert_eq!(usage["advisor_spend"], json!([]));
    assert_eq!(usage["aggregator_spend"], json!(null));
    assert!(chat(f.home.path(), "/moa --preset unknown compare", &stop).await.is_err());
    assert!(f.calls.lock().unwrap().is_empty());
    let turn = chat(f.home.path(), "/moa compare", &f.cancel)
        .await
        .unwrap();
    assert_eq!(turn.prompt, "/moa compare");
    assert_eq!(turn.model, "moa/normal");
    assert_eq!(turn.status, mercury_engine::Status::Complete);
    let [mercury_engine::Entry::Assistant { text, .. }] = turn.entries.as_slice() else {
        panic!()
    };
    assert!(text.starts_with("from summary"));
    assert_eq!(text.matches("aggregator_spend").count(), 1);
    {
        let calls = f.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["messages"][1]["content"], "compare");
    }
    let named = chat(f.home.path(), "/moa --preset normal compare", &f.cancel)
        .await
        .unwrap();
    assert_eq!(named.model, "moa/normal");
    assert_eq!(named.status, mercury_engine::Status::Complete);
}

#[tokio::test]
async fn preset_flag_needs_a_whitespace_separated_name() {
    let f = Fixture::new().await;
    for invalid in ["/moa --preset", "/moa --presetx q", "/moa --preset=x q"] {
        let error = chat(f.home.path(), invalid, &f.cancel).await.unwrap_err();
        assert!(
            error.to_string().contains("followed by"),
            "{invalid}: {error:#}"
        );
    }
    assert!(f.calls.lock().unwrap().is_empty());
}

#[test]
fn preset_file_size_is_bounded_before_deserialization() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("moa.json");
    let mut data = br#"{"default_preset":"normal","presets":{}}"#.to_vec();
    data.resize(65536, b' ');
    std::fs::write(&path, &data).unwrap();
    assert!(Presets::load(home.path()).is_ok());
    data.push(b' ');
    std::fs::write(path, data).unwrap();
    assert!(Presets::load(home.path()).is_err());
}
