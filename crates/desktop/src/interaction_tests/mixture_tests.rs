use super::*;
use axum::{Json, Router, routing::post};
use mercury_engine::{Config, Entry, Status, credentials::EndpointStore};
use serde_json::{Value, json};

#[test]
fn a_named_mixture_persists_advisor_and_aggregator_stop_reports() {
    if !in_isolated_profile() {
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let root = std::path::PathBuf::from(std::env::var_os("MERCURY_DATA_DIR").unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = Config {
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            model: "ordinary".into(),
            api_key: "fixture".into(),
            ..Default::default()
        };
        let (waiting, mut pending) = tokio::sync::mpsc::unbounded_channel();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let waiting = waiting.clone();
                async move {
                    let model = body["model"].as_str().unwrap();
                    if model == "hold" {
                        waiting.send(()).unwrap();
                        std::future::pending::<()>().await;
                    }
                    let content = if model == "bad" {
                        json!({})
                    } else {
                        json!({"answer":format!("from {model}")})
                    };
                    Json(
                        json!({"choices":[{"message":{"content":content.to_string()}}],
                    "usage":{"prompt_tokens":21,"completion_tokens":3}}),
                    )
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (_gateway, _owner) = start_local_profile(config.clone()).await;
        let saved = EndpointStore::open(&root.join("providers"))
            .unwrap()
            .save(None, "fixture", &config)
            .unwrap();
        let slot = |model: &str| json!({"provider":format!("endpoint:{}", saved.id),"model":model});
        let presets = json!({"default_preset":"normal","presets":{
            "normal":{"reference_models":[slot("one"),slot("bad")],"aggregator":slot("summary")},
            "advising":{"reference_models":[slot("hold")],"aggregator":slot("summary")},
            "aggregating":{"reference_models":[slot("one")],"aggregator":slot("hold")}
        }});
        std::fs::write(root.join("moa.json"), presets.to_string()).unwrap();
        let mut w = Window::new();
        w.until(|app| app.chat.ready && app.current.is_some()).await;
        w.app.config = config;
        let original = w.app.current.clone().unwrap();
        for (i, preset) in ["normal", "advising", "aggregating"]
            .into_iter()
            .enumerate()
        {
            w.send(&format!("/moa --preset {preset} compare"));
            if i != 0 {
                w.until(|app| app.running).await;
                tokio::time::timeout(std::time::Duration::from_secs(10), pending.recv())
                    .await
                    .unwrap()
                    .unwrap();
                w.dispatch(Message::Stop);
            }
            w.until(|app| app.history.turns.len() == i + 1 && !app.running && !app.chat.submitting)
                .await;
            let turn = &w.app.history.turns[i];
            assert_eq!(
                turn.status,
                if i == 0 {
                    Status::Complete
                } else {
                    Status::Interrupted
                }
            );
            assert_eq!(turn.model, format!("moa/{preset}"));
            let [Entry::Assistant { text, .. }] = turn.entries.as_slice() else {
                panic!("missing mixture report")
            };
            let report: Value = serde_json::from_str(text.lines().rev().nth(1).unwrap()).unwrap();
            assert_eq!(report["preset"], preset);
            if i == 0 {
                assert!(text.starts_with("from summary"));
                assert_eq!(report["advisors"], json!(["completed", "failed"]));
                assert_eq!(report["aggregator_spend"]["tokens"]["input"], 21);
            } else if i == 1 {
                assert!(report["aggregator_spend"].is_null());
                assert_eq!(report["advisors"], json!(["cancelled"]));
            } else {
                assert_eq!(report["advisor_spend"][0]["tokens"]["input"], 21);
                assert_eq!(report["aggregator"], "cancelled");
            }
            assert_eq!(w.app.config.model, "ordinary");
        }
        let expected = w.app.history.clone();
        w.dispatch(Message::Close);
        drop(w);
        let mut reopened = Window::new();
        reopened.app.open_chat(original);
        let attach = Task::batch(std::mem::take(&mut reopened.app.chat.tasks));
        reopened.schedule(attach);
        reopened
            .until(|app| app.chat.ready && app.history == expected)
            .await;
        server.abort();
    });
}
