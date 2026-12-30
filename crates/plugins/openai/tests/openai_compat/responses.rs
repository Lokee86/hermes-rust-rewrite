use super::*;
use axum::response::IntoResponse;
use reqwest::{RequestBuilder, StatusCode};
use std::time::Duration;
use tokio::time::{sleep, timeout};

const FIRST: &str = "First 🌕 ";
const LAST: &str = "then the rest.";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn provider_reply(request: &Value, release: Arc<AtomicBool>) -> Option<Response> {
    let last = request["messages"].as_array()?.last()?;
    let content = last["content"].as_str()?;
    let builder = Response::builder().header(header::CONTENT_TYPE, "text/event-stream");
    if content == "declined by fixture" {
        let error =
            json!({"error":{"message":"Invalid fixture input","type":"invalid_request_error"}});
        return Some((StatusCode::BAD_REQUEST, Json(error)).into_response());
    }
    if content == "evict old events" {
        let delta = json!({"choices":[{"index":0,"delta":{"content":"x"},"finish_reason":null}]});
        let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
        let body =
            format!("data: {delta}\n\n").repeat(650) + &format!("data: {end}\n\ndata: [DONE]\n\n");
        return Some(builder.body(axum::body::Body::from(body)).unwrap());
    }
    if let Some(count) = match content {
        "queued first" => Some(7),
        "queued second" => Some(13),
        _ => None,
    } {
        let answer = json!({"choices":[{"index":0,"delta":{"content":format!("answer to {content}")},"finish_reason":"stop"}]});
        let usage = json!({"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":count,"total_tokens":count+3}});
        let body = format!("data: {answer}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
        return Some(builder.body(axum::body::Body::from(body)).unwrap());
    }
    if matches!(content, "incremental sentinel" | "fail after delta") {
        let fail = content == "fail after delta";
        let frames = futures_util::stream::unfold((false, release), move |(sent, gate)| async move {
            let frame = if sent {
                while !gate.load(Ordering::Relaxed) {
                    sleep(Duration::from_millis(10)).await;
                }
                let final_part = if fail {
                    json!({"error":{"message":"fixture rejected","type":"invalid_request_error"}})
                } else {
                    json!({"choices":[{"index":0,"delta":{"content":LAST},"finish_reason":"stop"}]})
                };
                format!("data: {final_part}\n\ndata: [DONE]\n\n")
            } else {
                let first =
                    json!({"choices":[{"index":0,"delta":{"content":FIRST},"finish_reason":null}]});
                format!("data: {first}\n\n")
            };
            Some((Ok::<_, std::convert::Infallible>(frame), (true, gate)))
        });
        use futures_util::StreamExt;
        return Some(
            builder
                .body(axum::body::Body::from_stream(frames.take(2)))
                .unwrap(),
        );
    }
    if matches!(
        content,
        "approval fixture" | "narrated approval" | "chat disconnect"
    ) {
        let command = if content == "chat disconnect" {
            paused_marker()
        } else if cfg!(windows) {
            r#"echo marker >> fixture-marker.txt && powershell.exe -NoProfile -Command "Start-Sleep -Seconds 1""#
        } else {
            "echo marker >> fixture-marker.txt && sleep 1"
        };
        let call = json!({"index":0,"id":"fixture","type":"function","function":{
            "name":"terminal","arguments":json!({"command":command}).to_string()
        }});
        let delta = json!({"choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":"tool_calls"}]});
        let mut body = String::new();
        if content != "approval fixture" {
            let intro = json!({"choices":[{"index":0,"delta":{"content":"checking fixture now"},"finish_reason":null}]});
            body.push_str(&format!("data: {intro}\n\n"));
        }
        body.push_str(&format!("data: {delta}\n\ndata: [DONE]\n\n"));
        return Some(builder.body(axum::body::Body::from(body)).unwrap());
    }
    None
}

fn post(gateway: &RunningGateway, path: &str) -> RequestBuilder {
    http()
        .post(format!("{}{path}", gateway.http_url()))
        .bearer_auth(gateway.token())
}

fn get(gateway: &RunningGateway, path: &str) -> RequestBuilder {
    http()
        .get(format!("{}{path}", gateway.http_url()))
        .bearer_auth(gateway.token())
}

async fn send(request: RequestBuilder, expected: StatusCode) -> Value {
    let response = request.timeout(HTTP_TIMEOUT).send().await.unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, expected, "{body}");
    body
}

// A reqwest request timeout would keep counting while a tool waits for approval
// or a queued turn waits for a previous one. Bound each phase of the fixture instead.
struct FixtureStream {
    response: reqwest::Response,
    bytes: Vec<u8>,
}

