//! Loopback model and owner fixtures for gateway and stock adapter tests.

use super::{AdapterConfig, AudioService, StockAdapter};
use crate::{Gateway, GatewayConfig, Peer, Principal, RunningGateway, lock};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    http::header,
    response::{IntoResponse, Response as HttpResponse},
    routing::post,
};
use futures_util::{StreamExt, stream};
use mercury_engine::{CancellationToken, Config};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    task::JoinHandle,
};

#[derive(Clone)]
struct ModelState {
    requests: Arc<Mutex<Vec<Value>>>,
    steer_release: Arc<Semaphore>,
    waiting_reply: Arc<Mutex<String>>,
}

pub fn set_telegram_transport(config: &mut GatewayConfig, transport: Arc<dyn mercury_telegram::Transport>) {
    config.telegram_transport = Some(transport);
}

pub struct Model {
    state: ModelState,
    stock_adapters: Vec<StockAdapter>,
    url: String,
    task: JoinHandle<()>,
}

impl Drop for Model {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Model {
    pub async fn new() -> Self {
        let state = ModelState {
            requests: Arc::default(),
            steer_release: Arc::new(Semaphore::new(0)),
            waiting_reply: Arc::new(Mutex::new("Working".into())),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let router = Router::new()
            .route("/v1/chat/completions", post(model))
            .route(
                "/v1/models",
                axum::routing::get(|| async {
                    Json(json!({"data":[{"id":"fixture"},{"id":"second-model"}]}))
                }),
            )
            .route(
                "/v1/audio/speech",
                post(|| async {
                    (
                        [(header::CONTENT_TYPE, "audio/wav")],
                        b"RIFF\x24\0\0\0WAVEfmt ".to_vec(),
                    )
                }),
            )
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            state,
            stock_adapters: Vec::new(),
            url,
            task,
        }
    }

    pub fn with_stock_adapter(mut self, adapter: StockAdapter) -> Self {
        self.stock_adapters.push(adapter);
        self
    }

    pub async fn gateway(&self, root: &Path, adapters: Vec<AdapterConfig>) -> RunningGateway {
        self.gateway_with_audio(root, adapters, None).await
    }

    pub async fn gateway_with_audio(
        &self,
        root: &Path,
        adapters: Vec<AdapterConfig>,
        audio: Option<Arc<dyn AudioService>>,
    ) -> RunningGateway {
        let mut config = GatewayConfig::new(
            root,
            Config {
                base_url: self.url.clone(),
                model: "fixture".into(),
                api_key: String::new(),
                ..Default::default()
            },
        );
        config.adapters = adapters;
        config.stock_adapters.clone_from(&self.stock_adapters);
        config.messaging_audio = audio;
        Gateway::start(config).await.unwrap()
    }

    pub fn requests(&self) -> Vec<Value> {
        self.state.requests.lock().unwrap().clone()
    }

    pub fn release_waiting_turn(&self) {
        self.state.steer_release.add_permits(1);
    }

    pub fn set_waiting_reply(&self, text: &str) {
        *self.state.waiting_reply.lock().unwrap() = text.to_owned();
    }
}

fn delta(content: Value, finish: Option<&str>) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":content,"finish_reason":finish}]})
    )
}