impl FixtureStream {
    async fn open(request: RequestBuilder) -> Self {
        let (client, request) = request.build_split();
        let request = request.unwrap();
        assert!(
            request.timeout().is_none(),
            "SSE must not have a request-wide deadline"
        );
        let response = timeout(HTTP_TIMEOUT, client.execute(request))
            .await
            .expect("timed out waiting for stream headers")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );
        Self {
            response,
            bytes: Vec::new(),
        }
    }

    fn headers(&self) -> &reqwest::header::HeaderMap {
        self.response.headers()
    }

    async fn read_chunk(&mut self) -> bool {
        let next = timeout(HTTP_TIMEOUT, self.response.chunk())
            .await
            .expect("stream stopped making progress")
            .unwrap();
        let Some(chunk) = next else {
            return false;
        };
        assert!(
            self.bytes.len() + chunk.len() <= 64 * 1024,
            "fixture stream exceeded 64 KiB"
        );
        self.bytes.extend_from_slice(&chunk);
        true
    }

    async fn expect_text(&mut self, text: &str) {
        timeout(Duration::from_secs(10), async {
            while !String::from_utf8_lossy(&self.bytes).contains(text) {
                assert!(self.read_chunk().await, "stream ended before {text:?}");
            }
        })
        .await
        .expect("first text was buffered behind the provider gate");
    }

    async fn finish(mut self) -> String {
        // Keep-alives can satisfy every read without ever reaching EOF.
        timeout(Duration::from_secs(90), async {
            while self.read_chunk().await {}
        })
        .await
        .expect("stream did not terminate");
        String::from_utf8(self.bytes).unwrap()
    }
}

fn data(frames: &str) -> Vec<Value> {
    frames
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|line| *line != "[DONE]")
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn responses_bind_session_payload_and_profile_across_restart() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let key = "secret-key-must-stay-private";
    let body = json!({"model":MODEL,"instructions":"style sentinel","input":[
        {"role":"user","type":"message","content":[{"type":"input_text","text":"stored question"}]}]});
    let retry = |g: &RunningGateway| post(g, "/v1/responses").header("Idempotency-Key", key);
    let first = send(retry(&gateway).json(&body), StatusCode::OK).await;
    assert_eq!(first["object"], "response");
    assert_eq!(first["status"], "completed");
    assert_eq!(first["model"], MODEL);
    assert_eq!(first["output"][0]["content"][0]["text"], REPLY);
    assert_eq!(first["usage"]["input_tokens"], 11);
    assert_eq!(first["usage"]["output_tokens"], 5);
    assert_eq!(first["usage"]["total_tokens"], 16);
    assert!(provider.provider_messages().contains("style sentinel"));
    assert!(!first.to_string().contains(key));
    let id = first["id"].as_str().unwrap();
    assert!(id.starts_with("resp_"));
    let path = format!("/v1/responses/{id}");
    let session = first["mercury"]["session_id"].as_str().unwrap();
    gateway.shutdown().await.unwrap();

    let gateway = launch(home.path(), &provider).await;
    assert_eq!(send(get(&gateway, &path), StatusCode::OK).await, first);
    assert_eq!(
        send(retry(&gateway).json(&body), StatusCode::OK).await,
        first
    );
    let changed = send(
        retry(&gateway).json(&json!({"input":"changed"})),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(changed["error"]["code"], "admission_conflict");
    let mut background = body.clone();
    background["background"] = json!(true);
    send(retry(&gateway).json(&background), StatusCode::CONFLICT).await;
    send(
        post(&gateway, &format!("{path}/cancel")),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
    let next = send(
        post(&gateway, "/v1/responses")
            .header(SESSION_HEADER, session)
            .json(&json!({"input":"and next"})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(next["mercury"]["session_id"], session);
    assert_ne!(next["id"], id);
    assert!(provider.provider_messages().contains("stored question"));
    assert_eq!(send(get(&gateway, &path), StatusCode::OK).await, first);
    gateway.shutdown().await.unwrap();

    let other = TempDir::new().unwrap();
    let other_gateway = launch(other.path(), &provider).await;
    for request in [
        get(&other_gateway, &path),
        post(&other_gateway, &format!("{path}/cancel")),
    ] {
        let error = send(request, StatusCode::NOT_FOUND).await;
        assert_eq!(error["error"]["code"], "response_not_found");
    }
    other_gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn retrieval_stream_replays_the_stored_response_without_another_turn() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let stored = send(
        post(&gateway, "/v1/responses").json(&json!({"input":"retrieve this"})),
        StatusCode::OK,
    )
    .await;
    let path = format!("/v1/responses/{}", stored["id"].as_str().unwrap());
    let retrieve = |query: &str| get(&gateway, &format!("{path}?{query}"));
    assert_eq!(send(retrieve("stream=false"), StatusCode::OK).await, stored);
    let stream = FixtureStream::open(retrieve("stream=true")).await;
    assert_eq!(
        stream.headers()[SESSION_HEADER],
        stored["mercury"]["session_id"].as_str().unwrap()
    );
    let frames = stream.finish().await;
    let events = data(&frames);
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events[0]["response"]["id"], stored["id"]);
    let text: String = events
        .iter()
        .filter_map(|event| event["delta"].as_str())
        .collect();
    assert_eq!(text, REPLY);
    assert_eq!(events.last().unwrap()["type"], "response.completed");
    assert_eq!(events.last().unwrap()["response"], stored);
    let invalid = send(retrieve("stream=invalid"), StatusCode::BAD_REQUEST).await;
    assert_eq!(invalid["error"]["param"], "query");
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn streams_deliver_before_settlement_and_complete_once() {
    for chat in [false, true] {
        let home = TempDir::new().unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let provider = Provider::start_gated(release.clone()).await;
        let gateway = launch(home.path(), &provider).await;
        let previous = send(
            post(&gateway, "/v1/responses").json(&json!({"input":"evict old events"})),
            StatusCode::OK,
        )
        .await;
        assert_eq!(previous["output"][0]["content"][0]["text"], "x".repeat(650));
        let session = previous["mercury"]["session_id"].as_str().unwrap();
        let request = if chat {
            post(&gateway, "/v1/chat/completions").json(&json!({"stream":true,
                "messages":[{"role":"user","content":"incremental sentinel"}]}))
        } else {
            post(&gateway, "/v1/responses")
                .json(&json!({"input":"incremental sentinel","stream":true}))
        };
        let mut stream = FixtureStream::open(request.header(SESSION_HEADER, session)).await;
        assert_eq!(stream.headers()["cache-control"], "no-store");
        assert_eq!(stream.headers()[SESSION_HEADER], session);
        stream.expect_text(FIRST).await;
        release.store(true, Ordering::Relaxed);
        let frames = stream.finish().await;
        let events = data(&frames);
        if chat {
            assert_eq!(events[0]["choices"][0]["delta"]["role"], "assistant");
            assert_eq!(
                events.last().unwrap()["choices"][0]["finish_reason"],
                "stop"
            );
            assert_eq!(frames.matches("data: [DONE]").count(), 1);
            let text: String = events
                .iter()
                .filter_map(|e| e["choices"][0]["delta"]["content"].as_str())
                .collect();
            assert_eq!(text, format!("{FIRST}{LAST}"));
        } else {
            assert_eq!(events[0]["type"], "response.created");
            assert_eq!(events[1]["type"], "response.in_progress");
            for (sequence, event) in events.iter().enumerate() {
                assert_eq!(event["sequence_number"], sequence);
            }
            let text: String = events.iter().filter_map(|e| e["delta"].as_str()).collect();
            assert_eq!(text, format!("{FIRST}{LAST}"));
            assert_eq!(events.last().unwrap()["type"], "response.completed");
            let result = &events.last().unwrap()["response"];
            assert_eq!(result["output"][0]["content"][0]["text"], text);
            let id = result["id"].as_str().unwrap();
            assert_eq!(
                send(
                    get(&gateway, &format!("/v1/responses/{id}")),
                    StatusCode::OK
                )
                .await,
                *result
            );
        }
        gateway.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn chat_usage_is_an_opt_in_final_chunk() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let request = post(&gateway, "/v1/chat/completions").json(&json!({
        "messages":[{"role":"user","content":"usage"}],"stream":true,
        "stream_options":{"include_usage":true}}));
    let frames = FixtureStream::open(request).await.finish().await;
    let events = data(&frames);
    let last = events.last().unwrap();
    assert_eq!(last["choices"], json!([]));
    assert_eq!(last["usage"]["total_tokens"], 16);
    assert_eq!(
        events[events.len() - 2]["choices"][0]["finish_reason"],
        "stop"
    );
    assert!(frames.trim_end().ends_with("data: [DONE]"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn bad_capabilities_models_and_anonymous_requests_never_reach_inference() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    for (key, value) in [
        ("tools", json!([{"type":"web_search"}])),
        ("store", json!(false)),
        ("background", json!("false")),
        ("stream", json!(1)),
        ("previous_response_id", json!("resp_hidden")),
        ("temperature", json!(0.1)),
        ("text", json!({"format":{"type":"json_schema"}})),
        (
            "input",
            json!([{"type":"function_call_output","output":"secret"}]),
        ),
    ] {
        let mut body = json!({"input":"answer"});
        body[key] = value;
        let result = send(
            post(&gateway, "/v1/responses").json(&body),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(result["error"]["param"], key, "{result}");
        assert!(!result.to_string().contains("secret"));
    }
    let wrong = send(
        post(&gateway, "/v1/responses").json(&json!({"input":"answer","model":"unknown"})),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(wrong["error"]["code"], "model_not_found");
    let result = send(
        get(&gateway, "/v1/responses/resp_invalid"),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(result["error"]["code"], "response_not_found");
    for request in [
        http().post(format!("{}/v1/responses", gateway.http_url())),
        http().get(format!("{}/v1/responses/resp_missing", gateway.http_url())),
        http().post(format!(
            "{}/v1/responses/resp_missing/cancel",
            gateway.http_url()
        )),
    ] {
        let response = request
            .bearer_auth("invalid")
            .timeout(HTTP_TIMEOUT)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    gateway.shutdown().await.unwrap();
}

fn assert_terminal(frames: &str, kind: &str, stored: &Value, text: &str) {
    let events = data(frames);
    assert!(!frames.contains("data: [DONE]"));
    let names = frames
        .lines()
        .filter_map(|line| line.strip_prefix("event: "));
    assert!(
        names.eq(events.iter().map(|event| event["type"].as_str().unwrap())),
        "{frames}"
    );
    let deltas: String = events
        .iter()
        .filter_map(|event| event["delta"].as_str())
        .collect();
    assert_eq!(deltas, text);
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events[0]["response"]["id"], stored["id"]);
    for (sequence, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], sequence);
    }
    let terminal: Vec<_> = events
        .iter()
        .filter(|event| {
            matches!(
                event["type"].as_str(),
                Some("response.completed" | "response.incomplete" | "response.failed" | "error")
            )
        })
        .collect();
    assert_eq!(terminal.len(), 1, "{events:?}");
    assert_eq!(terminal[0], events.last().unwrap());
    assert_eq!(terminal[0]["type"], kind);
    assert_eq!(terminal[0]["response"], *stored);
}

#[tokio::test]
async fn background_cancellation_stays_terminal_on_keyed_retry() {
    let home = TempDir::new().unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let provider = Provider::start_gated(release.clone()).await;
    let gateway = launch(home.path(), &provider).await;
    let start = |gateway: &RunningGateway| {
        post(gateway, "/v1/responses")
            .header("Idempotency-Key", "cancel-test")
            .json(&json!({"input":"incremental sentinel","background":true}))
    };
    let response = send(start(&gateway), StatusCode::OK).await;
    assert!(matches!(
        response["status"].as_str(),
        Some("queued" | "in_progress")
    ));
    let path = format!("/v1/responses/{}", response["id"].as_str().unwrap());
    let cancel = |gateway: &RunningGateway| post(gateway, &format!("{path}/cancel"));
    let observe = |gateway: &RunningGateway| get(gateway, &format!("{path}?stream=true"));
    let mut live = FixtureStream::open(observe(&gateway)).await;
    live.expect_text(FIRST).await;
    let result = send(cancel(&gateway), StatusCode::OK).await;
    assert_eq!(result["status"], "cancelled", "{result}");
    assert_eq!(result["output"], json!([]));
    assert_terminal(&live.finish().await, "response.incomplete", &result, FIRST);
    assert_eq!(send(get(&gateway, &path), StatusCode::OK).await, result);
    assert_eq!(send(start(&gateway), StatusCode::OK).await, result);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
    gateway.shutdown().await.unwrap();

    let gateway = launch(home.path(), &provider).await;
    let replay = FixtureStream::open(observe(&gateway)).await.finish().await;
    assert_terminal(&replay, "response.incomplete", &result, "");
    assert_eq!(send(start(&gateway), StatusCode::OK).await, result);
    let session = response["mercury"]["session_id"].as_str().unwrap();
    let mut next = FixtureStream::open(
        post(&gateway, "/v1/responses")
            .header(SESSION_HEADER, session)
            .json(&json!({"input":"incremental sentinel","background":true,"stream":true})),
    )
    .await;
    next.expect_text(FIRST).await;

    // Cancel a request behind the active one before it reaches the provider.
    let queued = |gateway: &RunningGateway| {
        post(gateway, "/v1/responses")
            .header(SESSION_HEADER, session)
            .header("Idempotency-Key", "queued-cancel")
            .json(&json!({"input":"must stay queued","background":true}))
    };
    let waiting = send(queued(&gateway), StatusCode::OK).await;
    assert_eq!(waiting["status"], "queued");
    let queued_path = format!("/v1/responses/{}", waiting["id"].as_str().unwrap());
    let stopped = send(
        post(&gateway, &format!("{queued_path}/cancel")),
        StatusCode::OK,
    )
    .await;
    assert_eq!(stopped["status"], "cancelled");
    assert_eq!(stopped["id"], waiting["id"]);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);

    // A delayed cancellation for the old response must leave the current turn running.
    assert_eq!(send(cancel(&gateway), StatusCode::OK).await, result);
    release.store(true, Ordering::Relaxed);
    let events = data(&next.finish().await);
    let last = &events.last().unwrap()["response"];
    assert_ne!(last["id"], result["id"]);
    assert_eq!(last["mercury"]["session_id"], session);
    assert_eq!(last["status"], "completed", "{events:?}");
    assert_eq!(
        last["output"][0]["content"][0]["text"],
        format!("{FIRST}{LAST}")
    );
    // A completed foreground turn in this session waits behind any work still
    // queued. Repeat after restart to catch a cancellation lost on disk.
    let mut gateway = gateway;
    for (restart, expected) in [(false, 3), (true, 4)] {
        if restart {
            gateway.shutdown().await.unwrap();
            gateway = launch(home.path(), &provider).await;
        }
        let barrier = send(
            post(&gateway, "/v1/responses")
                .header(SESSION_HEADER, session)
                .json(&json!({"input":"queued second"})),
            StatusCode::OK,
        )
        .await;
        assert_eq!(barrier["status"], "completed", "{barrier}");
        assert_eq!(barrier["mercury"]["session_id"], session);
        assert_eq!(
            barrier["output"][0]["content"][0]["text"],
            "answer to queued second"
        );
        assert_eq!(send(get(&gateway, &path), StatusCode::OK).await, result);
        assert_eq!(send(start(&gateway), StatusCode::OK).await, result);
        assert_eq!(
            send(get(&gateway, &queued_path), StatusCode::OK).await,
            stopped
        );
        assert_eq!(send(queued(&gateway), StatusCode::OK).await, stopped);
        assert_eq!(provider.requests.load(Ordering::Relaxed), expected);
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_response_replays_one_terminal_error_after_restart() {
    check_failed_replay("declined by fixture", "").await;
    check_failed_replay("fail after delta", FIRST).await;
}

async fn check_failed_replay(input: &str, partial: &str) {
    let home = TempDir::new().unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let provider = Provider::start_gated(release.clone()).await;
    let gateway = launch(home.path(), &provider).await;
    let request = |gateway: &RunningGateway, stream: bool| {
        post(gateway, "/v1/responses")
            .header("Idempotency-Key", "failed-turn")
            .json(&json!({"input":input,"stream":stream}))
    };
    let mut stream = FixtureStream::open(request(&gateway, true)).await;
    if !partial.is_empty() {
        stream.expect_text(partial).await;
        release.store(true, Ordering::Relaxed);
    }
    let live = stream.finish().await;
    let events = data(&live);
    let path = format!(
        "/v1/responses/{}",
        events[0]["response"]["id"].as_str().unwrap()
    );
    let stored = send(get(&gateway, &path), StatusCode::OK).await;
    assert_eq!(stored["status"], "failed", "{events:?}");
    assert_eq!(stored["error"]["code"], "server_error");
    assert_eq!(stored["output"], json!([]));
    assert_terminal(&live, "response.failed", &stored, partial);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
    gateway.shutdown().await.unwrap();

    let gateway = launch(home.path(), &provider).await;
    assert_eq!(send(get(&gateway, &path), StatusCode::OK).await, stored);
    assert_eq!(send(request(&gateway, false), StatusCode::OK).await, stored);
    let replay = FixtureStream::open(request(&gateway, true))
        .await
        .finish()
        .await;
    assert_terminal(&replay, "response.failed", &stored, "");
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
    gateway.shutdown().await.unwrap();
}

async fn approve_marker(gateway: &RunningGateway, session: &str, admission: &str) {
    let path = format!("/api/sessions/{session}/runs/{admission}");
    let pending = timeout(Duration::from_secs(12), async {
        loop {
            let state = send(get(gateway, &path), StatusCode::OK).await;
            if let Some(request) = state["open_requests"].get(0) {
                break request.clone();
            }
            assert_ne!(state["receipt"]["status"], "terminal", "{state}");
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let prompt = pending["prompt_id"].as_str().unwrap();
    let approval = format!("{path}/approvals/{prompt}");
    let generation = pending["execution_generation"].as_u64().unwrap();
    let answer = |generation: u64| {
        post(gateway, &approval).json(&json!({
            "choice":"once","execution_generation":generation
        }))
    };
    let stale: Value = answer(generation.saturating_sub(1))
        .timeout(HTTP_TIMEOUT)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stale["error"]["data"]["reason"], "stale_generation");
    let accepted = send(answer(generation), StatusCode::OK).await;
    assert_eq!(accepted["status"], "resolved");
}

#[tokio::test]
async fn disconnect_during_native_tool_execution_and_replay_only_one_effect() {
    let home = TempDir::new().unwrap();
    let library = Library::open(home.path()).unwrap();
    let changes = json!({"approval_mode":"manual"});
    mercury_engine::settings::ProfileSettings::update(&library, changes.as_object().unwrap())
        .unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let request = |owner: &RunningGateway, stream: bool| {
        post(owner, "/v1/responses")
            .header("Idempotency-Key", "tool-retry")
            .json(&json!({"input":"approval fixture","background":true,"stream":stream}))
    };
    let stream = FixtureStream::open(request(&gateway, true)).await;
    let session = stream.headers()[SESSION_HEADER].to_str().unwrap();
    let admission = stream.headers()["x-mercury-admission-id"].to_str().unwrap();
    let marker = library
        .session_dir(session)
        .unwrap()
        .join("workspace/fixture-marker.txt");
    assert!(!marker.exists());
    approve_marker(&gateway, session, admission).await;
    timeout(Duration::from_secs(12), async {
        while !marker.exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    drop(stream);
    let replay = FixtureStream::open(request(&gateway, true)).await;
    let frames = replay.finish().await;
    assert!(!frames.contains("fixture-marker.txt"));
    let events = data(&frames);
    assert_eq!(
        events
            .iter()
            .filter(|v| v["type"] == "response.completed")
            .count(),
        1
    );
    let response = &events.last().unwrap()["response"];
    let output = response["output"].as_array().unwrap();
    assert_eq!(output.len(), 3, "{response}");
    assert_eq!(output[0]["content"][0]["text"], REPLY);
    assert_eq!(output[1]["type"], "function_call");
    assert_eq!(output[1]["name"], "terminal");
    assert_eq!(output[1]["arguments"], "{}");
    assert_eq!(output[2]["type"], "function_call_output");
    assert_eq!(output[2]["call_id"], output[1]["call_id"]);
    let summary: Value = serde_json::from_str(output[2]["output"].as_str().unwrap()).unwrap();
    assert_eq!(summary, json!({"approved":true,"redacted":true}));
    gateway.shutdown().await.unwrap();
    let gateway = launch(home.path(), &provider).await;
    assert_eq!(
        send(request(&gateway, false), StatusCode::OK).await,
        *response
    );
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
    assert_eq!(std::fs::read_to_string(marker).unwrap().trim(), "marker");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn queued_responses_keep_individual_answers_and_usage() {
    for background in [false, true] {
        let home = TempDir::new().unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let provider = Provider::start_gated(release.clone()).await;
        let gateway = launch(home.path(), &provider).await;
        let held = send(
            post(&gateway, "/v1/responses")
                .json(&json!({"input":"hold this turn","background":true})),
            StatusCode::OK,
        )
        .await;
        wait_for_provider_requests(&provider, 1).await;
        let mut pending = vec![];
        for (input, count) in [("queued first", 7), ("queued second", 13)] {
            let request = post(&gateway, "/v1/responses")
                .header(
                    SESSION_HEADER,
                    held["mercury"]["session_id"].as_str().unwrap(),
                )
                .header("Idempotency-Key", format!("queue-{count}"))
                .json(&json!({"input":input,"stream":true,"background":background}));
            pending.push((FixtureStream::open(request).await, input, count));
        }
        assert_ne!(
            pending[0].0.headers()["x-mercury-admission-id"],
            pending[1].0.headers()["x-mercury-admission-id"]
        );
        assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
        release.store(true, Ordering::Relaxed);
        for (stream, input, count) in pending {
            let events = data(&stream.finish().await);
            let completed = &events.last().unwrap()["response"];
            assert_eq!(completed["status"], "completed", "{events:?}");
            assert_eq!(
                completed["output"][0]["content"][0]["text"],
                format!("answer to {input}"),
                "{completed}"
            );
            assert_eq!(completed["usage"]["output_tokens"], count);
            let path = format!("/v1/responses/{}", completed["id"].as_str().unwrap());
            assert_eq!(send(get(&gateway, &path), StatusCode::OK).await, *completed);
        }
        assert_eq!(provider.requests.load(Ordering::Relaxed), 3);
        gateway.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn live_tool_messages_match_lookup_and_keyed_replay_after_restart() {
    let home = TempDir::new().unwrap();
    let library = Library::open(home.path()).unwrap();
    let changes = json!({"approval_mode":"manual"});
    mercury_engine::settings::ProfileSettings::update(&library, changes.as_object().unwrap())
        .unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let request = |owner: &RunningGateway, stream: bool| {
        post(owner, "/v1/responses")
            .header("Idempotency-Key", "narration")
            .json(&json!({"input":"narrated approval","background":true,"stream":stream}))
    };
    let mut stream = FixtureStream::open(request(&gateway, true)).await;
    let session = stream.headers()[SESSION_HEADER]
        .to_str()
        .unwrap()
        .to_owned();
    let admission = stream.headers()["x-mercury-admission-id"]
        .to_str()
        .unwrap()
        .to_owned();
    stream.expect_text("checking fixture now").await;
    approve_marker(&gateway, &session, &admission).await;
    let frames = stream.finish().await;
    assert!(!frames.contains("fixture-marker.txt"));
    let events = data(&frames);
    let completed = &events.last().unwrap()["response"];
    let items = events
        .iter()
        .filter(|event| event["type"] == "response.output_item.done")
        .map(|event| event["item"].clone())
        .collect::<Vec<_>>();
    assert_eq!(items.len(), 4, "{completed}");
    assert_eq!(items[0]["content"][0]["text"], "checking fixture now");
    assert_eq!(items[1]["content"][0]["text"], REPLY);
    let run = completed["mercury"]["run_id"].as_str().unwrap();
    assert_eq!(items[0]["id"], format!("msg_{run}"));
    assert_eq!(items[1]["id"], format!("msg_{run}_1"));
    assert_eq!(completed["output"], json!(items));
    let path = format!("/v1/responses/{}", completed["id"].as_str().unwrap());
    assert_eq!(send(get(&gateway, &path), StatusCode::OK).await, *completed);
    gateway.shutdown().await.unwrap();
    let gateway = launch(home.path(), &provider).await;
    assert_eq!(send(get(&gateway, &path), StatusCode::OK).await, *completed);
    assert_eq!(
        send(request(&gateway, false), StatusCode::OK).await,
        *completed
    );
    let frames = FixtureStream::open(request(&gateway, true))
        .await
        .finish()
        .await;
    let replay = data(&frames);
    assert_eq!(replay.last().unwrap()["response"], *completed);
    assert_eq!(
        replay
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .map(|event| event["item"].clone())
            .collect::<Vec<_>>(),
        items
    );
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
    gateway.shutdown().await.unwrap();
}

// The foreground terminal runs Bash, including Git Bash on Windows. Only a
// tool still running after the retry can respond to the observer's probe.
fn paused_marker() -> &'static str {
    r#"echo marker >> fixture-marker.txt || exit 1
for ((i=0; i<300; i++)); do
    if [ -f fixture-release ]; then break; fi
    if [ -f fixture-probe ]; then echo waiting > fixture-waiting; fi
    sleep 0.05
done
test -f fixture-release"#
}

async fn wait_for_file(path: &std::path::Path) {
    timeout(Duration::from_secs(15), async {
        while !path.try_exists().unwrap() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("tool did not create {}", path.display()));
}

fn terminal_result(provider: &Provider) -> Value {
    let requests = provider.bodies.lock().unwrap();
    let tool = requests[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(tool["role"], "tool");
    serde_json::from_str(tool["content"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn unattended_chat_declines_a_tool_that_requires_approval() {
    let home = TempDir::new().unwrap();
    let library = Library::open(home.path()).unwrap();
    let changes = json!({"approval_mode":"manual", "plugin_auto_update":false});
    mercury_engine::settings::ProfileSettings::update(&library, changes.as_object().unwrap())
        .unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let request = post(&gateway, "/v1/chat/completions")
        .json(&json!({"model":MODEL, "messages":[{"role":"user","content":"approval fixture"}]}));
    let reply = send(request, StatusCode::OK).await;
    assert_eq!(reply["choices"][0]["finish_reason"], "stop");
    let session = reply["mercury"]["session_id"].as_str().unwrap();
    let marker = library
        .session_dir(session)
        .unwrap()
        .join("workspace/fixture-marker.txt");
    assert!(!marker.exists());
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
    let result = terminal_result(&provider);
    assert!(result["error"].as_str().unwrap().contains("denied"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn chat_stream_reconnect_during_tool_execution_has_one_workspace_effect() {
    let home = TempDir::new().unwrap();
    let library = Library::open(home.path()).unwrap();
    // Only the fixed fixture responder can produce a command in this profile.
    let changes = json!({"approval_mode":"off", "plugin_auto_update":false});
    mercury_engine::settings::ProfileSettings::update(&library, changes.as_object().unwrap())
        .unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let provider = Provider::start_gated(release.clone()).await;
    let gateway = launch(home.path(), &provider).await;
    let request = || {
        post(&gateway, "/v1/chat/completions")
            .header("Idempotency-Key", "chat-tool-reconnect")
            .json(&json!({"stream":true,"model":MODEL,
            "messages":[{"role":"user","content":"chat disconnect"}]}))
    };
    let mut first = FixtureStream::open(request()).await;
    let session = first.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    let admission = first.headers()["x-mercury-admission-id"]
        .to_str()
        .unwrap()
        .to_owned();
    first.expect_text("checking fixture now").await;
    let marker = library
        .session_dir(&session)
        .unwrap()
        .join("workspace/fixture-marker.txt");
    wait_for_file(&marker).await;
    // The effect exists, but the tool result has not reached the model.
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
    drop(first);
    for retry in 0..2 {
        // The first retry joins the active turn. Do not start the second
        // request until the resumed stream has actually reached DONE.
        let mut stream = FixtureStream::open(request()).await;
        assert_eq!(stream.headers()[SESSION_HEADER], session.as_str());
        assert_eq!(
            stream.headers()["x-mercury-admission-id"],
            admission.as_str()
        );
        if retry == 0 {
            stream.expect_text("checking fixture now").await;
            std::fs::write(marker.with_file_name("fixture-probe"), "probe").unwrap();
            wait_for_file(&marker.with_file_name("fixture-waiting")).await;
            assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
            std::fs::write(marker.with_file_name("fixture-release"), "resume").unwrap();
            release.store(true, Ordering::Release);
        }
        let frames = stream.finish().await;
        let deltas = data(&frames);
        let content = deltas
            .iter()
            .filter_map(|v| v["choices"][0]["delta"]["content"].as_str())
            .collect::<String>();
        if retry == 0 {
            assert_eq!(
                content.matches("checking fixture now").count(),
                1,
                "{content}"
            );
            assert_eq!(content.matches(REPLY).count(), 1, "{content}");
            assert!(content.ends_with(REPLY));
        } else {
            // A settled Chat receipt retains just the final assistant segment.
            assert_eq!(content, REPLY);
        }
        assert_eq!(
            deltas
                .iter()
                .filter(|v| v["choices"][0]["finish_reason"] == "stop")
                .count(),
            1
        );
        assert_eq!(frames.matches("data: [DONE]").count(), 1);
        assert!(!frames.contains("fixture-marker.txt"));
    }
    assert_eq!(library.sessions(None).unwrap().len(), 1);
    assert_eq!(std::fs::read_to_string(marker).unwrap().trim(), "marker");
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
    let result = terminal_result(&provider);
    assert_eq!(result["exit_code"], 0, "{result}");
    assert!(result["error"].is_null(), "{result}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_response_id_continuation_has_a_replayable_session_header_alternative() {
    for streaming in [false, true] {
        let home = TempDir::new().unwrap();
        let provider = Provider::start().await;
        let gateway = launch(home.path(), &provider).await;
        let first = send(
            post(&gateway, "/v1/responses").json(&json!({"input":"stored question"})),
            StatusCode::OK,
        )
        .await;
        let session = first["mercury"]["session_id"].as_str().unwrap();
        let body = json!({"input":"and next","stream":streaming});
        let mut rejected = body.clone();
        rejected["previous_response_id"] = first["id"].clone();
        for request in [
            post(&gateway, "/v1/responses"),
            post(&gateway, "/v1/responses").header(SESSION_HEADER, session),
        ] {
            let error = send(
                request
                    .header("Idempotency-Key", "next-turn")
                    .json(&rejected),
                StatusCode::BAD_REQUEST,
            )
            .await;
            assert_eq!(error["error"]["code"], "unsupported_parameter");
            assert_eq!(error["error"]["param"], "previous_response_id");
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(SESSION_HEADER)
            );
        }
        assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
        assert_eq!(Library::open(home.path()).unwrap().sessions(None).unwrap().len(), 1);
        let request = post(&gateway, "/v1/responses")
            .header(SESSION_HEADER, session)
            .header("Idempotency-Key", "next-turn")
            .json(&body);
        let next = if streaming {
            let frames = FixtureStream::open(request).await.finish().await;
            let events = data(&frames);
            events.last().unwrap()["response"].clone()
        } else {
            send(request, StatusCode::OK).await
        };
        assert_eq!(next["mercury"]["session_id"], session);
        assert_ne!(next["id"], first["id"]);
        let messages = provider.bodies.lock().unwrap().last().unwrap()["messages"].clone();
        let text = messages.to_string();
        assert!(text.contains("stored question"), "{messages}");
        assert!(text.contains(REPLY), "{messages}");
        assert!(text.contains("and next"), "{messages}");
        let session = session.to_owned();
        gateway.shutdown().await.unwrap();
        let gateway = launch(home.path(), &provider).await;
        let replay = send(
            post(&gateway, "/v1/responses")
                .header(SESSION_HEADER, &session)
                .header("Idempotency-Key", "next-turn")
                .json(&json!({"input":"and next"})),
            StatusCode::OK,
        )
        .await;
        assert_eq!(replay, next);
        assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
        let models = send(get(&gateway, "/v1/models"), StatusCode::OK).await;
        assert_eq!(
            models["data"][0]["mercury_capabilities"]["previous_response_id"],
            false
        );
        assert_eq!(
            models["data"][0]["mercury_capabilities"]["continuation_header"],
            SESSION_HEADER
        );
        gateway.shutdown().await.unwrap();
    }
}