async fn model(State(state): State<ModelState>, Json(request): Json<Value>) -> HttpResponse {
    state.requests.lock().unwrap().push(request.clone());
    let last = request["messages"].as_array().unwrap().last().unwrap();
    let text = last["content"].as_str().unwrap_or("attachment");
    let pending = match text {
        "hold" => Some(false),
        "steer wait" => Some(true),
        _ => None,
    };
    let body = if let Some(steer) = pending {
        let output = state.waiting_reply.lock().unwrap().clone();
        let initial = stream::once(async move {
            Ok::<_, Infallible>(Bytes::from(delta(json!({"content":output}), None)))
        });
        let rest = stream::once(async move {
            if steer {
                let permit = state.steer_release.acquire().await.unwrap();
                permit.forget();
                Ok::<_, Infallible>(Bytes::from(delta(json!({}), Some("stop"))))
            } else {
                std::future::pending::<Result<Bytes, Infallible>>().await
            }
        });
        Body::from_stream(initial.chain(rest))
    } else if matches!(text, "approval" | "clarify" | "ask an open question" | "write artifact" | "speak") {
        let (name, args) = match text {
            "approval" => ("get_current_time", json!({})),
            "speak" => ("text_to_speech", json!({"text":"hello voice"})),
            "ask an open question" => ("clarify", json!({"question":"Which city?"})),
            "write artifact" => (
                "write_file",
                json!({"path":"result.txt","content":"scoped artifact"}),
            ),
            _ => (
                "clarify",
                json!({"question":"Choose a release branch","choices":["stable","preview"]}),
            ),
        };
        Body::from(delta(
            json!({"tool_calls":[{"index":0,"id":format!("{name}-id"),"type":"function","function":{
                "name":name,"arguments":args.to_string(),
            }}]}),
            Some("tool_calls"),
        ))
    } else {
        let output = if text == "split" {
            "first|second".into()
        } else if last["tool_call_id"] == "write_file-id" {
            "saved\nMEDIA:result.txt".into()
        } else if request["messages"].as_array().unwrap().iter().any(|message| message["tool_call_id"] == "text_to_speech-id") {
            "spoken audio ready".into()
        } else {
            format!("answer {text}")
        };
        Body::from(delta(json!({"content":output}), Some("stop")))
    };
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

/// Exercise authenticated dispatch in-process with a simulated peer.
pub async fn dispatch(
    gateway: &RunningGateway,
    method: &str,
    params: &Value,
    local_native: bool,
) -> Result<Value, i64> {
    let peer = Peer {
        id: "stock-adapter-fixture".into(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native,
        verified_identity: None, member: None,
        provider_admin: local_native,
        principal: Some(Principal::full(gateway.shared.profile_id.clone(), "fixture".into())),
        allow_unattached: false,
    };
    gateway
        .shared
        .dispatch(method, params, &peer)
        .await
        .map_err(|error| error.code)
}

/// Read the account-wide retry deadline in a gateway fixture without advancing its clock.
pub fn account_retry_at_ms(ingress: &super::Ingress) -> Option<i64> {
    use rusqlite::OptionalExtension;
    ingress.store.read(|db| Ok(db.query_row(
        "SELECT until_ms FROM messaging_cooldowns WHERE connection=?1 AND scope=''",
        [&ingress.connection],
        |row| row.get(0),
    ).optional()?)).unwrap()
}

pub async fn transcript(gateway: &RunningGateway, session_id: &str) -> Value {
    let session = gateway.shared.session(session_id).await.unwrap();
    serde_json::to_value(&lock(&session.view).history).unwrap()
}

/// Run the same long reply through the real stock adapter planner twice.
/// The owner persists each returned part by position within the delivery.
pub fn check_table_delivery(
    limit: usize,
    room: super::Room,
    prepare: impl Fn(
        &super::DeliveryIntent,
    ) -> Result<Vec<super::DeliveryPart>, super::PreparationFailure>,
) {
    use super::{DeliveryBody, DeliveryIntent, Message};

    let plan = |text: &str| {
        let intent = DeliveryIntent {
            id: "stable-reply".into(),
            room: room.clone(),
            reply_anchor: Some("747".into()),
            edit_target: Some("748".into()),
            body: DeliveryBody::Reply(Message::text(text)),
        };
        let parts = prepare(&intent).unwrap();
        assert_eq!(prepare(&intent).unwrap(), parts);
        parts
            .into_iter()
            .enumerate()
            .map(|(ordinal, part)| {
                assert_eq!(part.room, intent.room);
                assert_eq!(part.edit_target.as_deref(), (ordinal == 0).then_some("748"));
                let DeliveryBody::Reply(message) = part.body else {
                    panic!("expected inline text")
                };
                assert!((1..=limit).contains(&message.text.encode_utf16().count()));
                message.text
            })
            .collect::<Vec<_>>()
    };

    let header = "| use `a | b` | value |\r\n| :--- | ---: |\r\n";
    let small = format!("{header}| a | b |\r\n");
    let room_for_prefix = limit - small.encode_utf16().count();
    for length in [room_for_prefix - 1, room_for_prefix] {
        let source = format!("{}\n{small}", "z".repeat(length - 1));
        assert_eq!(plan(&source), [source]);
    }
    let prefix = format!("{}\n", "z".repeat(room_for_prefix));
    assert_eq!(plan(&format!("{prefix}{small}")), [prefix, small]);

    let data = "🪐".repeat(3 * limit / 10);
    let first = format!("| first | {data} |\r\n");
    let second = format!("| second | {data} |\r\n");
    let long = format!("| long | {} |\r\n", data.repeat(2));
    let rest = format!("| --- | --- |\r\n| end | {data} |\r\n");
    let prose = format!(
        "\r\nThis | is prose.\n{}",
        "ordinary words | ".repeat(limit / 10)
    );
    let source = format!("{header}{first}{second}{long}{rest}{prose}");
    let parts = plan(&source);
    assert_eq!(parts[0], format!("{header}{first}"));
    assert_eq!(parts[1], format!("{header}{second}"));
    assert!(
        parts
            .iter()
            .any(|p| p.starts_with(&format!("{header}{rest}")))
    );
    let restored: String = parts
        .iter()
        .map(|p| p.strip_prefix(header).unwrap_or(p))
        .collect();
    assert_eq!(restored, format!("{first}{second}{long}{rest}{prose}"));
    assert_eq!(parts.concat().matches(header).count(), 3);

    let oversized = format!("| key | {} |\n| --- | --- |\n", "X".repeat(limit));
    let prefix = format!("{oversized}{}\n", first.repeat(4));
    let parts = plan(&format!("{prefix}{header}{first}{second}"));
    assert_eq!(
        parts.concat(),
        format!("{prefix}{header}{first}{header}{second}")
    );

    let fenced = plan(&format!("~~~md\n{header}{first}{second}~~~"));
    assert_eq!(fenced.len(), 2);
    assert_eq!(fenced.concat().matches(header).count(), 1);

    // Each tiny row just fits beside the header. Refuse the entire plan
    // if repetition would exceed the adapter's part budget.
    let row = "|x|\n";
    let prefix = format!("|{}|\n|---|\n", "x".repeat(limit - 9 - row.len()));
    assert_eq!(prefix.len() + row.len(), limit);
    let overflow = DeliveryIntent {
        id: "too-many-rows".into(),
        room,
        reply_anchor: None,
        edit_target: None,
        body: DeliveryBody::Reply(Message::text(format!("{prefix}{}", row.repeat(180)))),
    };
    assert!(matches!(
        prepare(&overflow),
        Err(super::PreparationFailure::Rejected)
    ));
}
