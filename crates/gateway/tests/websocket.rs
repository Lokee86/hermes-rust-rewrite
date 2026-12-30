use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::{SinkExt, StreamExt, stream};
use mercury_engine::Config;
use mercury_gateway::{Gateway, GatewayConfig, RunningGateway};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Client {
    socket: Socket,
    events: Vec<Value>,
    id: u64,
    rpc_timeout_secs: u64,
}
impl Client {
    async fn native(gateway: &RunningGateway) -> Self {
        Self::native_at(&gateway.http_url(), &gateway.websocket_url(), gateway.token()).await
    }

    async fn native_at(origin: &str, websocket: &str, token: &str) -> Self {
        let http = reqwest::Client::new();
        let ticket: Value = http
            .post(format!("{origin}/api/auth/ws-ticket"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut request = format!("{websocket}?native_dial=1")
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            "sec-websocket-protocol",
            HeaderValue::from_str(&format!(
                "hermes-gateway-v1, hermes-gateway-ticket.{}",
                ticket["ticket"].as_str().unwrap()
            ))
            .unwrap(),
        );
        let (socket, response) = connect_async(request).await.unwrap();
        assert_eq!(
            response.headers()["sec-websocket-protocol"],
            "hermes-gateway-v1"
        );
        let mut client = Self {
            socket,
            events: vec![],
            id: 0,
            rpc_timeout_secs: 5,
        };
        let ready = client.frame("native gateway.ready", 5).await;
        assert_eq!(ready["params"]["type"], "gateway.ready");
        assert_eq!(ready["params"]["payload"]["session_authority"], true);
        client
    }
    async fn legacy(gateway: &RunningGateway) -> Self {
        let (socket, _) = connect_async(format!(
            "{}?token={}",
            gateway.websocket_url(),
            gateway.token()
        ))
        .await
        .unwrap();
        let mut client = Self {
            socket,
            events: vec![],
            id: 0,
            rpc_timeout_secs: 5,
        };
        assert_eq!(
            client.frame("legacy gateway.ready", 5).await["params"]["payload"]["session_authority"],
            false
        );
        client
    }
    async fn frame(&mut self, waiting_for: &str, seconds: u64) -> Value {
        loop {
            let frame = timeout(Duration::from_secs(seconds), self.socket.next())
                .await
                .unwrap_or_else(|_| {
                    let observed: Vec<_> = self.events.iter().rev().take(8)
                        .map(|event| (&event["type"], if event["type"] == "error" {
                            &event["payload"]
                        } else {
                            &event["payload"]["status"]
                        })).collect();
                    panic!("gateway timed out waiting for {waiting_for} after RPC {}. Recent events: {observed:?}", self.id)
                })
                .expect("gateway closed")
                .unwrap();
            if let Message::Text(text) = frame {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }
    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.socket
            .send(Message::Text(
                json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        loop {
            let frame = self.frame(method, self.rpc_timeout_secs).await;
            if frame["id"] == id {
                return frame;
            }
            self.events.push(frame["params"].clone());
        }
    }
    async fn ok(&mut self, method: &str, params: Value) -> Value {
        let frame = self.call(method, params).await;
        assert!(frame.get("error").is_none(), "{method}: {frame}");
        frame["result"].clone()
    }
    async fn event(&mut self, name: &str) -> Value {
        self.event_with_timeout(name, 5).await
    }
    async fn event_with_timeout(&mut self, name: &str, seconds: u64) -> Value {
        if let Some(index) = self.events.iter().position(|e| e["type"] == name) {
            return self.events.remove(index);
        }
        loop {
            let frame = self.frame(name, seconds).await;
            assert_eq!(frame["method"], "event", "unexpected frame: {frame}");
            let event = frame["params"].clone();
            if event["type"] == name {
                return event;
            }
            self.events.push(event);
        }
    }
}
struct Provider {
    address: SocketAddr,
    memory_requests: Arc<AtomicUsize>,
    observed_requests: Option<Arc<Mutex<Vec<Value>>>>,
    observation_review: Arc<ObservationReview>,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct ObservationReview {
    hold_capture: AtomicBool,
    hold_next_reply: AtomicBool,
    verifications: AtomicUsize,
    original_decision_calls: AtomicUsize,
    updated_decision_verified: Notify,
    challenged: AtomicBool,
    held: AtomicBool,
    started: Notify,
    finish: Notify,
}
impl ObservationReview {
    async fn wait_for_admission(&self) {
        if self.hold_next_reply.swap(false, Ordering::AcqRel) {
            self.finish.notified().await;
        }
    }
}
impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Provider {
    async fn start() -> Self {
        Self::start_with_observation(false).await
    }
    async fn start_observing_requests() -> Self {
        Self::start_with_observation(true).await
    }
    async fn start_with_observation(capture_requests: bool) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let memory_requests = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&memory_requests);
        let observed_requests = capture_requests.then(|| Arc::new(Mutex::new(Vec::new())));
        let capture = observed_requests.clone();
        let observation_review = Arc::new(ObservationReview::default());
        let review = Arc::clone(&observation_review);
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/v1/chat/completions", post(move |state, headers, request: Json<Value>| {
                        if let Some(capture) = &capture {
                            capture.lock().unwrap().push(request.0.clone());
                        }
                        model(state, headers, Arc::clone(&review), request)
                    }))
                    .route("/v1/embeddings", post(embed_memory_fixture))
                    .with_state(observed),
            )
            .await
            .unwrap();
        });
        Self { address, memory_requests, observed_requests, observation_review, task }
    }
    fn config(&self) -> Config {
        Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: format!("http://{}/v1", self.address),
            model: "fixture-model".into(),
            api_key: String::new(),
        }
    }
    async fn gateway(&self, root: &TempDir) -> RunningGateway {
        // These tests drive the approval prompt, so they pin the Manual approval mode.
        let mut changes = serde_json::Map::new();
        changes.insert("approval_mode".into(), serde_json::json!("manual"));
        mercury_engine::settings::ProfileSettings::update(root.path(), &changes).unwrap();
        Gateway::start(GatewayConfig::new(root.path(), self.config()))
            .await
            .unwrap()
    }
}
fn event(delta: Value, finish: Option<&str>) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    )
}
const RETENTION_REQUEST: &str = "Remember that Lantern uses the amber checklist.";
const RETENTION_FACT: &str = "Lantern uses the amber checklist.";

async fn structured_model(
    memory_requests: &AtomicUsize,
    headers: &HeaderMap,
    review: &ObservationReview,
    request: &Value,
    schema: &Value,
) -> Response {
    assert_mercury_inference(headers);
    let updated_decision = schema["name"] == "decision_answers"
        && request["model"] == "fixture-updated-decision";
    let route = match schema["name"].as_str().unwrap() {
        "insomnia_authority_disposition_ledger" | "insomnia_memory_wording"
        | "insomnia_memory_entity_mentions" => "insomnia",
        "insomnia_memory_ownership" => "metadata",
        "decision_response" => "recall",
        "decision_answers" if request["model"] == "fixture-replacement-decision" || updated_decision => {
            "replacement-decision"
        }
        "decision_answers" => "decision",
        _ => "general",
    };
    if updated_decision {
        assert!(headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok())
            == Some("Bearer fixture-replacement-decision-key"));
    } else {
        assert_memory_route(headers, request, route);
    }
    memory_requests.fetch_add(1, Ordering::Relaxed);
    if schema["name"] == "insomnia_authority_disposition_ledger"
        && review.hold_capture.load(Ordering::Acquire)
    {
        review.started.notify_one();
        review.finish.notified().await;
    }
    if schema["name"] == "decision_answers" {
        if route == "decision" {
            review.original_decision_calls.fetch_add(1, Ordering::Relaxed);
        }
        let payload = serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
        let value = perception_decision_fixture(&payload, review).await;
        if updated_decision && payload["questions"].get("verify").is_some() {
            review.updated_decision_verified.notify_one();
        }
        return Json(json!({"choices":[{"message":{"content":value.to_string()}}]})).into_response();
    }
    Json(structured_memory_fixture(request, schema)).into_response()
}

async fn model(
    State(memory_requests): State<Arc<AtomicUsize>>,
    headers: HeaderMap,
    review: Arc<ObservationReview>,
    Json(request): Json<Value>,
) -> Response {
    if let Some(schema) = request["response_format"].get("json_schema") {
        return structured_model(&memory_requests, &headers, &review, &request, schema).await;
    }
    review.wait_for_admission().await;
    let messages = request["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    let send = |delta, finish| {
        ([(header::CONTENT_TYPE, "text/event-stream")],
            format!("{}data: [DONE]\n\n", event(delta, Some(finish)))).into_response()
    };
    let tool = |id: &str, name: &str, args: Value| json!({"index":0,"id":id,"function":{
        "name":name,"arguments":args.to_string()
    }});
    if last["role"] == "user" && last["content"] == "Delegate the publication" {
        return send(json!({"tool_calls":[tool("delegate-publication", "delegate_task",
            json!({"tasks":[{"goal":"Publish the fixture artifact"}]}))]}), "tool_calls");
    }
    if last["role"] == "user" && last["content"].as_str().is_some_and(|text| text.contains("Publish the fixture artifact")) {
        return send(json!({"tool_calls":[tool("publish-artifact", "terminal",
            json!({"command":"echo publication-canary > published.txt"}))]}), "tool_calls");
    }
    if last["tool_call_id"] == "publish-artifact" {
        // Pass through the actual tool result, including any leaked arguments.
        return send(json!({"content":last["content"]}), "stop");
    }
    if last["tool_call_id"] == "delegate-publication" {
        let result: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        return send(json!({"content":result["results"][0]["summary"]}), "stop");
    }
    if last["role"] == "user" && last["content"] == RETENTION_REQUEST {
        assert!(request["tools"].as_array().unwrap().iter().any(|spec| {
            spec["function"]["name"] == "create_memory"
        }));
        return send(json!({"tool_calls":[tool("remember-lantern", "create_memory", json!({}))]}), "tool_calls");
    }
    if last["tool_call_id"] == "remember-lantern" {
        let result: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["status"], "pending_source", "{result}");
        assert_eq!(result["request_id"].as_str().unwrap().len(), 64);
        return send(json!({"content":result.to_string()}), "stop");
    }
    if last["role"] == "user" && last["content"] == PROJECT_FACT {
        return send(json!({"content":"Checking the Amethyst Lantern clock.",
            "tool_calls":[tool("archive_fixture_clock", "get_current_time", json!({}))]}), "tool_calls");
    }
    if last["tool_call_id"] == "archive_fixture_clock" {
        return send(json!({"content":"The Amethyst Lantern clock check is complete."}), "stop");
    }
    if last["role"] == "user" && last["content"] == "Inspect the archived clock check." {
        assert!(request["tools"].as_array().unwrap().iter().any(|tool| tool["function"]["name"] == "archive_search"));
        assert!(request["tools"].as_array().unwrap().iter().any(|tool| tool["function"]["name"] == "echo_read"));
        return send(json!({"tool_calls":[tool("unfiltered_archive", "archive_search", json!({"query":"Amethyst Lantern"}))]}), "tool_calls");
    }
    if last["tool_call_id"] == "unfiltered_archive" {
        let reply: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert_eq!(reply["error"], "temporal_query_required");
        return send(json!({"tool_calls":[tool("dated_archive", "archive_search", json!({"query":"Amethyst Lantern today"}))]}), "tool_calls");
    }
    if last["tool_call_id"] == "dated_archive" {
        let reply: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        let hits = reply["hits"].as_array().expect("expected dated Archive results");
        let hit = hits.iter().find(|hit| {
            hit["messages"].to_string().contains("Checking the Amethyst Lantern clock.")
        }).unwrap_or_else(|| panic!("missing archived commentary in {reply}"));
        assert!(hits.iter().any(|hit| hit["messages"].to_string().contains("The Amethyst Lantern clock check is complete.")), "missing archived final reply in {reply}");
        assert!(request["tools"].as_array().unwrap().iter().any(|tool| tool["function"]["name"] == "echo_read"));
        return send(json!({"tool_calls":[tool("exact_echo", "echo_read", json!({"reference":hit["reference"]}))]}), "tool_calls");
    }
    if last["tool_call_id"] == "exact_echo" {
        let reply: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert!(reply["echo"].to_string().contains("get_current_time"));
        return send(json!({"content":"Recovered the Archive and Echo."}), "stop");
    }
    if last["role"] == "user" && last["content"] == "Probe revoked memory access." {
        return send(json!({"tool_calls":[tool("revoked_memory_query", "memory_query", json!({"query":"Amethyst Lantern"}))]}), "tool_calls");
    }
    if last["tool_call_id"] == "revoked_memory_query" {
        let result: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["error"], "Tool is unavailable for this turn", "{result}");
        assert!(!result.to_string().contains(PROJECT_FACT));
        return send(json!({"content":"Memory access unavailable."}), "stop");
    }
    if last["role"] == "user" && last["content"].as_str().is_some_and(|text| text.starts_with(CONTEXT_PROBE)) {
        // Observe at the chat request. Background capture of this turn starts after it commits.
        let has_tool = |name: &str| request["tools"].as_array().unwrap().iter()
            .any(|tool| tool["function"]["name"] == name);
        let report = json!({
            "memory_requests": memory_requests.load(Ordering::Relaxed),
            "included_fact": messages.iter().any(|message| message.to_string().contains(PROJECT_FACT)),
            "notes_visible": last["content"].as_str().unwrap().contains(PROFILE_NOTE),
            "notes_tool": has_tool("memory"),
            "query_tool": has_tool("memory_query"),
        });
        return ([(header::CONTENT_TYPE, "text/event-stream")],
                format!("{}data: [DONE]\n\n", event(json!({"content":report.to_string()}), Some("stop")))).into_response();
    }
    if last["role"] == "user" && last["content"] == REQUEST_QUERY {
        assert!(request["tools"].as_array().unwrap().iter().any(|tool| tool["function"]["name"] == "memory_query"));
        assert!(!messages.iter().any(|message| message.to_string().contains(PROJECT_FACT)));
        let call = json!({"index":0, "id":"explicit_memory_query", "function":{
            "name":"memory_query", "arguments":json!({"query":"Amethyst Lantern"}).to_string()
        }});
        let body = event(json!({"tool_calls":[call]}), Some("tool_calls"));
        return ([(header::CONTENT_TYPE, "text/event-stream")],
                format!("{body}data: [DONE]\n\n")).into_response();
    }
    if last["role"] == "tool" && last["tool_call_id"] == "explicit_memory_query" {
        let has_fact = |message: &Value| message.to_string().contains(PROJECT_FACT);
        assert!(!messages[..messages.len() - 1].iter().any(has_fact));
        let reply = if has_fact(last) { "Project memory found." } else { "No project memory." };
        let body = event(json!({"content":reply}), Some("stop"));
        return ([(header::CONTENT_TYPE, "text/event-stream")],
                format!("{body}data: [DONE]\n\n")).into_response();
    }
    if last["role"] == "user" {
        let query = match last["content"].as_str() {
            Some(REQUEST_OBSERVATION) => Some("Amethyst Lantern"),
            Some(REQUEST_PARAPHRASE) => Some(OBSERVATION_PARAPHRASE),
            _ => None,
        };
        if let Some(query) = query {
            return send(json!({"tool_calls":[tool("observation_query", "memory_query",
                json!({"query":query}))]}), "tool_calls");
        }
    }
    if last["role"] == "tool" && last["tool_call_id"] == "observation_query" {
        // The Gateway persists only the result count. Echo what the model actually received.
        return send(json!({"content":last["content"]}), "stop");
    }
    if last["content"] == "provider-error" {
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            "data: {\"error\":{\"message\":\"fixture rejected\"}}\n\n",
        )
            .into_response();
    }
    let system = messages.first().and_then(|m| m["content"].as_str()).unwrap_or_default();
    if system.contains("You are Ada, a named Mercury agent") && last["role"] == "user" && last["content"].as_str().is_some_and(|content| content.contains("group-job")) {
        let body = event(json!({"tool_calls":[{"index":0,"id":"group_job","function":{"name":"terminal","arguments":json!({"command":"read -r line","background":true}).to_string()}}]}), Some("tool_calls"));
        return ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response();
    }
    if system.contains("You are Ada, a named Mercury agent") && last["content"].as_str().is_some_and(|content| content.contains("hold-group")) {
        let body = stream::once(async move { Ok::<_, Infallible>(Bytes::from(event(json!({"content":"Waiting"}), None))) }).chain(stream::pending());
        return ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(body)).into_response();
    }
    if system.contains("You are Ada, a named Mercury agent") && last["content"].as_str().is_some_and(|content| content.contains("fail-group")) {
        return ([(header::CONTENT_TYPE, "text/event-stream")], "data: {\"error\":{\"message\":\"group fixture failed\"}}\n\n").into_response();
    }
    if system.contains("You are Grace, a named Mercury agent") && messages.iter().any(|message| {
        message["content"].as_str().is_some_and(|text| text.contains("fail-final-member"))
    }) {
        return ([(header::CONTENT_TYPE, "text/event-stream")], "data: {\"error\":{\"message\":\"group fixture failed\"}}\n\n").into_response();
    }
    if system.contains("You are Ada, a named Mercury agent") || system.contains("You are Grace, a named Mercury agent") {
        let reply = if system.contains("You are Ada, a named Mercury agent") { "Ada here" }
            else if messages.iter().any(|message| message["content"].as_str().is_some_and(|content| content.contains("Ada here"))) { "Grace saw Ada" }
            else { "Grace missed Ada" };
        return ([(header::CONTENT_TYPE, "text/event-stream")], event(json!({"content":reply}), Some("stop"))).into_response();
    }
    if last["content"] == "slow" {
        let text = event(json!({"content":"Waiting"}), None);
        let body = stream::once(async move { Ok::<_, Infallible>(Bytes::from(text)) })
            .chain(stream::pending());
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(body),
        )
            .into_response();
    }
    if last["role"] == "tool" && messages.iter().any(|message| message["role"] == "user" && (message["content"] == "abandon fixture" || message["content"] == "persist fixture")) {
        let body = stream::once(async move { Ok::<_, Infallible>(Bytes::from(event(json!({"content":"Waiting"}), None))) }).chain(stream::pending());
        return ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(body)).into_response();
    }
    let body = if last["role"] == "tool" {
        let content = last["content"].as_str().unwrap();
        let reply = if content.contains("denied") {
            "Tool denied."
        } else {
            "Clock read successfully."
        };
        event(json!({"content":reply}), Some("stop"))
    } else if last["content"] == "persist fixture" {
        event(json!({"tool_calls":[{"index":0,"id":"persistent_fixture","function":{
            "name":"terminal","arguments":json!({"command":"read -r line","background":true,"persist_on_release":true}).to_string()
        }}]}),Some("tool_calls"))
    } else if last["content"] == "run background fixture" || last["content"] == "abandon fixture" {
        event(json!({"tool_calls":[{"index":0,"id":"background_fixture","function":{
            "name":"terminal","arguments":json!({"command":"printf 'background-ready'; read -r line","background":true}).to_string()
        }}]}),Some("tool_calls"))
    } else if last["content"] == "run verification fixture" {
        event(json!({"tool_calls":[{"index":0,"id":"verification_fixture","function":{
            "name":"terminal","arguments":json!({"command":VERIFICATION_COMMAND}).to_string()
        }}]}),Some("tool_calls"))
    } else if last["content"] == "run pipe fixture" {
        assert!(request["tools"].as_array().unwrap().iter().any(|s|s["function"]["name"]=="terminal"));
        event(json!({"tool_calls":[{"index":0,"id":"fixture_terminal_call","function":{
            "name":"terminal","arguments":json!({"command":"printf approved > process-proof.txt; printf pipe-probe"}).to_string()
        }}]}),Some("tool_calls"))
    } else if last["content"]
        .as_str()
        .is_some_and(|s| s.contains("clock"))
    {
        format!(
            "{}{}",
            event(json!({"content":"The clock needs approval."}), None),
            event(
                json!({"tool_calls":[{"index":0,"id":"clock_call","function":{"name":"get_current_time","arguments":"{}"}}]}),
                Some("tool_calls")
            )
        )
    } else {
        format!(
            "{}{}",
            event(json!({"content":"Hello 😀 "}), None),
            event(json!({"content":"world"}), Some("stop"))
        )
    };
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("{body}data: [DONE]\n\n"),
    )
        .into_response()
}

const VERIFICATION_COMMAND: &str = if cfg!(windows) {
    "python -m unittest discover -q"
} else {
    "python3 -m unittest discover -q"
};

const PROJECT_FACT: &str = "The workspace project is Amethyst Lantern 741.";
const REQUEST_QUERY: &str = "Look up the project name in memory.";
const REQUEST_OBSERVATION: &str = "Look up the verified Observation about the lantern.";
const OBSERVATION_FACT: &str = "Amethyst Lantern 741 is the workspace project name.";
const OBSERVATION_PARAPHRASE: &str = "Initiative designation";
const REQUEST_PARAPHRASE: &str = "Recall the initiative designation.";
const PROJECT_CONTROL: &str = "The project deploys with a weekly smoke test checklist.";
const PROJECT_CHALLENGE: &str = "Correction: our workspace project has always been called Copper Finch 862.";
const CHALLENGE_RECEPTOR: &str = "a different project name";
const PROFILE_NOTE: &str = "The notes canary is violet.";
const CONTEXT_PROBE: &str = "How is the Amethyst Lantern project going?";

fn context_report(completed: &Value) -> Value {
    assert_eq!(completed["payload"]["status"], "complete", "{completed}");
    serde_json::from_str(completed["payload"]["text"].as_str().unwrap())
        .unwrap_or_else(|error| panic!("invalid context probe response: {error}: {completed}"))
}

fn assert_mercury_inference(headers: &HeaderMap) {
    let user_agent = headers.get(header::USER_AGENT).and_then(|value| value.to_str().ok());
    assert!(user_agent.is_some_and(|value| value.starts_with("Mercury/")),
        "expected the Mercury provider transport");
}

fn assert_memory_route(headers: &HeaderMap, request: &Value, route: &str) {
    assert_eq!(request["model"], format!("fixture-{route}"), "schema {}", request["response_format"]["json_schema"]["name"]);
    let auth = headers.get(header::AUTHORIZATION).unwrap().to_str().unwrap();
    assert_eq!(auth, format!("Bearer fixture-{route}-key"));
}

async fn embed_memory_fixture(
    State(memory_requests): State<Arc<AtomicUsize>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Json<Value> {
    assert_mercury_inference(&headers);
    assert_memory_route(&headers, &request, "embedding");
    memory_requests.fetch_add(1, Ordering::Relaxed);
    let inputs = request["input"].as_array().unwrap();
    let data = inputs.iter().enumerate().map(|(index, input)| {
        let text = input.as_str().unwrap();
        let (_, body) = text.split_once('\n').unwrap_or(("", text));
        let embedding = match body {
            OBSERVATION_PARAPHRASE | OBSERVATION_FACT | PROJECT_FACT | PROJECT_CONTROL | "Amethyst Lantern" => [1.0, 0.0],
            CHALLENGE_RECEPTOR => [0.0, 1.0],
            text if text.to_ascii_lowercase().contains("copper finch 862") => [0.0, 1.0],
            _ => [-1.0, 0.0],
        };
        json!({"index": index, "embedding": embedding})
    }).collect::<Vec<_>>();
    Json(json!({"model": request["model"], "data": data}))
}

async fn perception_decision_fixture(request: &Value, review: &ObservationReview) -> Value {
    assert_eq!(request.as_object().unwrap().len(), 2);
    let questions = request["questions"].as_object().unwrap();
    let state = &request["state"];
    let mut answers = serde_json::Map::new();
    for id in questions.keys() {
        let answer = match id.as_str() {
            "verify" => "stands_as_written",
            key if key.ends_with("-time") => "change_to_ongoing_claim",
            key if key.ends_with("-scope") => "overlapping_scope",
            key if state["evidence_hits"][key] == PROJECT_CHALLENGE => {
                assert_eq!(state["existing_observation"], OBSERVATION_FACT);
                review.challenged.store(true, Ordering::Release);
                "material_challenge"
            }
            _ => "no_material_effect",
        };
        answers.insert(id.clone(), json!({"type":"choice", "choice":answer}));
    }
    if answers.contains_key("verify") {
        assert_eq!(state["claim"], OBSERVATION_FACT);
        if state["backcheck_hits"].as_array().unwrap().iter().any(|hit| {
            hit["text"] == PROJECT_CHALLENGE
        }) {
            // The worker schedules review before auditing again once it commits the challenge.
            assert!(review.challenged.load(Ordering::Acquire));
            // Core verifies again when evidence arrives during the review. Only the first one waits.
            if !review.held.swap(true, Ordering::AcqRel) {
                review.started.notify_one();
                review.finish.notified().await;
            }
        }
        review.verifications.fetch_add(1, Ordering::Relaxed);
    }
    json!({"answers":answers})
}

fn perception_draft(proposition: &str, slots: Value) -> Value {
    json!({"proposition":proposition,"status":"observed","time_scope":"current",
           "source_slots":slots,"participants":[]})
}

fn structured_memory_fixture(request: &Value, schema: &Value) -> Value {
    let shape = &schema["schema"]["properties"];
    let value = match schema["name"].as_str().unwrap() {
        "insomnia_authority_disposition_ledger" => {
            let episode: Value = serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
            let mut turns = serde_json::Map::new();
            for id in shape["turns"]["required"].as_array().unwrap() {
                let id = id.as_str().unwrap();
                let source = episode["turns"].as_array().unwrap().iter().find(|turn| turn["id"] == id).unwrap();
                let clauses = if source["content"] == RETENTION_REQUEST {
                    assert_eq!(episode["explicit_retention"]["source_node_id"], id);
                    json!([{"disposition":"retain","authority_kind":"retention","category":"fact",
                        "type":"project","lifecycle":"current","proposition":RETENTION_FACT,
                        "authority_source_node_id":"","grounding_source_node_id":"",
                        "reason":"The user explicitly asked to remember the checklist."}])
                } else if source["role"] == "user"
                    && matches!(source["content"].as_str(), Some(PROJECT_FACT | PROJECT_CHALLENGE | PROJECT_CONTROL))
                {
                    json!([{"disposition":"retain", "authority_kind":"direct", "category":"fact",
                        "type":"project", "lifecycle":"current", "proposition":source["content"],
                        "authority_source_node_id":"", "grounding_source_node_id":"",
                        "reason":"The user gave the project name."}])
                } else {
                    json!([{"disposition":"omit", "authority_kind":"none", "category":"none",
                        "type":"none", "lifecycle":"none", "proposition":"",
                        "authority_source_node_id":"", "grounding_source_node_id":"",
                        "reason":"This turn contains no durable project fact."}])
                };
                turns.insert(id.into(), clauses);
            }
            json!({"turns": turns, "evidence_requests":[]})
        }
        "insomnia_memory_ownership" => {
            let ownership: serde_json::Map<String, Value> = shape["ownership"]["required"]
                .as_array().unwrap().iter()
                .map(|id| (id.as_str().unwrap().into(), json!("project"))).collect();
            json!({"ownership": ownership})
        }
        "insomnia_memory_wording" => {
            let input: Value = serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
            let candidates = input["synthesis_groups"].as_array().unwrap().iter()
                .map(|group| {
                    let text = group["propositions"][0].as_str().unwrap();
                    let title = match text {
                        PROJECT_FACT => "Amethyst Lantern",
                        PROJECT_CHALLENGE => "Copper Finch",
                        PROJECT_CONTROL => "Weekly smoke test",
                        RETENTION_FACT => "Lantern checklist",
                        _ => panic!("unexpected retained proposition: {text}"),
                    };
                    json!({
                        "authority_kind":group["authority_kind"], "category":"fact", "memory_type":"project",
                        "temporal_status":"current", "ownership":"project", "title":title,
                        "content":text, "source_node_id":group["source_node_id"],
                        "source_quote":if text == RETENTION_FACT { RETENTION_REQUEST } else { text },
                        "authority_source":null, "grounding_source":null, "routing_mentions":[]
                    })
                }).collect::<Vec<_>>();
            json!({"candidates":candidates})
        }
        "insomnia_memory_entity_mentions" => {
            let input: Value = serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
            let memories: serde_json::Map<String, Value> = input["memories"].as_array().unwrap()
                .iter()
                .map(|memory| (memory["memory_key"].as_str().unwrap().to_owned(), json!({"entity_mentions":[]})))
                .collect();
            json!({"memories": memories})
        }
        "decision_response" => {
            let payload: Value = serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
            let approved = payload["state"]["candidates"].as_array().into_iter().flatten()
                .filter(|candidate| candidate["content"].as_str().is_some_and(|text| {
                    text.contains(PROJECT_FACT) || text == OBSERVATION_FACT || text == PROJECT_CONTROL
                }))
                .map(|candidate| candidate["memory"].clone()).collect::<Vec<_>>();
            json!({"version":1,"approved":approved})
        }
        "dream_pair_classification" => json!({"relation":"none","direction":"none","evidence":[]}),
        "memory_web_audit_v3" => {
            let input: Value = serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
            let candidates = input["sources"].as_array().into_iter().flatten()
                .find(|row| row["kind"] == "memory" && row["text"] == PROJECT_FACT)
                .map(|row| json!({"proposition":OBSERVATION_FACT,"source_slots":[row["slot"]],"participant_slots":[]}))
                .into_iter().collect::<Vec<_>>();
            json!({"ego":{"candidates":[],"lookups":[]},
                   "perception":{"candidates":candidates,"lookups":[]}})
        }
        "observation_synthesis_v2" => {
            let input: Value = serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
            json!({"draft":perception_draft(OBSERVATION_FACT,input["proposal_sources"].clone()),
                   "duplicate_slot":null})
        }
        "observation_receptors_v1" => json!({
            "support":["project named Amethyst Lantern"],
            "challenge":[CHALLENGE_RECEPTOR],
            "qualification":["Amethyst Lantern project naming exceptions"],
            "other":["changes to project name"],
        }),
        _ => serde_json::Value::Object(serde_json::Map::new()),
    };
    json!({"choices":[{"message":{"content":value.to_string()}}]})
}

fn saved_json(directory: &std::path::Path) -> Value {
    mercury_engine::conversation_json(directory).unwrap().expect("a saved conversation")
}

#[tokio::test]
async fn replay_cutoff_then_resume_warms_a_completed_turn_after_the_result() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut viewer = Client::native(&gateway).await;
    let target = viewer.ok("session.create", json!({"title":"Replay target"})).await;
    let sid = target["session_id"].as_str().unwrap().to_owned();
    let sibling = viewer.ok("session.create", json!({"title":"Replay sibling"})).await["session_id"].as_str().unwrap().to_owned();
    viewer.ok("session.resume", json!({"session_id":sibling,"detach_others":true})).await;
    let cutoff = target["last_sequence"].clone();
    let epoch = target["replay_epoch"].clone();
    let since = viewer.ok("session.events.since", json!({"session_id":sid,"last_seen":cutoff,"replay_epoch":epoch})).await;
    assert_eq!(since["events"], json!([]));
    let mut producer = Client::native(&gateway).await;
    producer.ok("session.resume", json!({"session_id":sid})).await;
    producer.ok("prompt.submit", json!({"session_id":sid,"submission_id":"between-replay-and-resume","text":"hello"})).await;
    let complete = producer.event("message.complete").await;
    assert_eq!(complete["payload"]["status"], "complete");
    assert_eq!(complete["payload"]["text"], "Hello 😀 world");
    let completion_seq = complete["seq"].clone();
    assert!(!viewer
        .events
        .iter()
        .any(|event| event["type"] == "message.complete" && event["session_id"] == sid));
    viewer
        .socket
        .send(Message::Text(
            json!({"jsonrpc":"2.0","method":"session.resume","params":{"session_id":sid}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let notification_close = viewer
        .call("session.close", json!({"session_id":sid}))
        .await;
    assert_eq!(notification_close["error"]["data"]["reason"], "not_attached");
    let resumed = viewer.ok("session.resume", json!({"session_id":sid})).await;
    assert_eq!(resumed["running"], false);
    assert_eq!(resumed["replay_from_sequence"], cutoff);
    assert_eq!(resumed["latest_receipt"]["outcome"], "complete");
    let warmed = viewer.event("message.complete").await;
    assert_eq!(warmed["session_id"], sid);
    assert_eq!(warmed["payload"]["status"], "complete");
    assert_eq!(warmed["payload"]["text"], "Hello 😀 world");
    assert_eq!(warmed["replayed"], true);
    assert_eq!(warmed["seq"], completion_seq);
    viewer.ok("gateway.ping", json!({})).await;
    viewer.socket.close(None).await.unwrap();
    producer.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_listed_chat_is_active_when_a_message_completes_and_not_when_it_is_renamed() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client.ok("session.create", json!({"title":"Activity"})).await["session_id"].as_str().unwrap().to_owned();
    async fn active(client: &mut Client, sid: &str) -> f64 {
        let listed = client.ok("session.list", json!({})).await;
        listed["sessions"].as_array().unwrap().iter().find(|row| row["id"] == sid).unwrap()["last_active_at"].as_f64().unwrap()
    }
    let created = active(&mut client, &sid).await;
    assert!(created > 0.0, "a chat without messages is active from its creation");

    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    client.ok("prompt.submit", json!({"session_id":sid,"submission_id":"first","text":"hello"})).await;
    client.event("message.complete").await;
    let replied = active(&mut client, &sid).await;
    assert!(replied > created, "a completed message is activity");

    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    client.ok("session.title", json!({"session_id":sid,"title":"Renamed"})).await;
    assert_eq!(active(&mut client, &sid).await, replied, "a rename is not activity");
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_stream_identity_is_fenced_after_close_and_reopen_with_overlapping_sequences() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut old = Client::native(&gateway).await;
    let session = old.ok("session.create", json!({"title":"Recreated stream"})).await;
    let sid = session["session_id"].as_str().unwrap().to_owned();
    old.ok("prompt.submit", json!({"session_id":sid,"submission_id":"old-turn","text":"hello"})).await;
    old.event("message.complete").await;
    let old_snapshot = old.ok("session.resume", json!({"session_id":sid})).await;
    let old_epoch = old_snapshot["replay_epoch"].clone();
    let old_sequence = old_snapshot["last_sequence"].as_u64().unwrap();
    old.ok("session.close", json!({"session_id":sid})).await;
    old.socket.close(None).await.unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let fillers: Vec<_> = (0..64)
        .map(|index| library.create_session(None, Some(&format!("Eviction filler {index}"))).unwrap().id)
        .collect();
    let mut holder = Client::native(&gateway).await;
    for filler in &fillers {
        holder.ok("session.resume", json!({"session_id":filler})).await;
    }
    holder.ok("session.close", json!({"session_id":fillers[0]})).await;
    let mut reopened = Client::native(&gateway).await;
    let fresh = reopened.ok("session.resume", json!({"session_id":sid})).await;
    assert_ne!(fresh["replay_epoch"], old_epoch);
    reopened.ok("prompt.submit", json!({"session_id":sid,"submission_id":"new-turn","text":"hello"})).await;
    reopened.event("message.complete").await;
    reopened.ok("prompt.submit", json!({"session_id":sid,"submission_id":"new-turn-2","text":"hello"})).await;
    reopened.event("message.complete").await;
    let new_sequence = reopened.ok("session.info", json!({"session_id":sid})).await["last_sequence"].as_u64().unwrap();
    assert!(new_sequence > old_sequence);
    let replay = reopened.ok("session.events.since", json!({"session_id":sid,"last_seen":old_sequence,"replay_epoch":old_epoch})).await;
    assert_eq!(replay["snapshot_required"], true);
    assert_eq!(replay["truncated"], true);
    assert_eq!(replay["events"], json!([]));
    reopened.socket.close(None).await.unwrap();
    holder.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn detach_others_failures_preserve_the_original_attachment() {
    let root = TempDir::new().unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let ids: Vec<_> = (0..65).map(|index| library.create_session(None, Some(&format!("Switch fixture {index}"))).unwrap().id).collect();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(root.path(), config)).await.unwrap();
    let mut holder = Client::native(&gateway).await;
    let mut viewer = Client::native(&gateway).await;
    viewer
        .ok("session.resume", json!({"session_id":ids[0]}))
        .await;
    let missing = viewer
        .call(
            "session.resume",
            json!({"session_id":"missing-switch-target","detach_others":true}),
        )
        .await;
    assert_eq!(missing["error"]["data"]["reason"], "not_found");
    viewer
        .ok("session.close", json!({"session_id":ids[0]}))
        .await;
    for id in ids.iter().take(64) { holder.ok("session.resume", json!({"session_id":id})).await; }
    viewer.ok("session.resume", json!({"session_id":ids[0]})).await;
    let full = viewer.call("session.resume", json!({"session_id":ids[64],"detach_others":true})).await;
    assert_eq!(full["error"]["data"]["reason"], "session_limit");
    viewer.ok("session.close", json!({"session_id":ids[0]})).await;
    viewer.ok("session.resume", json!({"session_id":ids[0]})).await;
    holder.ok("session.close", json!({"session_id":ids[0]})).await;
    let invalid_epoch = viewer
        .call(
            "session.resume",
            json!({"session_id":ids[64],"detach_others":true,"last_seen":0,"replay_epoch":1}),
        )
        .await;
    assert_eq!(invalid_epoch["error"]["code"], -32602);
    let live = viewer.ok("session.list", json!({"scope":"live"})).await;
    let live_sessions = live["sessions"].as_array().unwrap();
    assert_eq!(live_sessions.len(), 64);
    assert!(!live_sessions.iter().any(|row| row["id"] == ids[64]));
    viewer.ok("session.resume", json!({"session_id":ids[64],"detach_others":true})).await;
    let live = viewer.ok("session.list", json!({"scope":"live"})).await;
    let live_sessions = live["sessions"].as_array().unwrap();
    assert_eq!(live_sessions.len(), 64);
    assert!(live_sessions.iter().any(|row| row["id"] == ids[64]));
    assert!(!live_sessions.iter().any(|row| row["id"] == ids[0]));
    viewer.ok("session.close", json!({"session_id":ids[64]})).await;
    assert_eq!(viewer.call("session.close", json!({"session_id":ids[0]})).await["error"]["data"]["reason"], "not_attached");
    holder.socket.close(None).await.unwrap();
    viewer.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn successful_detach_others_releases_the_old_session_only() {
    let root = TempDir::new().unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let old = library.create_session(None, Some("Old switch target")).unwrap().id;
    let new = library.create_session(None, Some("New switch target")).unwrap().id;
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(root.path(), config)).await.unwrap();
    let mut client = Client::native(&gateway).await;
    client.ok("session.resume", json!({"session_id":old})).await;
    client.ok("session.resume", json!({"session_id":new,"detach_others":true})).await;
    assert_eq!(client.call("session.close", json!({"session_id":old})).await["error"]["data"]["reason"], "not_attached");
    client.ok("session.close", json!({"session_id":new})).await;
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[cfg(feature = "reliquary")]
async fn memory_capture_receipt(
    record_path: &std::path::Path,
    index: usize,
) -> mercury_engine::memory_capture::CaptureReceipt {
    timeout(Duration::from_secs(40), async {
        loop {
            let record: Value = saved_json(record_path);
            let marker = &record["authority"]["receipts"][index]["capture"];
            if marker["settled"] == true {
                break serde_json::from_value(marker["receipt"].clone()).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }).await.unwrap_or_else(|_| {
        let record: Value = saved_json(record_path);
        panic!("{} receipt {index} did not settle: {}", record_path.display(), record["authority"]["receipts"][index]["capture"]);
    })
}

#[cfg(feature = "reliquary")]
async fn approved_memory_query(client: &mut Client, sid: &str) -> String {
    client.ok("prompt.submit", json!({"session_id":sid,"submission_id":"query","text":REQUEST_QUERY})).await;
    let request = client.event("approval.request").await;
    assert_eq!(request["payload"]["tool_name"], "memory_query");
    client.ok("approval.respond", json!({
        "session_id":sid, "prompt_id":request["payload"]["prompt_id"],
        "execution_generation":request["execution_generation"], "choice":"once"
    })).await;
    let completed = client.event_with_timeout("message.complete", 65).await;
    assert_eq!(completed["payload"]["status"], "complete");
    completed["payload"]["text"].as_str().unwrap().to_owned()
}

#[cfg(feature = "reliquary")]
async fn approve_fixture_tool(client: &mut Client, sid: &str, name: &str) {
    let request = client.event("approval.request").await;
    assert_eq!(request["payload"]["tool_name"], name);
    client.ok("approval.respond", json!({
        "session_id":sid, "prompt_id":request["payload"]["prompt_id"],
        "execution_generation":request["execution_generation"], "choice":"once"
    })).await;
}

#[cfg(feature = "reliquary")]
async fn query_observation(client: &mut Client, sid: &str, submission: &str, prompt: &str) -> Value {
    client.ok("prompt.submit", json!({
        "session_id":sid, "submission_id":submission, "text":prompt
    })).await;
    approve_fixture_tool(client, sid, "memory_query").await;
    let completed = client.event_with_timeout("message.complete", 65).await;
    assert_eq!(completed["payload"]["status"], "complete", "{completed}");
    serde_json::from_str(completed["payload"]["text"].as_str().unwrap())
        .unwrap_or_else(|error| panic!("invalid memory_query reply for {submission}: {error}: {completed}"))
}

#[cfg(feature = "reliquary")]
async fn wait_for_observation(client: &mut Client, sid: &str, prompt: &str) -> Value {
    let mut last_reply = Value::Null;
    // Core waits up to 60 seconds before it retries.
    timeout(Duration::from_secs(90), async {
        let mut attempt = 0;
        loop {
            last_reply = query_observation(client, sid, &format!("observation-{prompt}-{attempt}"), prompt).await;
            if last_reply["observations"].as_array().is_some_and(|rows| !rows.is_empty()) {
                return last_reply.clone();
            }
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }).await.unwrap_or_else(|_| panic!("missing verified Observation for {prompt}: {last_reply}"))
}

#[tokio::test]
async fn foreground_chat_switches_release_only_that_viewers_old_attachments() {
    let home = TempDir::new().unwrap();
    let library = mercury_library::Library::open(home.path()).unwrap();
    let ids: Vec<_> = (0..65).map(|index| {
        library.create_session(None, Some(&format!("Saved chat {index}"))).unwrap().id
    }).collect();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(home.path(), config)).await.unwrap();
    let mut viewer = Client::native(&gateway).await;
    let mut other = Client::native(&gateway).await;
    other.ok("session.resume", json!({"session_id":ids[0]})).await;
    for id in &ids {
        viewer.ok("session.resume", json!({"session_id":id,"detach_others":true})).await;
    }
    let detached = viewer.call("session.close", json!({"session_id":ids[0]})).await;
    assert_eq!(detached["error"]["data"]["reason"], "not_attached");
    other.ok("session.close", json!({"session_id":ids[0]})).await;
    viewer.ok("session.close", json!({"session_id":ids[64]})).await;
    drop((viewer, other));
    gateway.shutdown().await.unwrap();
}

struct PortableGateway {
    process: tokio::process::Child,
    endpoint: Value,
    home: std::path::PathBuf,
}

impl PortableGateway {
    const TOKEN: &str = "stock-plugin-test-token-for-local-gateway";
    const IO_TIMEOUT_SECS: u64 = 60;

    async fn start(binary: &std::path::Path, home: &std::path::Path, config: &Config) -> Self {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut process = tokio::process::Command::new(binary)
            .args(["gateway", "run", "--port", "0", "--data-dir"]).arg(home)
            .env("MERCURY_BASE_URL", &config.base_url)
            .env("MERCURY_MODEL", &config.model)
            .env("MERCURY_API_KEY", &config.api_key)
            .env("MERCURY_GATEWAY_SERVER_TOKEN", Self::TOKEN)
            .env_remove("APPIMAGE")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn().unwrap();
        let mut line = String::new();
        // A cold gateway start on a loaded runner can pass 10 s; the endpoint line is all we wait for.
        timeout(Duration::from_secs(Self::IO_TIMEOUT_SECS), BufReader::new(process.stdout.take().unwrap()).read_line(&mut line))
            .await.expect("gateway printed its endpoint").unwrap();
        Self { process, endpoint: serde_json::from_str(&line).unwrap(), home: home.to_owned() }
    }

    async fn client(&self) -> Client {
        let mut client = Client::native_at(
            self.endpoint["http_url"].as_str().unwrap(),
            self.endpoint["websocket_url"].as_str().unwrap(),
            Self::TOKEN,
        ).await;
        // The copied gateway can also spend time loading the first session.
        client.rpc_timeout_secs = Self::IO_TIMEOUT_SECS;
        client
    }

    #[cfg(feature = "reliquary")]
    async fn private_request(&self, method: &str, params: Value) -> Value {
        use mercury_gateway::{client::{ClientOptions, GatewayClient}, owner};
        let control = owner::discover(&self.home).await.unwrap().unwrap();
        let client = GatewayClient::new(ClientOptions::default());
        control.connect(&client).await.unwrap();
        let result = client.request(method, params).await.unwrap();
        client.close();
        result
    }

    #[cfg(feature = "reliquary")]
    async fn rewind(&self, session_id: &str, keep_turns: usize) -> Value {
        use mercury_gateway::{client::{ClientOptions, GatewayClient}, owner};
        let control = owner::discover(&self.home).await.unwrap().unwrap();
        let client = GatewayClient::new(ClientOptions::default());
        control.connect(&client).await.unwrap();
        let session = client.request("session.resume", json!({"session_id":session_id})).await.unwrap();
        let request = json!({
            "session_id":session_id, "request_id":"source-cascade-rewind", "operation":"rewind",
            "expected_revision":session["revision"], "expected_generation":session["execution_generation"],
            "payload":{"keep_turns":keep_turns}
        });
        let changed = client.request("session.mutate", request.clone()).await.unwrap();
        let retry = client.request("session.mutate", request).await.unwrap();
        assert_eq!(retry["execution_generation"], changed["execution_generation"]);
        client.close();
        changed
    }

    #[cfg(feature = "reliquary")]
    async fn reconcile_memory(&self) -> Value {
        self.private_request("plugins.memory.sync", json!({})).await
    }

    async fn shutdown(mut self) {
        mercury_gateway::owner::discover(&self.home).await.unwrap().unwrap().stop().await.unwrap();
        assert!(self.process.wait().await.unwrap().success());
    }
}

#[cfg(feature = "reliquary")]
fn enrolled_library(sandbox: &TempDir, provider: &Provider) -> mercury_library::Library {
    use mercury_engine::{credentials::EndpointStore, settings::ProfileSettings};
    use mercury_library::Library;
    use mercury_reliquary_plugin::{
        EmbeddingNormalization, HostedEmbeddingSettings, HostedModelRoute, ModelSlot,
        save_switchboard_config,
    };

    let library = Library::open(sandbox.path()).unwrap();
    let profile = library.create_profile("retention").unwrap();
    let library = Library::open(&profile.path).unwrap();
    let home = library.root();
    ProfileSettings::update(&library, json!({"memory_provider":"reliquary"}).as_object().unwrap()).unwrap();
    let vault = EndpointStore::open(&home.join("providers")).unwrap();
    let route = |name: &str, embedding| {
        let endpoint = vault.save(Some(name), name, &Config {
            model: format!("saved-{name}-default"),
            api_key: format!("fixture-{name}-key"),
            ..provider.config()
        }).unwrap();
        Some(HostedModelRoute {
            endpoint: format!("endpoint:{}", endpoint.id),
            model: Some(format!("fixture-{name}")),
            reasoning_effort: None,
            embedding,
        })
    };
    save_switchboard_config(home, &[
        (ModelSlot::General, route("general", None)),
        (ModelSlot::Insomnia, route("insomnia", None)),
        (ModelSlot::InsomniaMetadata, route("metadata", None)),
        (ModelSlot::MemoryRetrievalDecision, route("recall", None)),
        (ModelSlot::Embedding, route("embedding", Some(HostedEmbeddingSettings {
            dimensions: 2, normalization: EmbeddingNormalization::L2,
        }))),
    ]).unwrap();

    library
}

#[cfg(feature = "reliquary")]
#[tokio::test]
async fn conversation_move_round_trip_reopens_and_continues_capture() {
    let provider = Provider::start().await;
    let sandbox = TempDir::new().unwrap();
    let library = enrolled_library(&sandbox, &provider);
    let workspace = sandbox.path().join("Destination");
    std::fs::create_dir(&workspace).unwrap();
    let project = library.add_project(&workspace).unwrap();
    let binary = std::path::Path::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    let gateway = PortableGateway::start(binary, library.root(), &provider.config()).await;
    assert_eq!(gateway.reconcile_memory().await["enrolled"], true);
    gateway.shutdown().await;
    let store=sandbox.path().join("plugin-data").join("reliquary_store").join("retention");
    let files=[store.join("general.rel"),store.join("projects").join("Destination.rel")];
    // A blank, enrolled 2.1 REL has the same stream as 2.2 before the first move.
    for path in &files {
        let mut bytes=std::fs::read(path).unwrap();
        assert_eq!(bytes[10],2);
        bytes[10]=1;
        std::fs::write(path,bytes).unwrap();
    }
    let gateway=PortableGateway::start(binary,library.root(),&provider.config()).await;
    let mut client = gateway.client().await;
    let chat = client.ok("session.create", json!({"title":"Moving chat"})).await;
    let id = chat["session_id"].as_str().unwrap();
    let dir = library.session(id).unwrap().directory;
    client.ok("prompt.submit", json!({"session_id":id,"submission_id":"first","text":PROJECT_FACT})).await;
    client.event_with_timeout("message.complete", 30).await;
    let first = memory_capture_receipt(&dir, 0).await;
    client.ok("session.close",json!({"session_id":id})).await;
    let moved = gateway.private_request("catalog.session.move",json!({"session_id":id,"project_id":project.id})).await;
    assert_eq!(moved["session"]["project_id"],project.id);
    let source = || {
        std::fs::read_dir(store.join("native-capture-sources-v1")).unwrap().find_map(|entry| {
            let path = entry.ok()?.path();
            // A .terminal deletion marker has the same session_id as the JSON source record.
            if path.extension()? != "json" {
                return None;
            }
            let bytes = std::fs::read(path).ok()?;
            let value:Value = serde_json::from_slice(&bytes).ok()?;
            (value["session_id"]==id).then_some(value)
        }).expect("missing copied-source index")
    };
    let before = saved_json(&dir);
    let origin = &before["authority"]["receipts"][0]["capture"]["binding"]["rel_id"];
    let destination = &before["authority"]["source_moves"][0]["binding"]["rel_id"];
    assert!(destination.is_string() && origin.is_string() && destination != origin, "{before}");
    assert_eq!(&source()["binding"]["rel_id"],destination);
    drop(client);
    gateway.shutdown().await;

    for path in &files {
        assert_eq!(std::fs::read(path).unwrap()[10],2);
        assert_eq!(std::fs::read(path.with_extension("rel.upgrade-2.2").join("original.rel")).unwrap()[10],1);
    }
    // Simulate loss of the last acknowledgement after binding and catalog publication.
    let settings:Value=serde_json::from_slice(&std::fs::read(dir.join("gateway.json")).unwrap()).unwrap();
    let accepted=&before["authority"]["source_moves"][0];
    let intent=json!({"id":accepted["id"],"session":id,"revision":settings["metadata_revision"].as_u64().unwrap()-1,
        "from":null,"to":project.id,"head":first.source_sha256,"binding":accepted["binding"],"protected":null});
    std::fs::write(dir.join("memory-move.json"),serde_json::to_vec(&intent).unwrap()).unwrap();
    let gateway = PortableGateway::start(binary, library.root(), &provider.config()).await;
    let mut client = gateway.client().await;
    gateway.private_request("catalog.session.move",json!({"session_id":id,"project_id":project.id})).await;
    assert_eq!(saved_json(&dir)["authority"]["source_moves"],before["authority"]["source_moves"]);
    assert!(!dir.join("memory-move.json").exists());
    let resumed = client.ok("session.resume",json!({"session_id":id})).await;
    assert_eq!(resumed["info"]["project_id"],project.id);
    let archive=gateway.private_request("plugins.memory.archive_search",json!({"session_id":id,"query":"Amethyst Lantern"})).await;
    assert!(archive["hits"].as_array().unwrap().iter().any(|h|h["rel"]=="Destination" && h["text"].as_str().unwrap().contains("Amethyst Lantern")), "{archive}");
    client.ok("prompt.submit", json!({"session_id":id,"submission_id":"second","text":CONTEXT_PROBE})).await;
    client.event_with_timeout("message.complete",30).await;
    memory_capture_receipt(&dir,1).await;
    assert_eq!(&saved_json(&dir)["authority"]["receipts"][1]["capture"]["binding"]["rel_id"],destination);
    client.ok("session.close", json!({"session_id":id})).await;
    gateway.rewind(id,1).await;
    timeout(Duration::from_secs(20),async {
        while saved_json(&dir)["authority"]["source_rewinds"][0]["acknowledged"]!=true{
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.expect("rewind did not settle at the destination");
    client.ok("session.resume",json!({"session_id":id})).await;
    client.ok("session.close",json!({"session_id":id})).await;
    let back = gateway.private_request("catalog.session.move",json!({"session_id":id,"project_id":Value::Null})).await;
    assert_eq!(back["session"]["project_id"],Value::Null);
    assert_eq!(&saved_json(&dir)["authority"]["source_moves"][1]["binding"]["rel_id"],origin);
    assert_eq!(memory_capture_receipt(&dir,0).await.source_sha256,first.source_sha256);
    assert!(!dir.join("memory-move.json").exists());
    assert_eq!(&source()["binding"]["rel_id"],origin);
    gateway.private_request("catalog.session.set",json!({"session_id":id,"archived":true})).await;
    let deleted=gateway.private_request("catalog.session.delete", json!({"session_id":id})).await;
    assert_eq!(deleted["memory_synced"],true,"{deleted}");
    assert_eq!(source()["tombstoned"],true);
    drop(client);
    gateway.shutdown().await;
}

#[cfg(feature = "reliquary")]
#[tokio::test]
async fn conversation_move_round_trip_during_explicit_capture() {
    let provider = Provider::start().await;
    let sandbox = TempDir::new().unwrap();
    let library = enrolled_library(&sandbox, &provider);
    let workspace = sandbox.path().join("Future");
    std::fs::create_dir(&workspace).unwrap();
    let project = library.add_project(&workspace).unwrap();
    let binary = std::path::Path::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    let gateway = PortableGateway::start(binary, library.root(), &provider.config()).await;
    assert_eq!(gateway.reconcile_memory().await["enrolled"], true);
    let mut client = gateway.client().await;
    let chat = client
        .ok("session.create", json!({"title":"In flight"}))
        .await;
    let id = chat["session_id"].as_str().unwrap();
    let dir = library.session(id).unwrap().directory;
    let gate = &provider.observation_review;
    gate.hold_capture.store(true, Ordering::Release);
    let admission = client
        .ok(
            "prompt.submit",
            json!({"session_id":id,"submission_id":"save","text":RETENTION_REQUEST}),
        )
        .await;
    let done = client.event_with_timeout("message.complete", 30).await;
    let result: Value = serde_json::from_str(done["payload"]["text"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "pending_source");
    timeout(Duration::from_secs(40), gate.started.notified())
        .await
        .expect("waiting for staged source");
    // The next committed turn cannot stage while the first import owns the REL.
    client.ok("prompt.submit", json!({"session_id":id,"submission_id":"deferred","text":PROJECT_FACT})).await;
    client.event_with_timeout("message.complete", 30).await;
    client.ok("session.close", json!({"session_id":id})).await;
    let deferred = saved_json(&dir)["authority"]["receipts"][1]["capture"].clone();
    assert!(deferred.is_object() && deferred["receipt"].is_null());
    let capture = saved_json(&dir)["authority"]["receipts"][0]["capture"].clone();
    assert_ne!(capture["settled"], true);
    assert!(capture["receipt"].is_object());
    let moved = gateway
        .private_request(
            "catalog.session.move",
            json!({"session_id":id,"project_id":project.id}),
        )
        .await;
    assert_eq!(moved["session"]["project_id"], project.id);
    let saved = saved_json(&dir);
    assert_eq!(
        saved["authority"]["receipts"][0]["capture"]["receipt"],
        capture["receipt"]
    );
    assert_eq!(
        saved["authority"]["source_moves"][0]["work"]["destination_work"],
        true
    );
    // Reuse the original request even when the import has not finished on either side.
    gateway
        .private_request(
            "catalog.session.move",
            json!({"session_id":id,"project_id":Value::Null}),
        )
        .await;
    let returned = saved_json(&dir);
    assert_eq!(
        returned["authority"]["source_moves"][1]["work"]["destination_work"],
        true
    );
    assert_eq!(
        returned["authority"]["receipts"][0]["capture"]["memory_retention"],
        capture["memory_retention"]
    );
    gateway
        .private_request(
            "catalog.session.move",
            json!({"session_id":id,"project_id":project.id}),
        )
        .await;
    let original = &capture["memory_retention"]["owner"];
    let status =
        json!({"session_id":id,"admission_id":admission["admission_id"],"include_result":true});
    gate.hold_capture.store(false, Ordering::Release);
    gate.finish.notify_waiters();
    drop(client);
    gateway.shutdown().await;
    let gateway = PortableGateway::start(binary, library.root(), &provider.config()).await;
    let mut client = gateway.client().await;
    memory_capture_receipt(&dir, 0).await;
    memory_capture_receipt(&dir, 1).await;
    let staged = saved_json(&dir)["authority"]["receipts"][1]["capture"].clone();
    assert_eq!(staged["evidence_sha256"], deferred["evidence_sha256"]);
    client.ok("session.resume", json!({"session_id":id})).await;
    let receipt = client.ok("prompt.receipt", status.clone()).await;
    let retained = &receipt["memory_retention"];
    assert_eq!(retained["status"], "saved", "{receipt}");
    assert_ne!(&retained["memory"]["owner"], original);
    client.ok("session.close", json!({"session_id":id})).await;
    gateway
        .private_request(
            "catalog.session.move",
            json!({"session_id":id,"project_id":Value::Null}),
        )
        .await;
    client.ok("session.resume", json!({"session_id":id})).await;
    let receipt = client.ok("prompt.receipt", status).await;
    assert_eq!(receipt["memory_retention"]["status"], "saved", "{receipt}");
    assert_eq!(&receipt["memory_retention"]["memory"]["owner"], original);
    let after = saved_json(&dir);
    assert_eq!(
        after["authority"]["receipts"][0]["capture"]["memory_retention"],
        capture["memory_retention"]
    );
    drop(client);
    gateway.shutdown().await;
}

#[cfg(feature = "reliquary")]
#[tokio::test]
async fn explicit_memory_native_chat_receipt_reopens() {
    use std::path::Path;
    let provider = Provider::start().await;
    let sandbox = TempDir::new().unwrap();
    let library = enrolled_library(&sandbox, &provider);
    let home = library.root();
    let binary = Path::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    let gateway = PortableGateway::start(binary, home, &provider.config()).await;
    assert_eq!(gateway.reconcile_memory().await["enrolled"], true);
    let mut client = gateway.client().await;
    let chat = client.ok("session.create", json!({"title":"Explicit retention"})).await;
    let session = chat["session_id"].as_str().unwrap();
    let admission = client.ok("prompt.submit", json!({
        "session_id":session,"submission_id":"remember-checklist","text":RETENTION_REQUEST
    })).await;
    let complete = client.event_with_timeout("message.complete", 30).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    let accepted: Value = serde_json::from_str(complete["payload"]["text"].as_str().unwrap()).unwrap();
    assert_eq!(accepted["status"], "pending_source");
    let record_path = library.session(session).unwrap().directory.clone();
    memory_capture_receipt(&record_path, 0).await;
    let record = saved_json(&record_path);
    let attached = &record["authority"]["receipts"][0]["capture"]["memory_retention"];
    let request_id: Vec<u8> = serde_json::from_value(attached["request_id"].clone()).unwrap();
    let request_id: String = request_id.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(accepted["request_id"], request_id);
    let status_request = json!({
        "session_id":session, "admission_id":admission["admission_id"], "include_result":true
    });
    let receipt = client.ok("prompt.receipt", status_request.clone()).await;
    let saved = &receipt["memory_retention"];
    assert_eq!(saved["status"], "saved", "{receipt}");
    assert_eq!(saved["memory"]["owner"], attached["owner"]);

    drop(client);
    gateway.shutdown().await;
    let reopened = PortableGateway::start(binary, home, &provider.config()).await;
    let mut client = reopened.client().await;
    client.ok("session.resume", json!({"session_id":session})).await;
    let receipt = client.ok("prompt.receipt", status_request).await;
    assert_eq!(&receipt["memory_retention"], saved);
    drop(client);
    reopened.shutdown().await;
}

#[cfg(feature = "reliquary")]
#[tokio::test]
async fn stock_reliquary_enrolls_renames_and_recalls_only_on_request() {
    use mercury_engine::{credentials::EndpointStore, settings::ProfileSettings};
    use mercury_library::Library;
    use mercury_reliquary_plugin::{
        EmbeddingNormalization, HostedEmbeddingSettings, HostedModelRoute, ModelSlot,
        save_switchboard_config, switchboard_config,
    };
    use std::{fs, path::Path};

    let provider = Provider::start().await;
    let memory_provider = Provider::start().await;
    let sandbox = TempDir::new().unwrap();
    let install = sandbox.path().join("install");
    fs::create_dir(&install).unwrap();
    let compiled = Path::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    let binary = install.join(compiled.file_name().unwrap());
    fs::copy(compiled, &binary).unwrap();

    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let profile = profiles.create_profile("work").unwrap();
    let library = Library::open(&profile.path).unwrap();
    let notes = library.root().join("memories");
    fs::create_dir(&notes).unwrap();
    fs::write(notes.join("MEMORY.md"), PROFILE_NOTE).unwrap();
    let workspace = sandbox.path().join("Lantern");
    fs::create_dir(&workspace).unwrap();
    let project = library.add_project(&workspace).unwrap();
    let old = library.create_session(Some(&project.id), Some("Before enrollment")).unwrap();

    // Keep this fixture on the explicitly selected Direct path for Memory, Archive and Echo.
    let disabled = json!({"memory_provider":"off","memory_context_enabled":false});
    ProfileSettings::update(&library, disabled.as_object().unwrap()).unwrap();
    let gateway = PortableGateway::start(&binary, library.root(), &provider.config()).await;
    assert_eq!(gateway.reconcile_memory().await["enrolled"], false);
    let store = profiles.root().join("plugin-data").join("reliquary_store");
    let state = store.join("work");
    let select = |provider: &str| {
        let settings = json!({"memory_provider":provider, "approval_mode":"manual"});
        ProfileSettings::update(&library, settings.as_object().unwrap()).unwrap();
    };
    // Automatic keeps an unenrolled profile on its Markdown notes and creates nothing.
    select("auto");
    assert_eq!(gateway.reconcile_memory().await["enrolled"], false);
    assert!(!store.exists());
    let mut unenrolled = gateway.client().await;
    let chat = unenrolled.ok("session.create", json!({"title":"Unenrolled"})).await;
    unenrolled.ok("prompt.submit", json!({"session_id":chat["session_id"],"submission_id":"notes","text":CONTEXT_PROBE})).await;
    let report = context_report(&unenrolled.event("message.complete").await);
    assert_eq!(report["notes_visible"], true);
    assert_eq!(report["query_tool"], false);
    drop(unenrolled);
    select("reliquary");
    assert_eq!(gateway.reconcile_memory().await["enrolled"], true);
    assert!(!install.join("reliquary").exists());
    // An existing enrollment stays in use under Automatic.
    select("auto");
    assert_eq!(gateway.reconcile_memory().await["enrolled"], true);
    assert!(state.join("work.phy").is_file());
    assert!(state.join("general.rel").is_file());
    assert!(state.join("projects").join("Lantern.rel").is_file());
    let read_topology = |state: &Path| -> Value {
        serde_json::from_slice(&fs::read(state.join("topology-v1.json")).unwrap()).unwrap()
    };
    let topology = read_topology(&state);
    let rel_id = topology["projects"][&project.id]["rel_id"].clone();
    let general_id = topology["main_rel"].clone();
    let new_workspace = sandbox.path().join("Second project");
    fs::create_dir(&new_workspace).unwrap();
    library.add_project(&new_workspace).unwrap();
    assert_eq!(gateway.reconcile_memory().await["projects_ready"], true);
    assert!(state.join("projects").join("Second project.rel").is_file());

    let mut client = gateway.client().await;
    client.ok("session.resume", json!({"session_id":old.id})).await;
    client.ok("prompt.submit", json!({"session_id":old.id,"submission_id":"preexisting","text":"A historical chat"})).await;
    assert_eq!(client.event("message.complete").await["payload"]["status"], "complete");
    let old_record: Value = serde_json::from_value(saved_json(&old.directory)).unwrap();
    assert!(old_record["authority"]["receipts"][0]["capture"].is_null());

    let source = client.ok("session.create", json!({"project_id":project.id,"title":"Memory source"})).await;
    let source_id = source["session_id"].as_str().unwrap();
    let record_path = library.session(source_id).unwrap().directory.clone();
    let submit = json!({"session_id":source_id,"submission_id":"source-fact","text":PROJECT_FACT});
    let admission = client.ok("prompt.submit", submit.clone()).await;
    approve_fixture_tool(&mut client, source_id, "get_current_time").await;
    assert_eq!(client.event("message.complete").await["payload"]["status"], "complete");
    let committed: Value = saved_json(&record_path);
    assert_eq!(committed["authority"]["receipts"][0]["status"], "terminal");
    assert_eq!(committed["authority"]["receipts"][0]["capture"]["admission_id"], admission["admission_id"]);
    assert_eq!(committed["authority"]["receipts"][0]["capture"]["binding"]["rel_id"], rel_id);

    // Capture works before a model route is saved. Processing resumes after configuration.
    assert_eq!(provider.memory_requests.load(Ordering::Relaxed), 0);
    let vault = EndpointStore::open(&library.root().join("providers")).unwrap();
    let route = |name: &str, embedding| {
        let endpoint = vault
            .save(Some(name), name, &Config {
                model: format!("saved-{name}-default"),
                api_key: format!("fixture-{name}-key"),
                ..memory_provider.config()
            })
            .unwrap();
        Some(HostedModelRoute {
            endpoint: format!("endpoint:{}", endpoint.id),
            model: Some(format!("fixture-{name}")),
            reasoning_effort: None,
            embedding,
        })
    };
    let general = route("general", None);
    let decision = route("decision", None);
    let replacement_decision = route("replacement-decision", None);
    save_switchboard_config(
        library.root(),
        &[
            (ModelSlot::General, general.clone()),
            (ModelSlot::EntityResolution, general),
            (ModelSlot::Insomnia, route("insomnia", None)),
            (ModelSlot::InsomniaMetadata, route("metadata", None)),
            (ModelSlot::MemoryRetrievalDecision, route("recall", None)),
            (ModelSlot::Embedding, route("embedding", Some(HostedEmbeddingSettings {
                dimensions: 2,
                normalization: EmbeddingNormalization::L2,
            }))),
        ],
    ).unwrap();
    let accepted = memory_capture_receipt(&record_path, 0).await;
    assert_eq!(provider.memory_requests.load(Ordering::Relaxed), 0);
    assert!(memory_provider.memory_requests.load(Ordering::Relaxed) > 0);

    library.rename_project(&project.id, "Amethyst").unwrap();
    assert_eq!(gateway.reconcile_memory().await["projects_ready"], true);
    assert!(!state.join("projects").join("Lantern.rel").exists());
    assert!(state.join("projects").join("Amethyst.rel").is_file());
    assert_eq!(read_topology(&state)["projects"][&project.id]["rel_id"], rel_id);
    assert!(mercury_gateway::stock_plugins::rename_profile(&profiles, "work", "office").is_err());
    drop(client);
    gateway.shutdown().await;

    // Reproduce an older archive intent that reached the adapter but never
    // committed a Core tombstone. Recovery must prove the accepted source is live.
    let old_fence = record_path.join("gateway-memory-ended");
    fs::write(&old_fence, b"").unwrap();
    let (sidecar, mut saved) = fs::read_dir(state.join("native-capture-sources-v1")).unwrap()
        .filter_map(|item| {
            let path = item.ok()?.path();
            let data: Value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
            (data["session_id"] == source_id).then_some((path, data))
        })
        .next().expect("source receipt sidecar is missing");
    saved["terminal"] = json!(true);
    fs::write(&sidecar, serde_json::to_vec(&saved).unwrap()).unwrap();
    fs::write(sidecar.with_extension("terminal"), serde_json::to_vec(source_id).unwrap()).unwrap();

    assert_eq!(mercury_gateway::stock_plugins::rename_profile(&profiles, "work", "office").unwrap(), None);
    assert!(!state.exists());
    let state = store.join("office");
    assert!(state.join("office.phy").is_file());
    assert!(!state.join("work.phy").exists());
    let relocated = read_topology(&state);
    for field in ["profile_id", "principal_id", "main_rel", "active_phy"] {
        assert_eq!(relocated[field], topology[field], "{field} changed during rename");
    }
    assert_eq!(relocated["projects"][&project.id]["rel_id"], rel_id);
    assert!(state.join("projects").join("Second project.rel").is_file());

    let library = Library::open(profiles.profile_path("office").unwrap()).unwrap();
    assert_eq!(
        switchboard_config(library.root()).unwrap().model(ModelSlot::Insomnia).unwrap().endpoint,
        "endpoint:insomnia",
    );
    let record_path = library.session(source_id).unwrap().directory.clone();
    let restarted = PortableGateway::start(&binary, library.root(), &provider.config()).await;
    let mut next = restarted.client().await;
    let old_fence = record_path.join("gateway-memory-ended");
    timeout(Duration::from_secs(15), async {
        while old_fence.exists() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.expect("an old archive-only fence did not release after Core proved the source live");
    next.ok("session.resume", json!({"session_id":source_id})).await;
    assert_eq!(next.ok("prompt.submit", submit).await["admission_id"], admission["admission_id"]);
    let record: Value = saved_json(&record_path);
    assert_eq!(record["authority"]["receipts"].as_array().unwrap().len(), 1);
    assert_eq!(record["authority"]["receipts"][0]["capture"]["receipt"]["import_id"], accepted.import_id);

    let public_archive = next.call("plugins.memory.archive_search", json!({
        "session_id":source_id,"query":"Amethyst Lantern"
    })).await;
    assert_eq!(public_archive["error"]["data"]["reason"], "permission_denied");
    let project_archive = restarted.private_request("plugins.memory.archive_search", json!({
        "session_id":source_id,"query":"Amethyst Lantern"
    })).await;
    assert!(project_archive["hits"].as_array().unwrap().iter().any(|hit| {
        hit["rel"] == "Amethyst" && hit["text"].as_str().unwrap().contains("Amethyst Lantern")
    }), "project Archive results: {project_archive}");

    let investigation = next.ok("session.create", json!({"project_id":project.id,"title":"Archive investigation"})).await;
    let investigation = investigation["session_id"].as_str().unwrap();
    next.ok("prompt.submit", json!({
        "session_id":investigation,"submission_id":"investigate","text":"Inspect the archived clock check."
    })).await;
    for tool in ["archive_search", "archive_search", "echo_read"] {
        approve_fixture_tool(&mut next, investigation, tool).await;
    }
    let completed = next.event_with_timeout("message.complete", 65).await;
    assert_eq!(completed["payload"]["text"], "Recovered the Archive and Echo.");
    let investigation_record = library.session(investigation).unwrap().directory.clone();
    memory_capture_receipt(&investigation_record, 0).await;

    let related = next.ok("session.create", json!({"project_id":project.id,"title":"Same project"})).await;
    let related_id = related["session_id"].as_str().unwrap();
    let related_record = library.session(related_id).unwrap().directory.clone();
    let read_related = || -> Value { saved_json(&related_record) };
    let set_provider = |name: &str| {
        let settings = json!({"memory_provider": name});
        ProfileSettings::update(&library, settings.as_object().unwrap()).unwrap();
    };
    provider.memory_requests.store(0, Ordering::Relaxed);
    next.ok("prompt.submit", json!({"session_id":related_id,"submission_id":"ordinary","text":CONTEXT_PROBE})).await;
    let completed = next.event("message.complete").await;
    let report = context_report(&completed);
    assert_eq!(report, json!({"memory_requests":0,"included_fact":false,
        "notes_visible":false,"notes_tool":false,"query_tool":true}));
    memory_capture_receipt(&related_record, 0).await;

    assert_eq!(approved_memory_query(&mut next, related_id).await, "Project memory found.");
    let record = read_related();
    assert!(!record.to_string().contains(PROJECT_FACT));
    let entry = record["turns"][1]["entries"].as_array().unwrap().iter()
        .find(|entry| entry["role"] == "tool" && entry["name"] == "memory_query").unwrap();
    assert_eq!(entry["approved"], true);
    let stored: Value = serde_json::from_str(entry["result"].as_str().unwrap()).unwrap();
    assert_eq!(stored.as_object().unwrap().len(), 1);
    assert!(stored["returned"].as_u64().unwrap() > 0);

    // Pin the native catalog in a separate session, then verify revocation at execution.
    let revocation = next.ok("session.create", json!({"project_id":project.id,"title":"Memory revocation"})).await;
    let revocation_id = revocation["session_id"].as_str().unwrap();
    next.ok("prompt.submit", json!({"session_id":revocation_id,"submission_id":"pin","text":"Pin memory catalog."})).await;
    assert_eq!(next.event("message.complete").await["payload"]["status"], "complete");
    set_provider("off");
    next.ok("prompt.submit", json!({"session_id":revocation_id,"submission_id":"revoked","text":"Probe revoked memory access."})).await;
    assert_eq!(next.event("message.complete").await["payload"]["text"], "Memory access unavailable.");
    next.ok("prompt.submit", json!({"session_id":related_id,"submission_id":"disabled","text":CONTEXT_PROBE})).await;
    let completed = next.event("message.complete").await;
    let report = context_report(&completed);
    // The advertised catalog stays pinned, while the live memory selection is off.
    assert_eq!(report["query_tool"], true);
    for flag in ["notes_tool", "notes_visible", "included_fact"] {
        assert_eq!(report[flag], false, "{flag} while memory is disabled");
    }
    assert!(read_related()["authority"]["receipts"][2]["capture"].is_null());

    set_provider("reliquary");
    next.ok("prompt.submit", json!({"session_id":related_id,"submission_id":"reenabled","text":CONTEXT_PROBE})).await;
    let completed = next.event("message.complete").await;
    let report = context_report(&completed);
    assert_eq!(report["query_tool"], true);
    assert_eq!(report["included_fact"], false);
    memory_capture_receipt(&related_record, 3).await;
    assert!(read_related()["authority"]["receipts"][2]["capture"].is_null());

    let general_chat = next.ok("session.create", json!({"title":"General chat"})).await;
    let general_chat_id = general_chat["session_id"].as_str().unwrap();
    let local_archive = restarted.private_request("plugins.memory.archive_search", json!({
        "session_id":general_chat_id,"query":"Amethyst Lantern"
    })).await;
    assert_eq!(local_archive["hits"], json!([]));
    let related_archive = restarted.private_request("plugins.memory.archive_search", json!({
        "session_id":general_chat_id,"query":"Amethyst Lantern","include_related":true
    })).await;
    assert!(related_archive["hits"].as_array().unwrap().iter().any(|hit| hit["rel"] == "Amethyst"),
        "related Archive results: {related_archive}");
    assert_eq!(approved_memory_query(&mut next, general_chat_id).await, "No project memory.");
    let general_record = library.session(general_chat_id).unwrap().directory.clone();
    let record: Value = saved_json(&general_record);
    assert!(!record.to_string().contains(PROJECT_FACT));
    assert_eq!(record["authority"]["receipts"][0]["capture"]["binding"]["rel_id"], general_id);

    // Older profiles still load, and the retired setting cannot enable Perception.
    let settings_file = library.root().join("agent-settings.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&settings_file).unwrap()).unwrap();
    settings["memory_perception_endpoint"] = json!("retired-perception-override");
    fs::write(&settings_file, serde_json::to_vec(&settings).unwrap()).unwrap();
    assert_eq!(restarted.reconcile_memory().await["enrolled"], true);
    assert_eq!(memory_provider.observation_review.verifications.load(Ordering::Relaxed), 0);
    save_switchboard_config(library.root(), &[(ModelSlot::GeneralDecision, decision)]).unwrap();
    tokio::time::timeout(Duration::from_secs(25), async {
        while memory_provider.observation_review.verifications.load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }).await.expect("Perception did not verify the project Observation through General Decision");
    let recall = next.ok("session.create",
        json!({"project_id":project.id,"title":"Observation recall"})).await;
    let recall_id = recall["session_id"].as_str().unwrap();
    let lexical = wait_for_observation(&mut next, recall_id, REQUEST_OBSERVATION).await;
    let lexical_observations = lexical["observations"].as_array().unwrap();
    let [expected] = lexical_observations.as_slice() else {
        panic!("expected a single verified Observation: {lexical}");
    };
    assert_eq!(expected["content"], OBSERVATION_FACT);
    let citation = &expected["citation"];
    assert_eq!(citation["revision"], 1);
    assert!(citation["source"]["Observation"].is_array(), "{citation}");
    assert_eq!(citation["field"], "Content");
    assert_eq!(citation["start_byte"], 0);
    assert_eq!(citation["end_byte"], OBSERVATION_FACT.len());
    let [support] = expected["evidence"].as_array().unwrap().as_slice() else {
        panic!("expected one exact supporting Memory citation: {expected}");
    };
    let hex_id = |value: &Value| -> String {
        value.as_array().unwrap().iter()
            .map(|byte| format!("{:02x}", byte.as_u64().unwrap())).collect()
    };
    let support_memory_id = hex_id(&support["source"]["Memory"]);
    let support_owner_id = hex_id(&support["owner_id"]);
    let control = lexical["memories"].as_array().unwrap().iter()
        .find(|row| row["reference"]["memory_id"] == support_memory_id
            && row["reference"]["owner_id"] == support_owner_id)
        .unwrap_or_else(|| panic!("expected the cited Memory in {lexical}"));
    assert_eq!(control["content"], PROJECT_FACT);
    assert_eq!(support["owner_id"], citation["owner_id"]);
    assert_eq!(support["history_generation"], citation["history_generation"]);
    assert_eq!(support["revision"], control["reference"]["revision"]);
    assert_eq!(support["field"], "Content");
    assert_eq!(support["start_byte"], 0);
    assert_eq!(support["end_byte"], PROJECT_FACT.len());

    let claim_tokens: std::collections::BTreeSet<_> = OBSERVATION_FACT.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_owned).collect();
    assert!(OBSERVATION_PARAPHRASE.to_ascii_lowercase().split_whitespace()
        .all(|word| !claim_tokens.contains(word)));
    let semantic_recall = next.ok("session.create",
        json!({"project_id":project.id,"title":"Paraphrase recall"})).await;
    let semantic_recall_id = semantic_recall["session_id"].as_str().unwrap();
    let paraphrase = wait_for_observation(&mut next, semantic_recall_id, REQUEST_PARAPHRASE).await;
    assert_eq!(paraphrase["observations"], lexical["observations"]);
    assert!(paraphrase["memories"].as_array().unwrap().contains(control), "{paraphrase}");

    // Save edits directly while the gateway is running, as a gateway-only profile does.
    save_switchboard_config(library.root(), &[(ModelSlot::GeneralDecision, None)]).unwrap();
    let review = &memory_provider.observation_review;
    let original_calls = review.original_decision_calls.load(Ordering::Relaxed);
    let challenge = next.ok("session.create",
        json!({"project_id":project.id,"title":"New evidence"})).await;
    let challenge_id = challenge["session_id"].as_str().unwrap();
    next.ok("prompt.submit", json!({
        "session_id":challenge_id, "submission_id":"challenge", "text":PROJECT_CHALLENGE
    })).await;
    assert_eq!(next.event("message.complete").await["payload"]["status"], "complete");
    let challenge_record = library.session(challenge_id).unwrap().directory.clone();
    memory_capture_receipt(&challenge_record, 0).await;
    assert_eq!(review.original_decision_calls.load(Ordering::Relaxed), original_calls);

    let vault = EndpointStore::open(&library.root().join("providers")).unwrap();
    let mut replacement = vault.config("replacement-decision").unwrap();
    replacement.model = "fixture-replacement-decision".into();
    vault.save(Some("replacement-decision"), "replacement-decision", &replacement).unwrap();
    let mut replacement_decision = replacement_decision.unwrap();
    replacement_decision.model = None;
    save_switchboard_config(library.root(), &[(ModelSlot::GeneralDecision, Some(replacement_decision))]).unwrap();
    timeout(Duration::from_secs(40), review.started.notified())
        .await.expect("material challenge never reached Verify for the pending claim");
    assert_eq!(review.original_decision_calls.load(Ordering::Relaxed), original_calls);

    let pending = next.ok("session.create",
        json!({"project_id":project.id,"title":"Observation pending review"})).await;
    let pending_id = pending["session_id"].as_str().unwrap();
    let withheld = timeout(Duration::from_secs(15),
        query_observation(&mut next, pending_id, "pending-review", REQUEST_PARAPHRASE))
        .await.expect("recall did not finish while Verify was held");
    assert!(withheld["search_id"].is_string() && withheld["result_id"].is_string(), "{withheld}");
    assert_ne!(withheld["search_id"], paraphrase["search_id"]);
    assert_eq!(withheld.get("observations"), None, "{withheld}");
    assert!(withheld["memories"].as_array().unwrap().contains(control), "{withheld}");

    // The Switchboard slot stays unchanged while the endpoint it inherits is edited.
    replacement.model = "fixture-updated-decision".into();
    vault.save(Some("replacement-decision"), "replacement-decision", &replacement).unwrap();
    review.finish.notify_one();
    timeout(Duration::from_secs(30), review.updated_decision_verified.notified())
        .await.expect("Perception did not verify through the edited endpoint's default model");

    let restored = wait_for_observation(&mut next, pending_id, REQUEST_OBSERVATION).await;
    assert_eq!(restored["observations"], lexical["observations"]);

    let before_rewind = restarted.private_request("plugins.memory.archive_search", json!({
        "session_id":pending_id, "query":"Copper Finch 862"
    })).await;
    assert!(before_rewind["hits"].as_array().is_some_and(|hits| hits.iter().any(|hit| {
        hit["text"].as_str().is_some_and(|text| text.contains(PROJECT_CHALLENGE))
    })), "{before_rewind}");
    set_provider("off");
    let rewound = restarted.rewind(challenge_id, 0).await;
    assert_eq!(rewound["kept_turns"], 0);
    assert_eq!(rewound["memory_synced"], false);
    let stopped: Value = saved_json(&challenge_record);
    assert_eq!(stopped["turns"], json!([]));
    assert_eq!(stopped["authority"]["source_rewinds"][0]["acknowledged"], false);

    drop(next);
    restarted.shutdown().await;
    set_provider("reliquary");
    let restarted = PortableGateway::start(&binary, library.root(), &provider.config()).await;
    let mut next = restarted.client().await;
    next.ok("session.resume", json!({"session_id":challenge_id})).await;
    next.ok("session.resume", json!({"session_id":pending_id})).await;
    timeout(Duration::from_secs(25), async {
        loop {
            let row: Value = saved_json(&challenge_record);
            if row["authority"]["source_rewinds"][0]["acknowledged"] == true {
                assert!(row["authority"]["source_rewinds"][0]["resulting_head"].is_array());
                assert!(row["authority"]["source_rewinds"][0]["removed_message_uids"].is_array());
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }).await.expect("committed rewind never reached REL");
    let removed = restarted.private_request("plugins.memory.archive_search", json!({
        "session_id":pending_id, "query":"Copper Finch 862"
    })).await;
    assert!(!removed.to_string().contains(PROJECT_CHALLENGE));

    next.ok("prompt.submit", json!({
        "session_id":challenge_id, "submission_id":"after-rewind", "text":PROJECT_CONTROL
    })).await;
    assert_eq!(next.event("message.complete").await["payload"]["status"], "complete");
    memory_capture_receipt(&challenge_record, 1).await;

    restarted.private_request("catalog.session.set", json!({
        "session_id":source_id, "archived":true
    })).await;
    let archived = wait_for_observation(&mut next, pending_id, REQUEST_PARAPHRASE).await;
    assert_eq!(archived["observations"], lexical["observations"]);

    set_provider("off");
    let deleted = restarted.private_request("catalog.session.delete", json!({"session_id":source_id})).await;
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["memory_synced"], false);
    assert!(library.session(source_id).is_err());
    assert!(library.pending_memory_deletions().unwrap().iter().any(|id| id == source_id));
    drop(next);
    restarted.shutdown().await;

    set_provider("reliquary");
    let restarted = PortableGateway::start(&binary, library.root(), &provider.config()).await;
    let mut next = restarted.client().await;
    next.ok("session.resume", json!({"session_id":pending_id})).await;
    timeout(Duration::from_secs(25), async {
        while library.pending_memory_deletions().unwrap().contains(&source_id.to_owned()) {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }).await.expect("committed deletion never reached REL");
    // A result is withheld while the memory it came from is changing, as it is just after a removal.
    timeout(Duration::from_secs(60), async {
        for attempt in 0.. {
            let terminal = query_observation(&mut next, pending_id, &format!("terminal-source-{attempt}"), REQUEST_OBSERVATION).await;
            assert!(!terminal.to_string().contains(PROJECT_FACT), "{terminal}");
            assert_eq!(terminal.get("observations"), None, "{terminal}");
            if let Some(memories) = terminal["memories"].as_array() {
                assert!(memories.iter().any(|row| row["content"] == PROJECT_CONTROL), "{terminal}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }).await.expect("the independent Memory was withheld after the removal settled");
    drop(next);
    assert!(mercury_gateway::stock_plugins::delete_profile(&profiles, "office").is_err());
    assert!(state.is_dir());
    restarted.shutdown().await;
    mercury_gateway::stock_plugins::delete_profile(&profiles, "office").unwrap();
    assert!(!state.exists(), "the managed Archive and Echo copies should be removed");
    assert!(!library.root().exists());
    assert!(store.is_dir(), "the shared store root belongs to all profiles");
}

#[path = "websocket/profile_notes.rs"]
mod profile_notes;

#[tokio::test]
async fn disabled_memory_ignores_broken_enrollment_and_profile_notes() {
    use mercury_engine::settings::ProfileSettings;
    use mercury_library::Library;
    use std::fs;

    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let native = root.path().join("reliquary");
    fs::create_dir(&native).unwrap();
    fs::write(native.join("capture-enrollment-v1.json"), b"invalid").unwrap();
    let notes = root.path().join("memories");
    fs::create_dir(&notes).unwrap();
    fs::write(notes.join("MEMORY.md"), PROFILE_NOTE).unwrap();
    let settings = json!({"memory_provider":"off"});
    ProfileSettings::update(root.path(), settings.as_object().unwrap()).unwrap();

    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let session = client.ok("session.create", json!({"title":"Disabled memory"})).await;
    let id = session["session_id"].as_str().unwrap();
    client.ok("prompt.submit", json!({"session_id":id,"submission_id":"disabled","text":CONTEXT_PROBE})).await;
    let completed = client.event("message.complete").await;
    let report = context_report(&completed);
    assert_eq!(report, json!({"memory_requests":0,"included_fact":false,
        "notes_visible":false,"notes_tool":false,"query_tool":false}));
    let directory = Library::open(root.path()).unwrap().session(id).unwrap().directory;
    let record: Value = serde_json::from_value(saved_json(&directory)).unwrap();
    assert!(record["authority"]["receipts"][0]["capture"].is_null());
    drop(client);
    gateway.shutdown().await.unwrap();
    assert_eq!(provider.memory_requests.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn ticket_auth_is_single_use_and_boundaries_fail_closed() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let http = reqwest::Client::new();
    let mint = format!("{}/api/auth/ws-ticket", gateway.http_url());
    assert_eq!(
        http.post(&mint).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http.post(&mint)
            .bearer_auth("incorrect")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http.post(&mint)
            .bearer_auth(gateway.token())
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        http.post(&mint)
            .bearer_auth(gateway.token())
            .header("Host", format!("evil.example:{}", gateway.address().port()))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(connect_async(gateway.websocket_url()).await.is_err());
    let ticket: Value = http
        .post(&mint)
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = format!(
        "{}?ticket={}",
        gateway.websocket_url(),
        ticket["ticket"].as_str().unwrap()
    );
    let (mut ws, _) = connect_async(&url).await.unwrap();
    assert!(
        connect_async(&url).await.is_err(),
        "a redeemed ticket must never work twice"
    );
    ws.close(None).await.unwrap();
    let mut native = Client::native(&gateway).await;
    assert_eq!(
        native.ok("gateway.ping", json!({})).await,
        json!({"ok":true})
    );
    let description = native.ok("runtime.describe", json!({})).await;
    assert_eq!(description["profile_id"], "default");
    assert!(
        description["session_create"]["parameters"]
            .as_array()
            .unwrap()
            .contains(&json!("model"))
    );
    assert_eq!(
        native.call("python.exec", json!({})).await["error"]["code"],
        -32601
    );
    assert_eq!(
        native
            .call("session.list", json!({"profile":"another"}))
            .await["error"]["data"]["reason"],
        "unsupported_profile"
    );
    native.socket.close(None).await.unwrap();
    // Stock clients read -32601 as "this gateway lacks the method", on either connection.
    let mut legacy = Client::legacy(&gateway).await;
    assert_eq!(legacy.call("python.exec", json!({})).await["error"]["code"], -32601);
    // The mobile client opens its agent before it has a session handle.
    for params in [
        json!({"include_sessions":true}),
        json!({"profile":"default","include_sessions":true}),
    ] {
        let listed = legacy.ok("profiles.list", params).await;
        assert_eq!(listed["profiles"].as_array().unwrap().len(), 1);
        assert_eq!(listed["profiles"][0]["name"], "default");
    }
    let caps = legacy.ok("groups.capabilities", json!({})).await;
    assert_eq!(caps["methods"], json!([]));
    assert_eq!(caps["driver"], false);
    for method in ["profiles.list", "groups.capabilities"] {
        let reply = legacy.call(method, json!({"profile":"another"})).await;
        assert_eq!(reply["error"]["data"]["reason"], "unsupported_profile");
    }
    for method in ["groups.list_all", "groups.create", "profiles.create", "projects.tree"] {
        let reply = legacy.call(method, json!({"name":"blocked"})).await;
        assert!(reply.get("error").is_some(), "{method}: {reply}");
    }
    let refused = legacy.call("profiles.describe", json!({})).await;
    assert_eq!(refused["error"]["code"], 4001);
    assert_eq!(refused["error"]["data"]["reason"], "unsupported_control");
    legacy.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
    let mut unsafe_config = GatewayConfig::new(root.path(), provider.config());
    unsafe_config.bind = "0.0.0.0:0".parse().unwrap();
    assert!(Gateway::start(unsafe_config).await.is_err());
}

#[tokio::test]
async fn mobile_chat_commands_are_limited_to_the_attached_profile_owner() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut owner = Client::legacy(&gateway).await;
    let session = owner.ok("session.create", json!({"title":"Mobile commands"})).await;
    let sid = session["session_id"].as_str().unwrap();
    let mut completion = owner.ok("complete.slash", json!({"session_id":sid,"text":"/"})).await;
    let items = completion["items"].as_array_mut().unwrap();
    let mut names: Vec<_> = items.iter().map(|item| item["text"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(names, ["/compact", "/compress", "/status"]);

    for name in ["status", "compact"] {
        let result = owner.ok("command.dispatch", json!({"session_id":sid,"name":name})).await;
        assert_eq!(result["type"], "exec");
    }
    let result = owner.ok("session.compress", json!({"session_id":sid})).await;
    assert_eq!(result["status"], "noop");
    for (method, params) in [
        ("command.dispatch", json!({"session_id":sid,"name":"archive"})),
        ("session.compress", json!({"session_id":sid,"action":"keep_alive"})),
        ("session.compress", json!({"session_id":sid,"profile":"another"})),
    ] {
        assert!(owner.call(method, params).await.get("error").is_some(), "{method}");
    }
    let mut unattached = Client::legacy(&gateway).await;
    let result = unattached.call("session.compress", json!({"session_id":sid})).await;
    assert_eq!(result["error"]["data"]["reason"], "not_attached");
    unattached.socket.close(None).await.unwrap();
    owner.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_desktop_reads_readiness_before_opening_a_session() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut desktop = Client::legacy(&gateway).await;

    let setup = desktop.ok("setup.status", json!({})).await;
    assert_eq!(setup["provider_configured"], true);
    assert_eq!(setup["ready"], true);
    // A profile outside the app's data folder reports where its credentials go instead.
    assert_eq!(setup["credentials"]["storage"], "owner_only_files");
    assert!(setup["credentials"]["reason"]
        .as_str()
        .unwrap()
        .contains("outside the app's data folder"));

    let runtime = desktop.ok("setup.runtime_check", json!({})).await;
    assert_eq!(runtime["ok"], true);
    assert_eq!(runtime["model"], "fixture-model");
    assert_eq!(
        desktop
            .ok("onboarding.state", json!({"assume_fresh":true}))
            .await,
        json!({"run":false,"eligible":false})
    );

    let wrong_profile = desktop.call("setup.status", json!({"profile":"another"})).await;
    assert_eq!(
        wrong_profile["error"]["data"]["reason"],
        "unsupported_profile"
    );
    let profile_config = desktop.call("config.show", json!({})).await;
    assert_eq!(
        profile_config["error"]["data"]["reason"],
        "unsupported_control"
    );

    desktop.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_disconnected_approval_expires_once_at_the_engine_deadline() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    mercury_engine::settings::ProfileSettings::update(
        root.path(), json!({"approval_timeout":2}).as_object().unwrap(),
    ).unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let mut viewer = Client::native(&gateway).await;
    let session = client.ok("session.create", json!({"title":"Expiry"})).await;
    let sid = &session["session_id"];
    let snapshot = viewer.ok("session.resume", json!({"session_id":sid})).await;
    client.ok("prompt.submit", json!({"session_id":sid,"text":"Read the clock"})).await;
    let request = client.event("approval.request").await;
    let id = &request["payload"]["prompt_id"];
    assert_eq!(request["payload"]["timeout_s"], 2);
    client.socket.close(None).await.unwrap();
    let settled = viewer.event_with_timeout("approval.settled", 10).await;
    assert_eq!(settled["payload"]["prompt_id"], *id);
    assert_eq!(settled["payload"]["status"], "expired");
    assert_eq!(viewer.event("message.complete").await["payload"]["text"], "Tool denied.");

    let mut resumed = Client::native(&gateway).await;
    resumed.ok("session.resume", json!({"session_id":sid})).await;
    let late = resumed.ok("request.answer", json!({"id":id,"result":{"choice":"once"}})).await;
    assert_eq!(late["status"], "expired");
    let replay = resumed.ok("session.events.since", json!({
        "session_id":sid,"last_sequence":request["seq"],"replay_epoch":snapshot["replay_epoch"]
    })).await;
    let decisions: Vec<_> = replay["events"].as_array().unwrap().iter()
        .filter(|event| matches!(event["type"].as_str(), Some("approval.settled" | "approval.cancelled"))).collect();
    assert_eq!(decisions, [&settled]);
    assert_eq!(resumed.ok("approval.pending", json!({"session_id":sid})).await["approvals"], json!([]));
    viewer.socket.close(None).await.unwrap();
    resumed.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_turn_survives_reconnect_approval_and_restart_with_rust_history() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let create = json!({"request_id":"create-once","source":"gui","title":"Clock test","cwd":workspace.path(),"model":"fixture-model"});
    let session = client.ok("session.create", create.clone()).await;
    let sid = session["session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        client.ok("session.create", create.clone()).await["session_id"],
        sid
    );
    assert_eq!(session["messages"], json!([]));
    assert_eq!(session["execution_generation"], 0);
    let receipt = client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"send-once","text":"Read the clock"}),
        )
        .await;
    assert_eq!(receipt["ref"]["session_id"], sid);
    assert_eq!(receipt["status"], "started");
    let approval = client.event("approval.request").await;
    let prompt = approval["payload"]["prompt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let generation = approval["execution_generation"].as_u64().unwrap();
    assert_eq!(approval["payload"]["choices"], json!(["once", "deny"]));
    let edits = json!({"approval_mode":"off"});
    mercury_engine::settings::ProfileSettings::update(root.path(), edits.as_object().unwrap())
        .unwrap();
    assert_eq!(
        client.ok("gateway.ping", json!({})).await["ok"],
        true,
        "heartbeats must work while tools wait"
    );
    assert_eq!(client.call("approval.respond",json!({"session_id":sid,"prompt_id":prompt,"execution_generation":0,"choice":"once"})).await["error"]["data"]["reason"],"stale_generation");
    client.socket.close(None).await.unwrap();
    let mut resumed = Client::native(&gateway).await;
    assert_eq!(resumed.call("approval.respond",json!({"session_id":sid,"prompt_id":prompt,"execution_generation":generation,"choice":"once"})).await["error"]["data"]["reason"],"not_attached");
    let snapshot = resumed
        .ok("session.resume", json!({"session_id":sid}))
        .await;
    assert_eq!(snapshot["running"], true);
    assert_eq!(snapshot["info"]["approval_mode"], "manual");
    assert_eq!(snapshot["prompts"][0]["prompt_id"], prompt);
    assert_eq!(
        resumed
            .ok(
                "prompt.submit",
                json!({"session_id":sid,"submission_id":"send-once","text":"Read the clock"})
            )
            .await["admission_id"],
        receipt["admission_id"],
        "retry must not run a second tool call"
    );
    assert_eq!(resumed.ok("approval.respond",json!({"session_id":sid,"prompt_id":prompt,"execution_generation":generation,"choice":"once"})).await["status"],"resolved");
    let complete = resumed.event("message.complete").await;
    assert_eq!(complete["payload"]["status"], "complete");
    assert_eq!(complete["payload"]["text"], "Clock read successfully.");
    let history = resumed
        .ok("session.history", json!({"session_id":sid}))
        .await;
    assert_eq!(history["count"], 4);
    assert_eq!(history["messages"][2]["name"], "get_current_time");
    let clock: Value =
        serde_json::from_str(history["messages"][2]["content"].as_str().unwrap()).unwrap();
    assert!(clock["utc"].as_str().unwrap().ends_with('Z'));
    let terminal = resumed
        .ok(
            "prompt.receipt",
            json!({"session_id":sid,"admission_id":receipt["admission_id"],"include_result":true}),
        )
        .await;
    assert_eq!(terminal["status"], "terminal");
    assert_eq!(terminal["outcome"], "complete");
    let replay = resumed
        .ok(
            "session.events.since",
            json!({"session_id":sid,"last_seen":0,"replay_epoch":snapshot["replay_epoch"]}),
        )
        .await;
    assert_eq!(replay["truncated"], false);
    assert!(
        replay["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "message.complete")
    );
    let mismatch = resumed
        .ok(
            "session.events.since",
            json!({"session_id":sid,"last_seen":100,"replay_epoch":"old-process"}),
        )
        .await;
    assert_eq!(mismatch["snapshot_required"], true);
    let snapshot = resumed
        .ok(
            "session.resume",
            json!({"session_id":sid,"omit_messages":true}),
        )
        .await;
    assert_eq!(snapshot["messages"], json!([]));
    assert_eq!(snapshot["message_count"], 4);
    assert_eq!(snapshot["running"], false);
    assert_eq!(snapshot["info"]["approval_mode"], "off");
    let mutation = json!({"session_id":sid,"request_id":"rename-once","operation":"rename","expected_revision":snapshot["revision"],"payload":{"title":"Renamed clock"}});
    let renamed = resumed.ok("session.mutate", mutation.clone()).await;
    assert_eq!(resumed.ok("session.mutate", mutation).await, renamed);
    assert_eq!(resumed.call("session.mutate",json!({"session_id":sid,"request_id":"rename-stale","operation":"rename","expected_revision":0,"payload":{"title":"Wrong"}})).await["error"]["data"]["reason"],"revision_conflict");
    resumed.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
    // The new listener opens the exact native JSON transcript; no Python process is involved.
    let gateway = provider.gateway(&root).await;
    let mut restarted = Client::native(&gateway).await;
    let restored = restarted
        .ok("session.resume", json!({"session_id":sid}))
        .await;
    assert_eq!(restored["message_count"], 4);
    let retried = restarted.ok("prompt.submit",json!({"session_id":sid,"submission_id":"send-once","text":"Read the clock"})).await;
    assert_eq!(retried["admission_id"],receipt["admission_id"]);
    assert_eq!(retried["status"],"terminal");
    assert_eq!(restarted.call("prompt.submit",json!({"session_id":sid,"submission_id":"send-once","text":"different"})).await["error"]["data"]["reason"],"admission_conflict");
    assert_eq!(restored["info"]["title"], "Renamed clock");
    assert_eq!(
        restarted.ok("session.create", create).await["session_id"],
        sid,
        "creation identity persists across restart"
    );
    assert_eq!(
        restarted
            .ok("session.list", json!({"scope":"stored"}))
            .await["sessions"][0]["id"],
        sid
    );
    restarted.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_create_retry_names_changed_fields_and_keeps_equivalent_retries_idempotent() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut first = Client::native(&gateway).await;
    let mut second = Client::native(&gateway).await;
    let create = json!({
        "request_id":"create-named-fields","source":"gui","title":"Named fields",
        "cwd":workspace.path(),"model":"fixture-model"
    });

    // Two concurrent retries of one request return the same session.
    let (a, b) = tokio::join!(
        first.ok("session.create", create.clone()),
        second.ok("session.create", create.clone())
    );
    let sid = a["session_id"].as_str().unwrap().to_owned();
    assert_eq!(b["session_id"], sid);

    // An equivalent retry (a provider alias, explicit generation defaults) is the same request.
    assert_eq!(
        first
            .ok(
                "session.create",
                json!({
                    "request_id":"create-named-fields","source":"gui","title":"Named fields",
                    "cwd":workspace.path(),"model":"fixture-model",
                    "provider":"current","generation_options":{}
                })
            )
            .await["session_id"],
        sid
    );

    // A changed request keeps request_conflict and names the changed fields, sorted, without values.
    let refused = first
        .call(
            "session.create",
            json!({
                "request_id":"create-named-fields","source":"gui","title":"Other title",
                "cwd":workspace.path(),"model":"other-model"
            }),
        )
        .await;
    assert_eq!(refused["error"]["code"], 4001);
    assert_eq!(refused["error"]["data"]["reason"], "request_conflict");
    assert_eq!(refused["error"]["data"]["fields"], json!(["model", "title"]));
    let reported = refused.to_string();
    assert!(
        reported.contains("changed: model, title"),
        "the detail lists names in order: {reported}"
    );
    assert!(!reported.contains("other-model") && !reported.contains("Other title"));

    first.socket.close(None).await.unwrap();
    second.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();

    // The restored fingerprint refuses the same way after an owner restart.
    let gateway = provider.gateway(&root).await;
    let mut restored = Client::native(&gateway).await;
    assert_eq!(
        restored.ok("session.create", create).await["session_id"],
        sid
    );
    let refused = restored
        .call(
            "session.create",
            json!({
                "request_id":"create-named-fields","source":"gui","title":"Named fields",
                "cwd":workspace.path(),"model":"other-model",
                "generation_options":{"reasoning_effort":"high"}
            }),
        )
        .await;
    assert_eq!(refused["error"]["data"]["reason"], "request_conflict");
    assert_eq!(
        refused["error"]["data"]["fields"],
        json!(["generation_options", "model"])
    );
    restored.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_legacy_peer_cannot_admit_an_interrupt() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut native = Client::native(&gateway).await;
    let sid = native
        .ok("session.create", json!({"title":"Legacy interrupt"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let head = native
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"legacy-interrupt-head","text":"slow"}))
        .await;
    native.event("message.delta").await;

    // A legacy connection may queue, but may not stop a turn.
    let mut legacy = Client::legacy(&gateway).await;
    let refused = legacy
        .call(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"legacy-interrupt","text":"replace it",
                "interrupt_admission_id":head["admission_id"]}),
        )
        .await;
    assert_eq!(refused["error"]["data"]["reason"], "unsupported_control", "{refused}");
    let state = native.ok("session.resume", json!({"session_id":sid})).await;
    assert_eq!(state["running"], true, "the running turn was not stopped: {state}");
    let pending = state["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 1, "no replacement receipt was created: {state}");
    assert_eq!(pending[0]["submission_id"], "legacy-interrupt-head", "{state}");
    assert_eq!(pending[0]["status"], "started", "{state}");

    // The same request from the native protocol is admitted beside the running turn.
    let admitted = native
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"native-interrupt","text":"replace it",
                "interrupt_admission_id":head["admission_id"]}),
        )
        .await;
    assert_eq!(admitted["status"], "queued", "{admitted}");
    legacy.socket.close(None).await.unwrap();
    native.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_queued_submission_starts_when_idle_and_waits_behind_a_busy_turn() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut legacy = Client::legacy(&gateway).await;
    let sid = legacy
        .ok("session.create", json!({"title":"Legacy queue"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let idle = legacy
        .ok("prompt.submit", json!({"session_id":sid,"text":"hello","queued":true}))
        .await;
    assert_eq!(idle["status"], "streaming", "{idle}");
    let idle_admission = idle["admission_id"].as_str().unwrap().to_owned();
    let complete = legacy.event("message.complete").await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    assert_eq!(complete["admission_id"], idle_admission.as_str(), "{complete}");

    provider.observation_review.hold_next_reply.store(true, Ordering::Release);
    let head = legacy
        .ok("prompt.submit", json!({
            "session_id":sid,"submission_id":"legacy-busy-head","text":"hello","queued":true
        }))
        .await;
    assert_eq!(head["status"], "streaming", "{head}");
    let queued = legacy
        .ok("prompt.submit", json!({
            "session_id":sid,"submission_id":"legacy-busy-queued","text":"hello","queued":true
        }))
        .await;
    assert_eq!(queued["status"], "queued", "{queued}");
    assert!(queued["admission_id"].is_string(), "{queued}");
    assert_ne!(queued["admission_id"], head["admission_id"]);

    let busy = legacy
        .call("prompt.submit", json!({
            "session_id":sid,"submission_id":"legacy-busy-refused","text":"hello"
        }))
        .await;
    assert_eq!(busy["error"]["data"]["reason"], "session_busy", "{busy}");
    assert_eq!(
        legacy.ok("session.status", json!({"session_id":sid})).await["output"],
        "Running"
    );

    provider.observation_review.finish.notify_one();
    let first = legacy.event("message.complete").await;
    assert_eq!(first["payload"]["status"], "complete", "{first}");
    assert_eq!(first["admission_id"], head["admission_id"], "{first}");
    let second = legacy.event("message.complete").await;
    assert_eq!(second["payload"]["status"], "complete", "{second}");
    assert_eq!(second["admission_id"], queued["admission_id"], "{second}");

    legacy.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_stream_offsets_busy_and_native_interrupt_are_real_transport_operations() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut legacy = Client::legacy(&gateway).await;
    let sid = legacy
        .ok("session.create", json!({"title":"Streaming"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        legacy
            .ok("prompt.submit", json!({"session_id":sid,"text":"hello"}))
            .await["status"],
        "streaming"
    );
    let delta = legacy.event("message.delta").await;
    assert_eq!(delta["payload"]["offset"], 0);
    let delta = legacy.event("message.delta").await;
    assert_eq!(
        delta["payload"]["offset"], 9,
        "offsets are UTF-16 code units"
    );
    legacy.event("message.complete").await;
    let mut native = Client::native(&gateway).await;
    native.ok("session.resume", json!({"session_id":sid})).await;
    native
        .ok("prompt.submit", json!({"session_id":sid,"text":"slow"}))
        .await;
    native.event("message.delta").await;
    assert_eq!(
        native
            .call("prompt.submit", json!({"session_id":sid,"text":"another"}))
            .await["error"]["data"]["reason"],
        "session_busy"
    );
    let queued = native.ok("prompt.submit",json!({"session_id":sid,"text":"another","queued":true})).await;
    assert_eq!(queued["status"],"queued");
    let cancelled = native.ok("prompt.cancel",json!({"session_id":sid,"admission_id":queued["admission_id"]})).await;
    assert_eq!(cancelled["outcome"],"cancelled");
    assert_eq!(
        native
            .call(
                "session.interrupt",
                json!({"session_id":sid,"execution_generation":1})
            )
            .await["error"]["data"]["reason"],
        "stale_generation"
    );
    let interrupted = native
        .ok(
            "session.interrupt",
            json!({"session_id":sid,"execution_generation":2}),
        )
        .await;
    assert_eq!(interrupted["execution_generation"], 2);
    let complete = native.event("message.complete").await;
    assert_eq!(complete["payload"]["status"], "interrupted");
    assert_eq!(complete["payload"]["text"], "Waiting");
    let snapshot = native.ok("session.resume", json!({"session_id":sid})).await;
    assert_eq!(snapshot["running"], false);
    native.socket.close(None).await.unwrap();
    legacy.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
    let summaries = mercury_library::Library::open(root.path())
        .unwrap()
        .sessions(None)
        .unwrap();
    let history: Value = saved_json(&summaries[0].directory);
    assert_eq!(history["turns"][1]["status"]["state"], "interrupted");
}

#[tokio::test]
async fn legacy_desktop_refreshes_and_answers_live_tool_approval() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut desktop = Client::legacy(&gateway).await;
    let session = desktop.ok("session.create", json!({"source":"gui"})).await;
    let sid = session["session_id"].as_str().unwrap();
    desktop
        .ok("prompt.submit", json!({"session_id":sid,"text":"Read the clock"}))
        .await;

    let approval = desktop.event("approval.request").await;
    let approval_seq = approval["seq"].as_u64().unwrap();
    loop {
        let info = desktop.event("session.info").await;
        if info["seq"].as_u64().unwrap() > approval_seq {
            assert_eq!(info["session_id"], sid);
            break;
        }
    }

    let pending = desktop.ok("approval.pending", json!({"session_id":sid})).await;
    let request_id = approval["payload"]["request_id"].as_str().unwrap();
    assert_eq!(pending["approvals"][0]["request_id"], request_id);
    assert_eq!(
        desktop
            .ok("approval.respond", json!({"session_id":sid,"request_id":request_id,"choice":"once"}))
            .await["resolved"],
        1
    );
    let tool = desktop.event("tool.complete").await;
    assert!(tool["payload"]["result"]["utc"].is_string());
    let complete = desktop.event("message.complete").await;
    assert_eq!(complete["payload"]["status"], "complete");

    desktop.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_slash_commands_preserve_busy_and_approval_controls() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let created = client.ok("slash.exec", json!({"command":"/new Command fixture"})).await;
    let sid = created["result"]["session_id"].as_str().unwrap();
    client.ok("prompt.submit", json!({"session_id":sid,"text":"Read the clock"})).await;
    let approval = client.event("approval.request").await;
    for command in ["/compact", "/model another-fixture"] {
        let blocked = client.call("slash.exec", json!({"session_id":sid,"command":command})).await;
        assert_eq!(blocked["error"]["data"]["reason"], "session_busy", "{blocked}");
    }

    let queued = client.ok("slash.exec", json!({"session_id":sid,"command":"/q Next question"})).await;
    assert_eq!(queued["result"]["status"], "queued");
    let cancel = client.ok("prompt.cancel", json!({
        "session_id":sid,"admission_id":queued["result"]["admission_id"]
    })).await;
    assert_eq!(cancel["outcome"], "cancelled");

    let stale = client.call("slash.exec", json!({
        "session_id":sid,"command":"/deny","execution_generation":0
    })).await;
    assert_eq!(stale["error"]["data"]["reason"], "stale_generation", "{stale}");
    let denied = client.ok("slash.exec", json!({"session_id":sid,"command":"/DENY"})).await;
    assert_eq!(denied["result"]["status"], "resolved");
    let settled = client.event("approval.settled").await;
    assert_eq!(settled["payload"]["prompt_id"], approval["payload"]["prompt_id"]);
    assert_eq!(client.event("message.complete").await["payload"]["text"], "Tool denied.");

    let compacted = client.ok("slash.exec", json!({"session_id":sid,"command":"/compact"})).await;
    assert!(compacted["result"]["compressed"].is_boolean());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn denial_provider_errors_and_shutdown_persist_their_real_outcomes() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    client.socket.send(Message::Text("{".into())).await.unwrap();
    assert_eq!(client.frame("malformed request error", 5).await["error"]["code"], -32700);
    let sid = client.ok("session.create", json!({"title":"Denial"})).await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"text":"Read the clock"}),
        )
        .await;
    let approval = client.event("approval.request").await;
    let response = json!({"session_id":sid,"prompt_id":approval["payload"]["prompt_id"],"execution_generation":approval["execution_generation"],"choice":"deny"});
    let mut standing = response.clone();
    standing["choice"] = json!("session");
    assert_eq!(
        client.call("approval.respond", standing).await["error"]["code"],
        -32602
    );
    client.ok("approval.respond", response).await;
    let complete = client.event("message.complete").await;
    assert_eq!(complete["payload"]["text"], "Tool denied.");
    let history = client
        .ok("session.history", json!({"session_id":sid}))
        .await;
    assert_eq!(history["messages"][2]["approved"], false);
    assert!(
        history["messages"][2]["content"]
            .as_str()
            .unwrap()
            .contains("denied")
    );
    client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"text":"provider-error"}),
        )
        .await;
    let failed = client.event("message.complete").await;
    assert_eq!(failed["payload"]["status"], "error");
    assert!(
        failed["payload"]["error"]
            .as_str()
            .unwrap()
            .contains("fixture rejected")
    );
    client
        .ok("prompt.submit", json!({"session_id":sid,"text":"slow"}))
        .await;
    client.event("message.delta").await;
    gateway.shutdown().await.unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let history: Value = saved_json(&library.session_dir(&sid).unwrap());
    assert_eq!(history["turns"][1]["status"]["state"], "failed");
    assert_eq!(history["turns"][2]["status"]["state"], "interrupted");
}

#[tokio::test]
async fn ported_rust_client_replays_native_completion_after_a_real_disconnect() {
    use mercury_gateway::client::{
        ClientError, ClientMessage, ClientOptions, ConnectionState, GatewayClient,
    };
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let client = GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        ..ClientOptions::default()
    });
    let mut messages = client.subscribe();
    client
        .connect_native(&gateway.http_url(), gateway.token())
        .await
        .unwrap();
    assert_eq!(client.connection_state(), ConnectionState::Open);
    let sid = client
        .request("session.create", json!({"title":"Ported client"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .request(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"rust-client-turn","text":"Read the clock"}),
        )
        .await
        .unwrap();
    let approval = loop {
        if let ClientMessage::Event(event) = timeout(Duration::from_secs(5), messages.recv())
            .await
            .unwrap()
            .unwrap()
            && event["type"] == "approval.request"
        {
            break event;
        }
    };
    let watermark = client.watermarks()[&sid].as_u64().unwrap();
    assert!(watermark > 0);
    client.close();
    assert!(
        !client.session_replay_barrier(&sid).unwrap().wait().await,
        "disconnected history reads must be discarded"
    );
    // Another attached native viewer completes the actual engine approval while
    // the ported client has no socket. Its old cursor now has a real replay gap.
    let mut other = Client::native(&gateway).await;
    other.ok("session.resume", json!({"session_id":sid})).await;
    other.ok("approval.respond",json!({"session_id":sid,"prompt_id":approval["payload"]["prompt_id"],"execution_generation":approval["execution_generation"],"choice":"once"})).await;
    other.event("message.complete").await;
    client
        .connect_native(&gateway.http_url(), gateway.token())
        .await
        .unwrap();
    if let Some(barrier) = client.session_replay_barrier(&sid) {
        assert!(
            timeout(Duration::from_secs(5), barrier.wait())
                .await
                .unwrap()
        );
    }
    let mut completions = vec![];
    while let Ok(message) = messages.try_recv() {
        if let ClientMessage::Event(event) = message
            && event["type"] == "message.complete"
        {
            completions.push(event);
        }
    }
    assert_eq!(
        completions.len(),
        1,
        "replayed completion must dispatch exactly once"
    );
    assert_eq!(completions[0]["replayed"], true);
    assert_eq!(
        completions[0]["payload"]["text"],
        "Clock read successfully."
    );
    assert!(client.watermarks()[&sid].as_u64().unwrap() > watermark);
    let (ping, history) = tokio::join!(
        client.request("ping", json!({})),
        client.request("session.history", json!({"session_id":sid}))
    );
    assert_eq!(ping.unwrap()["pong"], true);
    assert_eq!(
        history.unwrap()["count"],
        4,
        "RPCs multiplex on the same socket"
    );
    let cancel = mercury_engine::CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        client
            .request_with_cancel("ping", json!({}), Duration::from_secs(1), Some(&cancel))
            .await,
        Err(ClientError::Cancelled)
    ));
    client.close();
    other.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}


#[tokio::test]
async fn local_agent_process_runs_only_after_gateway_approval() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client.ok("session.create",json!({"cwd":workspace.path()})).await["session_id"].clone();
    let marker=workspace.path().join("process-proof.txt");
    for choice in ["deny","once"] {
        client.ok("prompt.submit",json!({"session_id":sid,"text":"run pipe fixture"})).await;
        let pending=client.event("approval.request").await;
        assert!(!marker.exists());
        client.ok("approval.respond",json!({"session_id":sid,"prompt_id":pending["payload"]["prompt_id"],
            "execution_generation":pending["execution_generation"],"choice":choice})).await;
        client.event("message.complete").await;
        if choice=="deny" { assert!(!marker.exists()); }
    }
    assert_eq!(std::fs::read(marker).unwrap(),b"approved");
    let history=client.ok("session.history",json!({"session_id":sid})).await;
    assert!(history["messages"].as_array().unwrap().iter().any(|m|m["role"]=="tool" &&
        m["content"].as_str().is_some_and(|s|s.contains("pipe-probe"))));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn verification_status_reads_the_live_transcript_after_a_real_terminal_run() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    std::fs::write(workspace.path().join("pyproject.toml"), "[project]\nname = \"fixture\"\n").unwrap();
    std::fs::write(
        workspace.path().join("test_ok.py"),
        "import unittest\n\n\nclass Ok(unittest.TestCase):\n    def test_ok(self):\n        self.assertEqual(1, 1)\n",
    )
    .unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    // A bare probe before any workspace is identified reports not applicable.
    let probe = client.ok("verification.status", json!({})).await;
    assert_eq!(probe, json!({"verification": {"status": "not_applicable", "evidence": null}}));
    let sid = client.ok("session.create", json!({"cwd": workspace.path()})).await["session_id"].clone();
    client.ok("prompt.submit", json!({"session_id": sid, "text": "run verification fixture"})).await;
    let pending = client.event("approval.request").await;
    client.ok("approval.respond", json!({"session_id": sid, "prompt_id": pending["payload"]["prompt_id"],
        "execution_generation": pending["execution_generation"], "choice": "once"})).await;
    client.event("message.complete").await;
    let status = client.ok("verification.status", json!({"session_id": sid, "cwd": workspace.path()})).await["verification"].clone();
    assert_eq!(status["status"], "passed");
    assert_eq!(status["session_id"], sid);
    assert_eq!(status["root"], json!(std::fs::canonicalize(workspace.path()).unwrap().display().to_string()));
    assert_eq!(status["evidence"]["status"], "passed");
    assert_eq!(status["evidence"]["kind"], "test");
    assert_eq!(status["evidence"]["exit_code"], 0);
    assert_eq!(status["evidence"]["command"], VERIFICATION_COMMAND);
    assert_eq!(status["changed_paths"], Value::Null);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn background_process_controls_survive_detach_and_stay_in_the_owning_session() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut first = Client::native(&gateway).await;
    let sid = first.ok("session.create", json!({})).await["session_id"].clone();
    for _ in 0..2 {
        first.ok("prompt.submit", json!({"session_id":sid,"text":"run background fixture"})).await;
        let approval = first.event("approval.request").await;
        first.ok("approval.respond", json!({"session_id":sid,"prompt_id":approval["payload"]["prompt_id"],
            "execution_generation":approval["execution_generation"],"choice":"once"})).await;
        first.event("message.complete").await;
    }
    first.ok("session.close", json!({"session_id":sid})).await;
    drop(first);
    let mut client = Client::native(&gateway).await;
    let other = client.ok("session.create",json!({})).await["session_id"].clone();
    assert!(client.call("process.list",json!({"session_id":sid})).await.get("error").is_some());
    client.ok("session.resume",json!({"session_id":sid})).await;
    let rows = client.ok("process.list",json!({"session_id":sid})).await;
    let jobs = rows["processes"].as_array().unwrap();
    assert_eq!(jobs.len(),2);
    assert!(jobs.iter().all(|p| p["status"] == "running"));
    let process = &jobs[0]["session_id"];
    assert_eq!(client.call("process.kill",json!({"session_id":other,"process_id":process})).await["error"]["code"],4044);
    assert_eq!(client.ok("process.stop",json!({"session_id":other})).await["killed"],0);
    assert_eq!(client.ok("process.kill",json!({"session_id":sid,"process_id":process})).await["status"],"killed");
    assert_eq!(client.ok("process.kill",json!({"session_id":sid,"process_id":process})).await["status"],"already_exited");
    assert_eq!(client.ok("process.stop",json!({"session_id":sid})).await["killed"],1);
    assert_eq!(client.ok("process.stop",json!({"session_id":sid})).await["killed"],0);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelling_turn_releases_only_processes_started_in_that_turn() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client.ok("session.create", json!({})).await["session_id"].clone();
    client.ok("prompt.submit", json!({"session_id":sid,"text":"run background fixture"})).await;
    let approval = client.event("approval.request").await;
    client.ok("approval.respond", json!({"session_id":sid,"prompt_id":approval["payload"]["prompt_id"],"execution_generation":approval["execution_generation"],"choice":"once"})).await;
    client.event("message.complete").await;
    let before = client.ok("process.list", json!({"session_id":sid})).await;
    let old = before["processes"][0]["session_id"].as_str().unwrap().to_owned();
    let receipt = client.ok("prompt.submit", json!({"session_id":sid,"submission_id":"abandon","text":"abandon fixture"})).await;
    let approval = client.event("approval.request").await;
    client.ok("approval.respond", json!({"session_id":sid,"prompt_id":approval["payload"]["prompt_id"],"execution_generation":approval["execution_generation"],"choice":"once"})).await;
    let rows = timeout(Duration::from_secs(15), async { loop {
        let rows = client.ok("process.list", json!({"session_id":sid})).await;
        if rows["processes"].as_array().unwrap().len() == 2 { break rows; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }}).await.unwrap();
    let new = rows["processes"].as_array().unwrap().iter().find(|row| row["session_id"] != old).unwrap()["session_id"].as_str().unwrap().to_owned();
    client.ok("prompt.cancel", json!({"session_id":sid,"admission_id":receipt["admission_id"]})).await;
    let complete = client.event("message.complete").await;
    assert_eq!(complete["payload"]["status"], "interrupted");
    let rows = client.ok("process.list", json!({"session_id":sid})).await;
    let rows = rows["processes"].as_array().unwrap();
    assert_eq!(rows.iter().find(|row| row["session_id"] == old).unwrap()["status"], "running");
    assert_eq!(rows.iter().find(|row| row["session_id"] == new).unwrap()["status"], "exited");
    assert_eq!(client.ok("process.stop", json!({"session_id":sid})).await["killed"], 1);
    let receipt = client.ok("prompt.submit", json!({"session_id":sid,"submission_id":"persist","text":"persist fixture"})).await;
    let approval = client.event("approval.request").await;
    client.ok("approval.respond", json!({"session_id":sid,"prompt_id":approval["payload"]["prompt_id"],"execution_generation":approval["execution_generation"],"choice":"once"})).await;
    let id = timeout(Duration::from_secs(15), async { loop {
        let rows = client.ok("process.list", json!({"session_id":sid})).await;
        if let Some(row) = rows["processes"].as_array().unwrap().iter().find(|row| row["status"] == "running" && row["persist_on_release"] == true) { break row["session_id"].as_str().unwrap().to_owned(); }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }}).await.unwrap();
    client.ok("prompt.cancel", json!({"session_id":sid,"admission_id":receipt["admission_id"]})).await;
    assert_eq!(client.event("message.complete").await["payload"]["status"], "interrupted");
    let rows = client.ok("process.list", json!({"session_id":sid})).await;
    assert_eq!(rows["processes"].as_array().unwrap().iter().find(|row| row["session_id"] == id).unwrap()["status"], "running");
    assert_eq!(client.ok("process.stop", json!({"session_id":sid})).await["killed"], 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn group_member_process_remains_controllable_after_viewer_detach() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let library = mercury_library::Library::open(root.path()).unwrap();
    let ada = library.create_bot("Ada", "", "", "").unwrap();
    let grace = library.create_bot("Grace", "", "", "").unwrap();
    let group = library.create_group("Review", &[ada.name, grace.name]).unwrap();
    let chat = library.group_chat(&group.id).unwrap();
    let mut first = Client::native(&gateway).await;
    first.ok("session.resume", json!({"session_id":chat.id})).await;
    first.ok("prompt.submit", json!({"session_id":chat.id,"submission_id":"group-process","text":"group-job"})).await;
    let approval = first.event("approval.request").await;
    first.ok("approval.respond", json!({"session_id":chat.id,"prompt_id":approval["payload"]["prompt_id"],"execution_generation":approval["execution_generation"],"choice":"once"})).await;
    first.event("message.complete").await;
    first.event("message.complete").await;
    first.ok("session.close", json!({"session_id":chat.id})).await;
    drop(first);
    let mut second = Client::native(&gateway).await;
    second.ok("session.resume", json!({"session_id":chat.id})).await;
    let rows = second.ok("process.list", json!({"session_id":chat.id})).await;
    let jobs = rows["processes"].as_array().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["status"], "running");
    assert_eq!(second.ok("process.stop", json!({"session_id":chat.id})).await["killed"], 1);
    gateway.shutdown().await.unwrap();
}

/// Settings › Gateways › Remote: the desktop's remote path (connect_remote,
/// session.create, prompt.submit, approval.respond, message.complete) against
/// a real gateway on this computer.
#[tokio::test]
async fn remote_connect_runs_a_whole_turn_with_approval() {
    use mercury_gateway::client::{ClientMessage, ClientOptions, GatewayClient};
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let client = GatewayClient::new(ClientOptions { heartbeat_interval: Duration::ZERO, heartbeat_deadline: Duration::ZERO, ..ClientOptions::default() });
    let mut messages = client.subscribe();
    // A non-HTTPS remote host is refused before any token is sent.
    assert!(GatewayClient::new(ClientOptions::default()).connect_remote("http://example.com", gateway.token()).await.is_err());
    client.connect_remote(&gateway.http_url(), gateway.token()).await.unwrap();
    let sid = client.request("session.create", json!({"source":"gui","title":"Remote"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    client.request("prompt.submit", json!({"session_id":sid,"text":"Read the clock"})).await.unwrap();
    let mut streamed = String::new();
    loop {
        let Ok(Ok(ClientMessage::Event(event))) = timeout(Duration::from_secs(10), messages.recv()).await else { continue };
        match event["type"].as_str().unwrap_or_default() {
            "message.delta" => streamed.push_str(event["payload"]["text"].as_str().unwrap_or_default()),
            "approval.request" => { client.request("approval.respond", json!({"session_id":sid,"prompt_id":event["payload"]["prompt_id"],
                "execution_generation":event["execution_generation"],"choice":"once"})).await.unwrap(); }
            "message.complete" => break,
            _ => {}
        }
    }
    assert!(!streamed.is_empty(), "the reply streamed back over the remote connection");
    client.close();
}

#[tokio::test]
async fn signed_webhook_runs_the_agent_into_its_own_chat() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let library = mercury_library::Library::open(root.path()).unwrap();
    let hook = library.create_webhook(mercury_library::webhooks::Webhook { name: "deploys".into(), prompt: "Read the clock".into(), events: vec!["push".into()], signature: mercury_library::webhooks::SignatureScheme::Github, ..Default::default() }).unwrap();
    let body = br#"{"ref":"refs/heads/main"}"#.to_vec();
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, hook.secret.as_bytes()), &body);
    let signature = format!("sha256={}", tag.as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>());
    let http = reqwest::Client::new();
    let url = format!("{}/webhooks/deploys", gateway.http_url());
    let post = |sig: String, event: &'static str| http.post(&url).header("x-hub-signature-256", sig).header("x-github-event", event).header("x-github-delivery", "delivery-1").body(body.clone()).send();
    assert_eq!(post("sha256=00".into(), "push").await.unwrap().status(), 401);
    assert_eq!(post(signature.clone(), "issues").await.unwrap().status(), 200);
    let (first, duplicate) = tokio::join!(post(signature.clone(), "push"), post(signature.clone(), "push"));
    let first = first.unwrap(); let duplicate = duplicate.unwrap();
    assert_eq!(first.status(), 202); assert_eq!(duplicate.status(), 202);
    let first: Value = first.json().await.unwrap(); let duplicate: Value = duplicate.json().await.unwrap();
    assert_eq!(first["receipt"]["admission_id"], duplicate["receipt"]["admission_id"]);
    let unkeyed = || http.post(&url).header("x-hub-signature-256", &signature).header("x-github-event", "push").body(body.clone()).send();
    let (a, b) = tokio::join!(unkeyed(), unkeyed());
    let a = a.unwrap(); let b = b.unwrap();
    assert_eq!(a.status(), 202); assert_eq!(b.status(), 202);
    let a: Value = a.json().await.unwrap(); let b: Value = b.json().await.unwrap();
    assert_ne!(a["delivery_id"], b["delivery_id"]);
    let changed = br#"{\"ref\":\"refs/heads/other\"}"#.to_vec();
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, hook.secret.as_bytes()), &changed);
    let changed_sig = format!("sha256={}", tag.as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>());
    assert_eq!(http.post(&url).header("x-hub-signature-256", changed_sig).header("x-github-event", "push").header("x-github-delivery", "delivery-1").body(changed).send().await.unwrap().status(), 409);
    let hook = library.webhooks().unwrap().remove(0);
    let chat = library.session(hook.session_id.as_deref().unwrap()).unwrap();
    assert_eq!(chat.title, "Webhook · deploys");
    let history: mercury_engine::History = timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(history) = mercury_engine::read_history(&chat.directory)
                && history.turns.len() == 3 && history.turns.last().is_some_and(|turn| matches!(turn.status, mercury_engine::Status::Complete)) { break history; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    assert_eq!(history.turns.len(), 3);
    assert!(history.turns[0].prompt.contains("Read the clock") && history.turns[0].prompt.contains("refs/heads/main"));
    assert!(serde_json::to_string(&history.turns[0]).unwrap().contains("Tool denied."), "unattended webhook tool calls are denied");
    timeout(Duration::from_secs(10), async { loop {
        let hook = library.webhooks().unwrap().remove(0);
        if hook.deliveries.iter().filter(|delivery| delivery.id.is_some()).count() == 3
            && hook.deliveries.iter().filter(|delivery| delivery.id.is_some()).all(|delivery| delivery.status == "ran (complete)") { break; }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }}).await.unwrap();
    gateway.shutdown().await.unwrap();
    // A crash after completion but before the UI projection is repaired on startup.
    library.update_delivery_status("deploys", &hook.secret, "delivery-1", "received").unwrap();
    let gateway = Gateway::start(GatewayConfig::new(root.path(), provider.config())).await.unwrap();
    timeout(Duration::from_secs(10), async { loop {
        let hook = library.webhooks().unwrap().remove(0);
        if hook.deliveries.iter().any(|delivery| delivery.id.as_deref() == Some("delivery-1") && delivery.status == "ran (complete)") { break; }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }}).await.unwrap();
    let response = http.post(format!("{}/webhooks/deploys", gateway.http_url()))
        .header("x-hub-signature-256", &signature).header("x-github-event", "push")
        .header("x-github-delivery", "delivery-1").body(body.clone()).send().await.unwrap();
    assert_eq!(response.status(), 202);
    let retry: Value = response.json().await.unwrap();
    assert_eq!(retry["receipt"]["admission_id"], first["receipt"]["admission_id"]);
    assert_eq!(retry["receipt"]["status"], "terminal");
    let history: mercury_engine::History = serde_json::from_value(saved_json(&chat.directory)).unwrap();
    assert_eq!(history.turns.len(), 3);
    library.record_delivery("deploys", mercury_library::webhooks::Delivery { at: "now".into(), event: "push".into(), status: "test".into(), id: None }, Some("missing-session".into())).unwrap();
    let unavailable = http.post(format!("{}/webhooks/deploys", gateway.http_url()))
        .header("x-hub-signature-256", &signature).header("x-github-event", "push")
        .header("x-github-delivery", "delivery-1").body(body.clone()).send().await.unwrap();
    assert_eq!(unavailable.status(), 409, "a lost receipt store must not create a new admission");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_flight_hint_does_not_claim_a_matching_historical_row() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let project = library.add_project(workspace.path()).unwrap();
    let chat = library.create_session(Some(&project.id), Some("Populated legacy chat")).unwrap();
    library.set_archived(&chat.id, true).unwrap();
    let dir = &chat.directory;
    let file = mercury_engine::Attachment::capture_data_url(dir, "note.txt".into(), "data:text/plain;base64,aGVsbG8=").unwrap();
    let history = json!({"version":1,"turns":[{"prompt":"same text","model":"old-model","attachments":[file],
        "entries":[{"role":"assistant","text":"old answer","calls":[]}],"status":{"state":"complete"}}]});
    mercury_engine::restore_conversation(dir, history.clone()).unwrap();
    std::fs::write(dir.join("gateway.json"),br#"{"model":"old-model"}"#).unwrap();
    let queue = json!({"parked":true,"next_id":10,
        "in_flight":{"entry":{"id":9,"text":"same text","attachments":[file]},"turn_index":0},
        "entries":[{"id":10,"text":"later","attachments":[file]}]});
    let path = dir.join("queued-prompts.json");
    std::fs::write(&path,b"{").unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let params = json!({"session_id":chat.id});
    assert!(client.call("session.resume",params.clone()).await.get("error").is_some());
    let preserved: Value = serde_json::from_value(saved_json(&dir)).unwrap();
    assert_eq!(preserved,history);
    std::fs::write(&path,serde_json::to_vec(&queue).unwrap()).unwrap();
    let first = client.ok("session.resume",params.clone()).await;
    let claims = first["pending"].as_array().unwrap().clone();
    assert_eq!(claims.len(),2);
    assert_eq!(claims[0]["status"],"unknown");
    assert_eq!(claims[0]["legacy_turn_index"],0);
    assert!(claims[0]["turn_index"].is_null());
    assert_eq!(claims[1]["status"],"parked");
    assert_eq!(claims[1]["model"],"old-model");
    let rows = client.ok("session.history",params.clone()).await["messages"].clone();
    assert_ne!(rows[0]["turn_id"],claims[0]["admission_id"]);
    assert_eq!(rows[0]["attachments"],json!([file]));
    drop(client);
    gateway.shutdown().await.unwrap();
    let gateway=provider.gateway(&root).await;
    let mut client=Client::native(&gateway).await;
    let recovered = client.ok("session.resume", params.clone()).await;
    assert!(recovered["authority_epoch"].as_u64().unwrap() > first["authority_epoch"].as_u64().unwrap());
    let mut expected = claims.clone();
    expected[1]["authority_epoch"] = recovered["authority_epoch"].clone();
    assert_eq!(recovered["pending"], json!(expected));
    client.ok("prompt.resolve_unknown",json!({"session_id":chat.id,"admission_id":claims[0]["admission_id"],
        "execution_generation":claims[0]["execution_generation"]})).await;
    assert_eq!(client.ok("session.history",params).await["messages"],rows);
    assert_eq!(file.data(dir).unwrap(),b"hello");
    let retained=library.session(&chat.id).unwrap();
    assert_eq!(retained.project_id.as_deref(),Some(project.id.as_str()));
    assert!(retained.archived);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn crash_checkpoint_holds_follower_until_fenced_resolution_and_preserves_attachments() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let recovery = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client.ok("session.create",json!({"title":"Crash fixture"})).await["session_id"].as_str().unwrap().to_owned();
    let session = json!({"session_id":sid});
    let submit = json!({"session_id":sid,"text":"abandon fixture","submission_id":"head"});
    let head = client.ok("prompt.submit", submit.clone()).await;
    let approval = client.event("approval.request").await;
    client.ok("approval.respond", json!({
        "session_id":sid, "prompt_id":approval["payload"]["prompt_id"],
        "execution_generation":approval["execution_generation"], "choice":"once",
    })).await;
    // Take the crash checkpoint after the tool actually launched but before
    // the provider's final response can commit its parent admission.
    let tool = client.event("tool.complete").await;
    assert_eq!(tool["payload"]["result"]["status"], "running", "{tool}");
    client.event("message.delta").await;
    let attached = client.ok("file.attach", json!({"session_id":sid,"name":"notes.txt","data_url":"data:text/plain;base64,aGVsbG8="})).await;
    let next = json!({"session_id":sid,"submission_id":"follower","text":"Read the note","queued":true,"attachments":[attached["attachment"]]});
    let follower = client.ok("prompt.submit",next.clone()).await;
    assert_eq!(follower["status"],"queued");

    // Copy the actual durable checkpoint while the original owner is still waiting.
    // The second owner sees exactly the pre-crash bytes and a different process lock.
    let source = root.path().join("sessions").join(&sid);
    let copied = recovery.path().join("sessions").join(&sid);
    std::fs::create_dir_all(copied.join("attachments")).unwrap();
    for file in ["mercury.db","mercury.db-wal"] {
        std::fs::copy(root.path().join(file),recovery.path().join(file)).unwrap();
    }
    std::fs::copy(source.join("gateway.json"),copied.join("gateway.json")).unwrap();
    let blob = attached["attachment"]["digest"].as_str().unwrap();
    std::fs::copy(source.join("attachments").join(blob),copied.join("attachments").join(blob)).unwrap();
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();

    let gateway = provider.gateway(&recovery).await;
    let mut client = Client::native(&gateway).await;
    let restored = client.ok("session.resume",session.clone()).await;
    assert_eq!(restored["pending"][0]["status"],"unknown");
    assert_eq!(restored["pending"][1]["status"],"queued");
    let retry = client.ok("prompt.submit", submit).await;
    assert_eq!(retry["admission_id"], head["admission_id"]);
    assert_eq!(retry["status"], "unknown");
    let mut resolve = json!({"session_id":sid,"admission_id":head["admission_id"],"execution_generation":0});
    assert_eq!(client.call("prompt.resolve_unknown",resolve.clone()).await["error"]["data"]["reason"],"stale_generation");
    resolve["execution_generation"] = head["execution_generation"].clone();
    let settled = client.ok("prompt.resolve_unknown",resolve.clone()).await;
    assert_eq!(settled["outcome"],"interrupted");
    client.event("message.complete").await;
    assert_eq!(client.ok("prompt.resolve_unknown",resolve).await,settled);
    let again = client.ok("prompt.submit",next).await;
    assert_eq!(again["status"],"terminal");
    assert_eq!(again["admission_id"],follower["admission_id"]);
    let history = client.ok("session.resume",session).await;
    assert_eq!(history["native_history"]["turns"].as_array().unwrap().len(),2);
    assert_eq!(history["native_history"]["turns"][1]["attachments"][0],attached["attachment"]);
    assert_eq!(history["native_history"]["turns"][0]["status"]["state"],"interrupted");
    assert!(history["pending"].as_array().unwrap().is_empty());
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn parked_and_queued_turns_wait_for_their_admitted_workspace() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let original = TempDir::new().unwrap();
    let other = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let created = client.ok("session.create", json!({"cwd":original.path()})).await;
    let sid = &created["session_id"];
    let session = json!({"session_id":sid});
    let head = client.ok("prompt.submit", json!({"session_id":sid,"text":"slow"})).await;
    client.event("message.delta").await;
    let follower = client.ok("prompt.submit", json!({
        "session_id":sid,"text":"Read the clock","queued":true,"submission_id":"original",
    })).await;
    let parked = json!({"session_id":sid,"admission_id":follower["admission_id"]});
    client.ok("session.interrupt", json!({
        "session_id":sid,"execution_generation":head["execution_generation"],
    })).await;
    assert_eq!(client.event("message.complete").await["payload"]["status"], "interrupted");

    let moved = json!({"session_id":sid,"cwd":other.path()});
    client.ok("session.cwd.set", moved.clone()).await;
    for (method, params) in [("prompt.resume_parked", parked.clone()), ("prompt.resume_queue", session.clone())] {
        let refused = client.call(method, params).await;
        assert_eq!(refused["error"]["data"]["reason"], "stale_workspace", "{refused}");
        assert_eq!(client.ok("prompt.receipt", parked.clone()).await["status"], "parked");
    }
    // A submission in the new workspace must not jump the parked head.
    let later = client.ok("prompt.submit", json!({
        "session_id":sid,"text":"Another question","queued":true,"submission_id":"other",
    })).await;
    assert_eq!(later["status"], "queued");
    client.ok("session.cwd.set", json!({"session_id":sid,"cwd":original.path()})).await;
    client.ok("prompt.resume_parked", parked).await;
    let approval = client.event("approval.request").await;
    assert_eq!(approval["admission_id"], follower["admission_id"]);
    let other_prompt = json!({"session_id":sid,"admission_id":later["admission_id"]});
    let steer = client.call("prompt.steer_queued", other_prompt.clone()).await;
    assert_eq!(steer["error"]["data"]["reason"], "stale_workspace", "{steer}");
    assert_eq!(client.ok("prompt.receipt", other_prompt).await["status"], "queued");
    client.ok("approval.respond", json!({
        "session_id":sid,"prompt_id":approval["payload"]["prompt_id"],
        "execution_generation":approval["execution_generation"],"choice":"deny",
    })).await;
    assert_eq!(client.event("message.complete").await["payload"]["text"], "Tool denied.");

    // The worker and a fresh submission both encounter the same blocked head.
    let blocked = client.event("error").await;
    assert_eq!(blocked["payload"]["admission_id"], later["admission_id"]);
    assert_eq!(blocked["payload"]["reason"], "queued_claim_failed");
    let submit = json!({"session_id":sid,"queued":true,"text":"Do not skip ahead"});
    for (method, params) in [("prompt.submit", submit), ("prompt.resume_queue", session.clone())] {
        let refused = client.call(method, params).await;
        assert_eq!(refused["error"]["data"]["reason"], "stale_workspace", "{refused}");
    }
    let waiting = client.ok("session.resume", session.clone()).await;
    assert_eq!(waiting["running"], false);
    assert_eq!(waiting["execution_generation"], approval["execution_generation"]);
    assert_eq!(waiting["pending"].as_array().unwrap().len(), 1);
    assert_eq!(waiting["pending"][0]["admission_id"], later["admission_id"]);
    assert_eq!(waiting["pending"][0]["status"], "queued");
    let edited = client.ok("prompt.replace_queued", json!({
        "session_id":sid,"admission_id":later["admission_id"],"text":"Updated question"
    })).await;
    assert_eq!(edited["status"], "queued");
    client.ok("session.cwd.set", moved).await;
    client.ok("prompt.resume_queue", session).await;
    assert_eq!(client.event("message.complete").await["admission_id"], later["admission_id"]);
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn queued_submission_retry_keeps_original_identity_after_edits_and_restart() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client
        .ok("session.create", json!({"title":"Queued retry"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session = json!({"session_id":sid});

    let head = client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"queued-retry-head","text":"slow"}),
        )
        .await;
    client.event("message.delta").await;

    let original = json!({
        "session_id":sid,
        "submission_id":"queued-retry-follower",
        "text":"original queued text",
        "queued":true
    });
    let queued = client.ok("prompt.submit", original.clone()).await;
    assert_eq!(queued["status"], "queued");
    let first_edit = client
        .ok(
            "prompt.replace_queued",
            json!({"session_id":sid,"admission_id":queued["admission_id"],"text":"first edited text"}),
        )
        .await;
    assert_eq!(first_edit["admission_id"], queued["admission_id"]);
    assert_eq!(first_edit["sequence"], queued["sequence"]);
    let latest_text = "latest edited text";
    let latest_edit = client
        .ok(
            "prompt.replace_queued",
            json!({"session_id":sid,"admission_id":queued["admission_id"],"text":latest_text}),
        )
        .await;
    assert_eq!(latest_edit["admission_id"], queued["admission_id"]);
    assert_eq!(latest_edit["sequence"], queued["sequence"]);

    let retried = client.ok("prompt.submit", original.clone()).await;
    assert_eq!(retried["admission_id"], queued["admission_id"]);
    assert_eq!(retried["sequence"], queued["sequence"]);
    assert_eq!(retried["status"], "queued");
    let changed = json!({
        "session_id":sid,
        "submission_id":"queued-retry-follower",
        "text":latest_text,
        "queued":true
    });
    assert_eq!(
        client.call("prompt.submit", changed.clone()).await["error"]["data"]["reason"],
        "admission_conflict"
    );

    client
        .ok(
            "prompt.cancel",
            json!({"session_id":sid,"admission_id":head["admission_id"]}),
        )
        .await;
    assert_eq!(
        client.event("message.complete").await["payload"]["status"],
        "interrupted"
    );
    assert_eq!(
        client.event("message.complete").await["payload"]["status"],
        "complete"
    );
    let completed = client.ok("session.resume", session.clone()).await;
    let turns = completed["native_history"]["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "the queued submission commits exactly once");
    assert_eq!(turns[1]["prompt"], latest_text);
    assert!(completed["pending"].as_array().unwrap().is_empty());
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();

    let gateway = provider.gateway(&root).await;
    let mut restarted = Client::native(&gateway).await;
    restarted.ok("session.resume", session).await;
    let after_restart = restarted.ok("prompt.submit", original).await;
    assert_eq!(after_restart["admission_id"], queued["admission_id"]);
    assert_eq!(after_restart["sequence"], queued["sequence"]);
    assert_eq!(after_restart["status"], "terminal");
    assert_eq!(
        restarted.call("prompt.submit", changed).await["error"]["data"]["reason"],
        "admission_conflict"
    );
    let final_state = restarted
        .ok("session.resume", json!({"session_id":sid}))
        .await;
    let turns = final_state["native_history"]["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1]["prompt"], latest_text);
    restarted.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn prompt_steer_queued_transfers_queued_text_into_running_turn() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client
        .ok("session.create", json!({"title":"Steer queued"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session = json!({"session_id":sid});

    let head = client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"steer-head","text":"slow"}),
        )
        .await;
    client.event("message.delta").await;
    let queued = client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"steer-follower","text":"steer me into the running turn","queued":true}),
        )
        .await;
    assert_eq!(queued["status"], "queued");

    // The started admission itself cannot be steered, and unknown ids refuse.
    let started = client
        .call(
            "prompt.steer_queued",
            json!({"session_id":sid,"admission_id":head["admission_id"]}),
        )
        .await;
    assert_eq!(started["error"]["data"]["reason"], "admission_started", "{started}");
    let missing = client
        .call(
            "prompt.steer_queued",
            json!({"session_id":sid,"admission_id":"missing-admission"}),
        )
        .await;
    assert_eq!(missing["error"]["data"]["reason"], "not_found", "{missing}");

    let steered = client
        .ok(
            "prompt.steer_queued",
            json!({"session_id":sid,"admission_id":queued["admission_id"]}),
        )
        .await;
    assert_eq!(steered["admission_id"], queued["admission_id"]);
    assert_eq!(steered["sequence"], queued["sequence"]);
    assert_eq!(steered["status"], "terminal");
    assert_eq!(steered["outcome"], "steered");

    // Bound to the running claim; the started prompt is untouched.
    let head_receipt = client
        .ok(
            "prompt.receipt",
            json!({"session_id":sid,"admission_id":head["admission_id"]}),
        )
        .await;
    assert_eq!(head_receipt["status"], "started");
    assert_eq!(steered["execution_generation"], head_receipt["execution_generation"]);

    // The steered admission left the queue; only the running head is pending.
    let resumed = client.ok("session.resume", session.clone()).await;
    let pending: Vec<&str> = resumed["pending"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["admission_id"].as_str().unwrap())
        .collect();
    assert_eq!(pending, vec![head["admission_id"].as_str().unwrap()]);

    // An exact retry replays the committed transfer.
    let replayed = client
        .ok(
            "prompt.steer_queued",
            json!({"session_id":sid,"admission_id":queued["admission_id"]}),
        )
        .await;
    assert_eq!(replayed, steered);

    client
        .ok(
            "prompt.cancel",
            json!({"session_id":sid,"admission_id":head["admission_id"]}),
        )
        .await;
    assert_eq!(
        client.event("message.complete").await["payload"]["status"],
        "interrupted"
    );
    let finished = client.ok("session.resume", session).await;
    let turns = finished["native_history"]["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1, "the steered admission never runs as its own turn");
    assert_eq!(turns[0]["prompt"], "slow");
    assert!(finished["pending"].as_array().unwrap().is_empty());
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_interrupting_send_runs_before_existing_queued_work_and_alone() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client
        .ok("session.create", json!({"title":"Interrupting send"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session = json!({"session_id":sid});

    let head = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"interrupt-head","text":"slow"}))
        .await;
    client.event("message.delta").await;
    let first = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"interrupt-one","text":"first waiting","queued":true}))
        .await;
    let second = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"interrupt-two","text":"second waiting","queued":true}))
        .await;
    assert_eq!(first["status"], "queued");
    assert_eq!(second["status"], "queued");

    // An interrupting send is a replacement, not one more member of the batch: it cannot be
    // queued and it must name the turn it replaces.
    let both = client
        .call(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"interrupt-both","text":"both",
                "queued":true,"interrupt_admission_id":head["admission_id"]}),
        )
        .await;
    assert_eq!(both["error"]["data"]["reason"], "invalid_params", "{both}");
    let nameless = client
        .call(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"interrupt-nameless","text":"nameless",
                "interrupt_admission_id":""}),
        )
        .await;
    assert_eq!(nameless["error"]["data"]["reason"], "invalid_params", "{nameless}");

    // The replacement carries its own files.
    let attached = client
        .ok("file.attach", json!({"session_id":sid,"name":"layout.txt","data_url":"data:text/plain;base64,aGVsbG8="}))
        .await;
    let correction = json!({"session_id":sid,"submission_id":"interrupt-correction",
        "text":"use this layout","attachments":[attached["attachment"]],
        "interrupt_admission_id":head["admission_id"]});
    // Keep the replacement in flight until the last prompt is admitted. A fast
    // fixture can otherwise finish the entire queue before that socket round trip.
    provider.observation_review.hold_next_reply.store(true, Ordering::Release);
    let admitted = client.ok("prompt.submit", correction.clone()).await;
    assert_eq!(admitted["status"], "queued");
    // A message admitted after the replacement never rides its execution: the replacement
    // runs alone, on the slot the interrupted turn left.
    let later = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"interrupt-later","text":"after the correction","queued":true}))
        .await;
    assert_eq!(later["status"], "queued");
    provider.observation_review.finish.notify_one();
    assert_eq!(
        client.event("message.complete").await["payload"]["status"],
        "interrupted"
    );
    for _ in 0..3 {
        assert_eq!(
            client.event("message.complete").await["payload"]["status"],
            "complete"
        );
    }

    // The replacement ran ahead of both messages that were already waiting; those then kept
    // the order they were admitted in, and the later message ran on its own afterwards.
    let settled = client.ok("session.resume", session.clone()).await;
    let turns = settled["native_history"]["turns"].as_array().unwrap();
    let prompts: Vec<&str> = turns.iter().map(|turn| turn["prompt"].as_str().unwrap()).collect();
    assert_eq!(prompts.len(), 4, "{prompts:?}");
    assert_eq!(prompts[0], "slow");
    assert_eq!(prompts[1], "use this layout");
    assert_eq!(prompts[2], "first waiting\n\nsecond waiting");
    assert_eq!(prompts[3], "after the correction");

    // Retrying the interruption replays its admission: no second turn and no second stop.
    let replayed = client.ok("prompt.submit", correction).await;
    assert_eq!(replayed["admission_id"], admitted["admission_id"]);
    assert_eq!(replayed["status"], "terminal");
    let after = client.ok("session.resume", session).await;
    assert_eq!(after["native_history"]["turns"].as_array().unwrap().len(), 4);
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn replaying_a_queued_submission_as_an_interrupt_is_refused() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client
        .ok("session.create", json!({"title":"Replay delivery"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let head = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"delivery-head","text":"slow"}))
        .await;
    client.event("message.delta").await;
    let queued = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"delivery-queued","text":"behind","queued":true}))
        .await;
    assert_eq!(queued["status"], "queued");

    // The same identity coming back as a replacement is a different delivery, not a replay.
    let refused = client
        .call(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"delivery-queued","text":"behind",
                "interrupt_admission_id":head["admission_id"]}),
        )
        .await;
    assert_eq!(
        refused["error"]["data"]["reason"],
        "admission_conflict",
        "{refused}"
    );

    // While the stored delivery is still honoured on its own identity.
    let replayed = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"delivery-queued","text":"behind","queued":true}))
        .await;
    assert_eq!(replayed["admission_id"], queued["admission_id"]);
    assert_eq!(replayed["status"], "queued");
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_interrupting_send_waits_behind_prompts_the_user_parked() {
    let provider = Provider::start_observing_requests().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client
        .ok("session.create", json!({"title":"Parked interrupt"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let head = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"parked-head","text":"slow"}))
        .await;
    client.event("message.delta").await;
    let waiting = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"parked-waiting","text":"waiting","queued":true}))
        .await;
    assert_eq!(waiting["status"], "queued");
    // Stopping the turn parks what was waiting; a new send does not jump over it.
    client
        .ok(
            "session.interrupt",
            json!({"session_id":sid,"execution_generation":head["execution_generation"]}),
        )
        .await;
    assert_eq!(
        client.event("message.complete").await["payload"]["status"],
        "interrupted"
    );
    let replacement = client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"parked-replacement","text":"replace that",
                "interrupt_admission_id":head["admission_id"]}),
        )
        .await;
    assert_eq!(replacement["status"], "queued");
    let settled = client.ok("session.resume", json!({"session_id":sid})).await;
    let pending: Vec<(&str, &str)> = settled["pending"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["admission_id"].as_str().unwrap(), row["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        pending,
        vec![
            (waiting["admission_id"].as_str().unwrap(), "parked"),
            (replacement["admission_id"].as_str().unwrap(), "queued")
        ]
    );

    // Resuming the queue restores admission order: the prompt that was parked runs first and
    // completes on its own, before the replacement that was admitted while it was parked.
    client.ok("prompt.resume_queue", json!({"session_id":sid})).await;
    let first_done = client.event_with_timeout("message.complete", 20).await;
    assert_eq!(first_done["payload"]["status"], "complete", "{first_done}");
    let second_done = client.event_with_timeout("message.complete", 20).await;
    assert_eq!(second_done["payload"]["status"], "complete", "{second_done}");
    let prompts: Vec<String> = {
        let requests = provider.observed_requests.as_ref().unwrap().lock().unwrap();
        requests
            .iter()
            .filter_map(|request| {
                request["messages"]
                    .as_array()?
                    .iter()
                    .filter(|message| message["role"] == "user")
                    .filter_map(|message| message["content"].as_str())
                    .last()
                    .map(str::to_owned)
            })
            .collect()
    };
    assert_eq!(prompts.len(), 3, "each prompt is its own turn: {prompts:?}");
    assert!(prompts[1].contains("waiting"), "the parked prompt runs first: {prompts:?}");
    assert!(prompts[2].contains("replace that"), "the replacement runs after it: {prompts:?}");
    let requests_before = provider.observed_requests.as_ref().unwrap().lock().unwrap().len();

    // Resuming the queue took the replacement's claimed slot, not its identity: replaying that
    // submission with the interrupt it named returns the stored receipt instead of a conflict,
    // and starts nothing new.
    let replayed = client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"parked-replacement","text":"replace that",
                "interrupt_admission_id":head["admission_id"]}),
        )
        .await;
    assert_eq!(replayed["admission_id"], replacement["admission_id"], "{replayed}");
    assert_eq!(replayed["status"], "terminal", "{replayed}");
    assert_eq!(
        provider.observed_requests.as_ref().unwrap().lock().unwrap().len(),
        requests_before,
        "the replay starts no new turn"
    );
    let settled = client.ok("session.resume", json!({"session_id":sid})).await;
    assert!(settled["pending"].as_array().unwrap().is_empty(), "nothing is left pending: {settled}");
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_replayed_interruption_never_stops_the_replacement_it_named() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client
        .ok("session.create", json!({"title":"Replayed interrupt"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session = json!({"session_id":sid});

    let first = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"replay-first","text":"slow"}))
        .await;
    client.event("message.delta").await;
    let replacement = client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"replay-second","text":"slow",
                "interrupt_admission_id":first["admission_id"]}),
        )
        .await;
    assert_eq!(replacement["status"], "queued");
    assert_eq!(
        client.event("message.complete").await["payload"]["status"],
        "interrupted"
    );

    // The replacement owns the session now.
    client.event("message.delta").await;
    let running = client
        .ok("prompt.receipt", json!({"session_id":sid,"admission_id":replacement["admission_id"]}))
        .await;
    assert_eq!(running["status"], "started");

    // A lost acknowledgement retried with the now-current admission as the target: the replay
    // answers with the receipt it already knew and stops nothing.
    let replay = client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"replay-second","text":"slow",
                "interrupt_admission_id":replacement["admission_id"]}),
        )
        .await;
    assert_eq!(replay["admission_id"], replacement["admission_id"]);
    assert_eq!(replay["status"], "started");
    let still = client
        .ok("prompt.receipt", json!({"session_id":sid,"admission_id":replacement["admission_id"]}))
        .await;
    assert_eq!(still["status"], "started", "the replay interrupted its own replacement");
    assert_eq!(still["execution_generation"], running["execution_generation"]);
    let pending = client.ok("session.resume", session).await;
    assert_eq!(pending["pending"].as_array().unwrap().len(), 1, "no second replacement was admitted");

    client
        .ok("prompt.cancel", json!({"session_id":sid,"admission_id":replacement["admission_id"]}))
        .await;
    assert_eq!(
        client.event("message.complete").await["payload"]["status"],
        "interrupted"
    );
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_attachment_only_interrupt_still_replaces_the_running_turn() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client
        .ok("session.create", json!({"title":"Attachment interrupt"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session = json!({"session_id":sid});

    let head = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"layout-head","text":"slow"}))
        .await;
    client.event("message.delta").await;
    let attached = client
        .ok("file.attach", json!({"session_id":sid,"name":"layout.txt","data_url":"data:text/plain;base64,aGVsbG8="}))
        .await;
    let correction = client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"layout-only","text":"",
                "attachments":[attached["attachment"]],"interrupt_admission_id":head["admission_id"]}),
        )
        .await;
    assert_eq!(correction["status"], "queued");
    assert_eq!(
        client.event("message.complete").await["payload"]["status"],
        "interrupted"
    );

    // Its own turn kept the captionless attachment; the text is the one the file line carries.
    assert_eq!(
        client.event("message.complete").await["payload"]["status"],
        "complete"
    );
    let settled = client.ok("session.resume", session).await;
    let turns = settled["native_history"]["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{turns:?}");
    assert_eq!(turns[0]["prompt"], "slow");
    assert_eq!(turns[1]["attachments"].as_array().unwrap().len(), 1);
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_interrupting_send_leaves_a_turn_it_does_not_name_running() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client
        .ok("session.create", json!({"title":"Stale interrupt"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session = json!({"session_id":sid});

    let head = client
        .ok("prompt.submit", json!({"session_id":sid,"submission_id":"stale-head","text":"slow"}))
        .await;
    client.event("message.delta").await;
    // A replacement that names another turn is admitted for the next slot but stops nothing:
    // the turn it does not own keeps running.
    let queued = client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"stale-correction","text":"later",
                "interrupt_admission_id":"another-turn"}),
        )
        .await;
    assert_eq!(queued["status"], "queued");
    let running = client
        .ok("prompt.receipt", json!({"session_id":sid,"admission_id":head["admission_id"]}))
        .await;
    assert_eq!(running["status"], "started");

    client
        .ok("prompt.cancel", json!({"session_id":sid,"admission_id":head["admission_id"]}))
        .await;
    assert_eq!(
        client.event("message.complete").await["payload"]["status"],
        "interrupted"
    );
    assert_eq!(
        client.event("message.complete").await["payload"]["status"],
        "complete"
    );
    let settled = client.ok("session.resume", session).await;
    let prompts: Vec<&str> = settled["native_history"]["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|turn| turn["prompt"].as_str().unwrap())
        .collect();
    assert_eq!(prompts, vec!["slow", "later"]);
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn rollback_session_diff_diffs_earliest_checkpoint_without_mutating() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let workspace = workspace_root.path().join("ws");
    let empty_workspace = workspace_root.path().join("empty");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&empty_workspace).unwrap();
    let mut changes = serde_json::Map::new();
    changes.insert("checkpoints_enabled".into(), json!(true));
    mercury_engine::settings::ProfileSettings::update(root.path(), &changes).unwrap();

    std::fs::write(workspace.join("edit.txt"), "original\n").unwrap();
    let store = mercury_engine::checkpoint::Store::open(root.path(), 20).unwrap();
    let token = store
        .capture(&workspace, std::path::Path::new("edit.txt"), Some("original\n"), Some("changed\nsecond line\n"))
        .unwrap();
    std::fs::write(workspace.join("edit.txt"), "changed\nsecond line\n").unwrap();
    store.commit(&token).unwrap();

    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let empty_sid = client
        .ok("session.create", json!({"title":"Diff empty","cwd":empty_workspace}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sid = client
        .ok("session.create", json!({"title":"Session diff","cwd":workspace}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let empty = client
        .ok("rollback.session_diff", json!({"session_id":empty_sid}))
        .await;
    assert_eq!(empty["enabled"], true, "{empty}");
    assert_eq!(empty["success"], true);
    assert_eq!(empty["empty"], true);
    assert_eq!(empty["diff"], "");
    assert_eq!(empty["diff_lines"], 0);
    assert!(empty["error"].is_null());

    let diff = client
        .ok("rollback.session_diff", json!({"session_id":sid}))
        .await;
    assert_eq!(diff["enabled"], true, "{diff}");
    assert_eq!(diff["success"], true);
    assert_eq!(diff["empty"], false);
    assert!(diff["diff"].as_str().unwrap().contains("-original"), "{diff}");
    assert!(diff["diff"].as_str().unwrap().contains("+changed"), "{diff}");
    assert!(diff["diff"].as_str().unwrap().contains("+second line"), "{diff}");
    assert!(diff["stat"].as_str().unwrap().contains("edit.txt"), "{diff}");
    assert_eq!(
        diff["diff_lines"].as_u64().unwrap() as usize,
        diff["diff"].as_str().unwrap().split('\n').count()
    );

    // Pure read: the tree and the checkpoint inventory are unchanged.
    assert_eq!(std::fs::read_to_string(workspace.join("edit.txt")).unwrap(), "changed\nsecond line\n");
    let again = client
        .ok("rollback.session_diff", json!({"session_id":sid}))
        .await;
    assert_eq!(again, diff);
    let listed = client.ok("rollback.list", json!({"session_id":sid})).await;
    assert_eq!(listed["checkpoints"].as_array().unwrap().len(), 1);

    let unknown = client
        .call("rollback.session_diff", json!({"session_id":"session-diff-missing"}))
        .await;
    assert_eq!(unknown["error"]["data"]["reason"], "not_found", "{unknown}");
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn rollback_session_diff_never_follows_symlinks_out_of_the_workspace() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let workspace_root = TempDir::new().unwrap();
    let outside_root = TempDir::new().unwrap();
    let workspace = workspace_root.path().join("ws");
    let ws_parent = workspace_root.path().join("ws-parent");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&ws_parent).unwrap();
    std::fs::create_dir(ws_parent.join("sub")).unwrap();
    let mut changes = serde_json::Map::new();
    changes.insert("checkpoints_enabled".into(), json!(true));
    mercury_engine::settings::ProfileSettings::update(root.path(), &changes).unwrap();

    // Two checkpointed files: one plain, one under a subdirectory.
    std::fs::write(workspace.join("edit.txt"), "original\n").unwrap();
    std::fs::write(ws_parent.join("sub").join("edit.txt"), "original\n").unwrap();
    let store = mercury_engine::checkpoint::Store::open(root.path(), 20).unwrap();
    let token = store
        .capture(&workspace, std::path::Path::new("edit.txt"), Some("original\n"), Some("changed\n"))
        .unwrap();
    std::fs::write(workspace.join("edit.txt"), "changed\n").unwrap();
    store.commit(&token).unwrap();
    let token = store
        .capture(&ws_parent, std::path::Path::new("sub/edit.txt"), Some("original\n"), Some("changed\n"))
        .unwrap();
    std::fs::write(ws_parent.join("sub").join("edit.txt"), "changed\n").unwrap();
    store.commit(&token).unwrap();

    // Replace the checkpointed file with a symlink to a secret outside
    // the workspace, and the checkpointed file's parent directory with a
    // symlink to a directory outside the second workspace.
    let secret = outside_root.path().join("secret.txt");
    std::fs::write(&secret, "outside-secret-file\n").unwrap();
    std::fs::remove_file(workspace.join("edit.txt")).unwrap();
    std::os::unix::fs::symlink(&secret, workspace.join("edit.txt")).unwrap();
    let outside_dir = outside_root.path().join("dir");
    std::fs::create_dir(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("edit.txt"), "outside-secret-dir\n").unwrap();
    std::fs::remove_dir_all(ws_parent.join("sub")).unwrap();
    std::os::unix::fs::symlink(&outside_dir, ws_parent.join("sub")).unwrap();

    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    for (title, cwd) in [("Diff link file", &workspace), ("Diff link parent", &ws_parent)] {
        let sid = client
            .ok("session.create", json!({"title":title,"cwd":cwd}))
            .await["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let refused = client
            .call("rollback.session_diff", json!({"session_id":sid}))
            .await;
        let rendered = refused.to_string();
        assert!(!rendered.contains("outside-secret"), "{title}: {refused}");
        assert!(refused["error"].is_object(), "{title}: expected a refusal, got {refused}");
        assert_eq!(refused["error"]["data"]["reason"], "checkpoint_unavailable", "{title}: {refused}");
    }
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn restricted_publication_is_refused_for_interactive_scheduled_and_delegated_turns() {
    use mercury_engine::{cron::{Draft, RunStatus, Store}, settings::ProfileSettings};
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let terminal = |enabled: bool| {
        ProfileSettings::update(root.path(), json!({"terminal_tools":enabled}).as_object().unwrap()).unwrap();
    };
    let assert_refusal = |text: &str| {
        assert!(!text.contains("publication-canary") && !text.contains("published.txt"), "{text}");
        let refusal: Value = serde_json::from_str(text).unwrap();
        assert_eq!(refusal["error"], "Tool is unavailable for this turn", "{text}");
    };
    let store = Store::open_view(root.path()).unwrap();
    let job = store.create(Draft {
        name: "Restricted publication".into(), prompt: "Publish the fixture artifact".into(),
        schedule: "in 1m".into(), catch_up: Some(true), ..Draft::default()
    }, chrono::Utc::now() - chrono::Duration::minutes(2)).unwrap();
    terminal(false);
    let gateway = provider.gateway(&root).await;
    // Even a provider that fabricates a disabled tool call gets the same
    // non-sensitive refusal, delivered to the scheduled job's own output.
    let scheduled = timeout(Duration::from_secs(10), async {
        loop {
            if let Some(run) = store.runs(&job.id).unwrap().into_iter().find(|run| run.status == RunStatus::Completed) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }).await.unwrap();
    assert_refusal(&scheduled.output);

    let mut client = Client::native(&gateway).await;
    for text in ["Publish the fixture artifact", "Delegate the publication"] {
        terminal(true);
        let chat = client.ok("session.create", json!({"cwd":workspace.path(),"title":text})).await;
        let sid = &chat["session_id"];
        client.ok("prompt.submit", json!({"session_id":sid, "submission_id":"publish", "text":text})).await;
        let request = client.event("approval.request").await;
        assert_eq!(request["payload"]["tool_name"], "terminal");
        // A pending once-only confirmation cannot override a later revocation.
        terminal(false);
        client.ok("approval.respond", json!({
            "session_id":sid, "prompt_id":request["payload"]["prompt_id"],
            "execution_generation":request["execution_generation"], "choice":"once",
        })).await;
        let completed = client.event("message.complete").await;
        assert_eq!(completed["payload"]["status"], "complete", "{completed}");
        assert_refusal(completed["payload"]["text"].as_str().unwrap());
        assert!(!workspace.path().join("published.txt").exists());
    }
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn due_routine_runs_and_publishes_with_no_desktop() {
    use mercury_engine::cron::{Draft, RunStatus, Store};
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let store = Store::open_view(root.path()).unwrap();
    let now = chrono::Utc::now();
    let job = store.create(Draft { name: "Headless".into(), prompt: "Read the clock".into(), schedule: "in 1m".into(), catch_up: Some(true), ..Draft::default() }, now - chrono::Duration::minutes(2)).unwrap();
    let gateway = provider.gateway(&root).await;
    let run = timeout(Duration::from_secs(20), async {
        loop {
            if let Some(run) = store.runs(&job.id).unwrap().into_iter().find(|r| r.status == RunStatus::Completed) { break run; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    assert!(run.gateway_session.is_some());
    let index: Value = serde_json::from_slice(&std::fs::read(root.path().join("routine-chats.json")).unwrap()).unwrap();
    let chat_id = index[&job.id].as_str().unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let chat = library.session(chat_id).unwrap();
    let history: mercury_engine::History = serde_json::from_value(saved_json(&chat.directory)).unwrap();
    assert_eq!(history.turns.len(), 1);
    assert_eq!(history.turns[0].prompt, "Read the clock");
    assert!(run.output.contains("Tool denied."), "scheduled approval requests are denied unattended");
    gateway.shutdown().await.unwrap();
    let gateway = provider.gateway(&root).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let history: mercury_engine::History = serde_json::from_value(saved_json(&chat.directory)).unwrap();
    assert_eq!(history.turns.len(), 1);
    assert_eq!(store.runs(&job.id).unwrap().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pausing_a_routine_keeps_its_pending_approval_and_retry_identity() {
    use mercury_engine::cron::{Draft, Store};
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let store = Store::open_view(root.path()).unwrap();
    let job = store.create(Draft {
        name: "Pause pending".into(), prompt: "Read the clock".into(),
        schedule: "in 1h".into(), ..Draft::default()
    }, chrono::Utc::now()).unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let request = json!({"job_id":job.id,"request_id":"before-pause"});
    let run = client.ok("cron.trigger", request.clone()).await;
    let session = json!({"session_id":run["session_id"]});
    let snapshot = client.ok("session.resume", session.clone()).await;
    let approval = if snapshot["prompts"].as_array().unwrap().is_empty() {
        client.event("approval.request").await["payload"].clone()
    } else {
        snapshot["prompts"][0].clone()
    };
    store.pause(&job.id, chrono::Utc::now()).unwrap();
    let retry = client.ok("cron.trigger", request).await;
    assert_eq!(retry["run_id"], run["run_id"]);
    assert_eq!(store.runs(&job.id).unwrap().len(), 1);
    let pending = client.ok("approval.pending", session).await;
    assert_eq!(pending["approvals"], json!([approval]));
    client.ok("approval.respond", json!({
        "session_id":run["session_id"],"prompt_id":approval["prompt_id"],
        "execution_generation":approval["execution_generation"],"choice":"deny"
    })).await;
    assert_eq!(client.event("message.complete").await["payload"]["text"], "Tool denied.");
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn manual_routine_retry_reuses_run_and_accepts_approval() {
    use mercury_engine::cron::{DeliveryStatus, Draft, RunStatus, Store};
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let store = Store::open_view(root.path()).unwrap();
    let route = format!("route-{}", "a".repeat(64));
    let job = store.create(Draft {
        name: "Manual".into(),
        prompt: "Read the clock".into(),
        deliver: format!("channel:{route}"),
        paused: true,
        ..Draft::default()
    }, chrono::Utc::now()).unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let request = json!({"job_id":job.id,"request_id":"trigger-once"});
    let first = client.ok("cron.trigger", request.clone()).await;
    let again = client.ok("cron.trigger", request.clone()).await;
    assert_eq!(first["run_id"], again["run_id"]);
    assert_eq!(first["session_id"], again["session_id"]);
    let sid = first["session_id"].as_str().unwrap();
    let snapshot = client.ok("session.resume", json!({"session_id":sid})).await;
    let approval = if snapshot["prompts"].as_array().unwrap().is_empty() { client.event("approval.request").await["payload"].clone() } else { snapshot["prompts"][0].clone() };
    let prompt = approval["prompt_id"].as_str().unwrap();
    let generation = if snapshot["execution_generation"].as_u64().unwrap_or(0) > 0 { snapshot["execution_generation"].as_u64().unwrap() } else { 1 };
    client.ok("approval.respond", json!({"session_id":sid,"prompt_id":prompt,"execution_generation":generation,"choice":"once"})).await;
    timeout(Duration::from_secs(20), async { loop {
        if store.runs(&job.id).unwrap().iter().any(|run| {
            run.status == RunStatus::Completed
                && run.delivery.as_ref().is_some_and(|delivery| delivery.status == DeliveryStatus::MissingRoute)
        }) { break; }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }}).await.unwrap();
    assert_eq!(store.runs(&job.id).unwrap().len(), 1);
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let retried = client.ok("cron.trigger", request).await;
    assert_eq!(retried["run_id"], first["run_id"]);
    assert_eq!(retried["status"], "completed");
    assert_eq!(retried["delivery"]["status"], "missing_route");
    assert_eq!(retried["delivery"]["route"], route);
    assert_eq!(store.runs(&job.id).unwrap().len(), 1);
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn group_round_runs_each_profile_without_desktop_and_deduplicates_retry() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let ada = library.create_bot("Ada", "", "Be terse.", "").unwrap();
    let grace = library.create_bot("Grace", "", "Be kind.", "").unwrap();
    let group = library.create_group("Review", &[ada.name, grace.name]).unwrap();
    let chat = library.group_chat(&group.id).unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    client.ok("session.resume", json!({"session_id":chat.id})).await;
    let request = json!({"session_id":chat.id,"submission_id":"round-once","text":"Review this plan"});
    let receipt = client.ok("prompt.submit", request.clone()).await;
    client.socket.close(None).await.unwrap();
    let history: mercury_engine::History = timeout(Duration::from_secs(20), async { loop {
        if let Ok(history) = mercury_engine::read_history(&chat.directory)
            && history.turns.len() == 2 && history.turns.last().is_some_and(|turn| matches!(turn.status, mercury_engine::Status::Complete)) { break history; }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }}).await.unwrap();
    let replies: Vec<_> = history.turns.iter().map(|turn| turn.entries.iter().find_map(|entry| if let mercury_engine::Entry::Assistant { text, .. } = entry { Some(text.as_str()) } else { None }).unwrap()).collect();
    assert_eq!(replies, ["Ada here", "Grace saw Ada"]);
    gateway.shutdown().await.unwrap();
    // Reconstruct the durable checkpoint after Ada committed and before Grace
    // was claimed, then restart with every Desktop client closed.
    let path = chat.directory.clone();
    let mut checkpoint: Value = saved_json(&path);
    checkpoint["turns"].as_array_mut().unwrap().pop();
    let child = checkpoint["authority"]["receipts"].as_array_mut().unwrap().iter_mut()
        .find(|receipt| receipt["group"]["first"] == false).unwrap();
    let child_id = child["id"].clone();
    child["status"] = json!("queued"); child["generation"] = json!(0);
    child["outcome"] = Value::Null; child["result"] = Value::Null; child["turn_index"] = Value::Null;
    mercury_engine::restore_conversation(&path, checkpoint).unwrap();
    let gateway = provider.gateway(&root).await;
    timeout(Duration::from_secs(20), async { loop {
        let record: Value = saved_json(&path);
        if record["turns"].as_array().unwrap().len() == 2 && record["authority"]["receipts"].as_array().unwrap().iter()
            .any(|receipt| receipt["id"] == child_id && receipt["status"] == "terminal") { break; }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }}).await.unwrap();
    let mut client = Client::native(&gateway).await;
    client.ok("session.resume", json!({"session_id":chat.id})).await;
    let retry = client.ok("prompt.submit", request).await;
    assert_eq!(receipt["admission_id"], retry["admission_id"]);
    let saved: mercury_engine::History = serde_json::from_value(saved_json(&chat.directory)).unwrap();
    assert_eq!(saved.turns.len(), 2);
    let failed = client.ok("prompt.submit", json!({"session_id":chat.id,"submission_id":"fail-once","text":"fail-group"})).await;
    timeout(Duration::from_secs(20), async { loop {
        let record: Value = saved_json(&path);
        let round: Vec<_> = record["authority"]["receipts"].as_array().unwrap().iter()
            .filter(|row| row["group"]["round"] == failed["admission_id"]).collect();
        if round.len() == 2 && round.iter().all(|row| row["status"] == "terminal") {
            assert_eq!(round[1]["outcome"], "cancelled"); break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }}).await.unwrap();
    let active = client.ok("prompt.submit", json!({"session_id":chat.id,"submission_id":"hold","text":"hold-group"})).await;
    let queued = client.ok("prompt.submit", json!({"session_id":chat.id,"submission_id":"queued-round","text":"next","queued":true})).await;
    client.ok("prompt.cancel", json!({"session_id":chat.id,"admission_id":queued["admission_id"]})).await;
    let record: Value = saved_json(&path);
    let round: Vec<_> = record["authority"]["receipts"].as_array().unwrap().iter()
        .filter(|row| row["group"]["round"] == queued["admission_id"]).collect();
    assert_eq!(round.len(), 2);
    assert!(round.iter().all(|row| row["status"] == "terminal" && row["outcome"] == "cancelled"));
    client.ok("prompt.cancel", json!({"session_id":chat.id,"admission_id":active["admission_id"]})).await;
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn group_round_boundary_replays_and_recovers_by_root_receipt() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let ada = library.create_bot("Ada", "", "Be terse.", "").unwrap();
    let grace = library.create_bot("Grace", "", "Be kind.", "").unwrap();
    let group = library.create_group("Review", &[ada.name, grace.name]).unwrap();
    let chat = library.group_chat(&group.id).unwrap();
    let gateway = provider.gateway(&root).await;
    let mut viewer = Client::native(&gateway).await;
    let before = viewer.ok("session.resume", json!({"session_id":chat.id})).await;
    let submitted = viewer.ok("prompt.submit", json!({
        "session_id":chat.id,"submission_id":"review","text":"Review this plan",
    })).await;
    let first = viewer.event("message.complete").await;
    let second = viewer.event("message.complete").await;
    let settled = viewer.event("group.round.settled").await;
    assert_eq!(first["admission_id"], submitted["admission_id"]);
    assert_ne!(second["admission_id"], submitted["admission_id"]);
    assert_eq!(first["payload"]["text"], "Ada here");
    assert_eq!(second["payload"]["text"], "Grace saw Ada");
    assert_eq!(settled["seq"].as_u64(), second["seq"].as_u64().map(|seq| seq + 1));
    assert_eq!(settled["payload"]["group_round_id"], submitted["admission_id"]);
    assert_eq!(settled["payload"]["status"], "complete");

    let output = timeout(Duration::from_secs(20), tokio::process::Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
        .args(["chat", "--url", &gateway.http_url(), "--session", &chat.id, "fail-final-member"])
        .env("MERCURY_DASHBOARD_SESSION_TOKEN", gateway.token())
        .env("NO_PROXY", "127.0.0.1").env("no_proxy", "127.0.0.1")
        .kill_on_drop(true).output()).await.unwrap().unwrap();
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert!(error["error"]["message"].as_str().unwrap().contains("group fixture failed"));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let records: Vec<Value> = stdout.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let failed = records.iter().find(|record| record["type"] == "prompt.accepted").unwrap();
    let first_failed_round = viewer.event("message.complete").await;
    let failed_member = viewer.event("message.complete").await;
    let failed_round = viewer.event("group.round.settled").await;
    assert_eq!(first_failed_round["payload"]["text"], "Ada here");
    assert_eq!(failed_member["payload"]["status"], "error");
    assert_ne!(failed_member["admission_id"], failed["admission_id"]);
    assert_eq!(failed_round["payload"]["group_round_id"], failed["admission_id"]);
    assert_eq!(failed_round["payload"]["status"], "error");
    assert_eq!(failed_round["payload"]["error"], failed_member["payload"]["error"]);
    // The stock client annotates events with its process replayEpoch; all raw owner fields must match.
    let printed = records.last().expect("CLI final event");
    for (field, value) in failed_round.as_object().unwrap() {
        assert_eq!(printed.get(field), Some(value), "final owner field {field}");
    }

    let mut replay = Client::native(&gateway).await;
    let snapshot = replay.ok("session.resume", json!({
        "session_id":chat.id,"last_sequence":before["last_sequence"],"replay_epoch":before["replay_epoch"],
    })).await;
    assert_eq!(snapshot["replay_from_sequence"], before["last_sequence"]);
    for expected in [&first, &second, &settled, &first_failed_round, &failed_member, &failed_round] {
        let mut event = replay.event(expected["type"].as_str().unwrap()).await;
        assert_eq!(event.as_object_mut().unwrap().remove("replayed"), Some(json!(true)));
        assert_eq!(&event, expected);
    }
    viewer.socket.close(None).await.unwrap();
    replay.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();

    let gateway = provider.gateway(&root).await;
    let mut viewer = Client::native(&gateway).await;
    for expected in [&settled, &failed_round] {
        let snapshot = viewer.ok("session.resume", json!({
            "session_id":chat.id,"last_sequence":before["last_sequence"],"replay_epoch":before["replay_epoch"],
            "group_round_id":expected["payload"]["group_round_id"],
        })).await;
        assert_eq!(snapshot["snapshot_required"], true);
        assert_ne!(snapshot["replay_epoch"], before["replay_epoch"]);
        assert_eq!(snapshot["latest_receipt"]["admission_id"], failed_member["admission_id"]);
        assert_eq!(snapshot["group_round"], expected["payload"]);
    }
    viewer.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupted_group_and_cancelled_parked_round_replay_committed_outcomes() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let ada = library.create_bot("Ada", "", "Be terse.", "").unwrap();
    let grace = library.create_bot("Grace", "", "Be kind.", "").unwrap();
    let lin = library.create_bot("Lin", "", "Be direct.", "").unwrap();
    let group = library.create_group("Review", &[ada.name, grace.name, lin.name]).unwrap();
    let chat = library.group_chat(&group.id).unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let before = client.ok("session.resume", json!({"session_id":chat.id})).await;
    let submitted = client.ok("prompt.submit", json!({
        "session_id":chat.id,"submission_id":"hold","text":"hold-group",
    })).await;
    let round = &submitted["admission_id"];
    let delta = client.event("message.delta").await;
    assert_eq!(&delta["admission_id"], round);
    assert_eq!(delta["payload"]["text"], "Waiting");
    let queued = client.ok("prompt.submit", json!({
        "session_id":chat.id,"submission_id":"waiting","text":"Another review","queued":true,
    })).await;
    let queued_round = &queued["group_round_id"];
    assert_eq!(queued["status"], "queued");
    let interrupt = json!({
        "session_id":chat.id,"execution_generation":delta["execution_generation"],
    });
    client.ok("session.interrupt", interrupt.clone()).await;
    let complete = client.event("message.complete").await;
    assert_eq!(&complete["admission_id"], round);
    assert_eq!(complete["payload"]["status"], "interrupted");
    let settled = client.event("group.round.settled").await;
    assert_eq!(&settled["payload"]["group_round_id"], round);
    assert_eq!(settled["payload"]["status"], "interrupted");
    let parked = timeout(Duration::from_secs(5), async {
        loop {
            let info = client.event("session.info").await;
            if info["payload"]["pending"].as_array().unwrap().iter().any(|receipt| {
                &receipt["admission_id"] == queued_round && receipt["status"] == "parked"
            }) {
                break info;
            }
        }
    }).await.unwrap();
    assert!(parked["seq"].as_u64() > settled["seq"].as_u64());
    let queued_snapshot = client.ok("session.resume", json!({
        "session_id":chat.id,"group_round_id":queued_round,
    })).await;
    assert_eq!(&queued_snapshot["group_round"]["group_round_id"], queued_round);
    assert_eq!(queued_snapshot["group_round"]["status"], "parked");

    let stopped = client.ok("session.resume", json!({
        "session_id":chat.id,"group_round_id":round,
    })).await;
    assert_eq!(stopped["group_round"], settled["payload"]);
    let siblings: Vec<_> = stopped["pending"].as_array().unwrap().iter()
        .filter(|receipt| &receipt["group_round_id"] == round).collect();
    assert_eq!(siblings.len(), 2);
    for sibling in siblings {
        assert_eq!(&sibling["group_round_id"], round);
        assert_eq!(sibling["status"], "parked");
        let request = json!({"session_id":chat.id,"admission_id":sibling["admission_id"]});
        let cancelled = client.ok("prompt.cancel", request.clone()).await;
        assert_eq!(cancelled["status"], "terminal");
        assert_eq!(cancelled["outcome"], "cancelled");
        assert_eq!(client.ok("prompt.cancel", request).await, cancelled);
    }
    let cancel_parked = json!({"session_id":chat.id,"admission_id":queued_round});
    let cancelled = client.ok("prompt.cancel", cancel_parked.clone()).await;
    assert_eq!(cancelled["outcome"], "cancelled");
    let cancelled_round = client.event("group.round.settled").await;
    assert_eq!(&cancelled_round["payload"]["group_round_id"], queued_round);
    assert_eq!(cancelled_round["payload"]["status"], cancelled["outcome"]);
    assert_eq!(client.ok("prompt.cancel", cancel_parked).await, cancelled);
    let after_cancel = client.ok("session.resume", json!({
        "session_id":chat.id,"group_round_id":queued_round,
    })).await;
    assert_eq!(after_cancel["group_round"], cancelled_round["payload"]);
    client.ok("session.interrupt", interrupt).await;
    client.socket.close(None).await.unwrap();

    let mut replay = Client::native(&gateway).await;
    let tail = replay.ok("session.events.since", json!({
        "session_id":chat.id,"last_sequence":before["last_sequence"],"replay_epoch":before["replay_epoch"],
    })).await;
    assert_eq!(tail["snapshot_required"], false);
    let events = tail["events"].as_array().unwrap();
    assert!(events.contains(&parked), "queue parking was not replayed");
    let boundaries: Vec<_> = events.iter().filter(|event| event["type"] == "group.round.settled").collect();
    assert_eq!(boundaries, [&settled, &cancelled_round]);
    replay.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn transient_group_child_claim_failure_retries_to_one_committed_settlement() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let ada = library.create_bot("Ada", "", "", "").unwrap();
    let grace = library.create_bot("Grace", "", "", "").unwrap();
    let group = library.create_group("Review", &[ada.name, grace.name]).unwrap();
    let chat = library.group_chat(&group.id).unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let before = client.ok("session.resume", json!({"session_id":chat.id})).await;
    let submitted = client.ok("prompt.submit", json!({
        "session_id":chat.id,"submission_id":"first","text":"group-job",
    })).await;
    let round = &submitted["admission_id"];
    let approval = client.event("approval.request").await;
    let unrelated = client.ok("prompt.submit", json!({
        "session_id":chat.id,"submission_id":"second","text":"Another review","queued":true,
    })).await;
    assert_eq!(unrelated["status"], "queued");
    // Reject the next member's claim without rejecting Ada's committed reply.
    let db = rusqlite::Connection::open(root.path().join("mercury.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_queued_group_claim BEFORE UPDATE OF body ON receipts
         WHEN json_extract(OLD.body, '$.status') = 'queued'
           AND json_extract(NEW.body, '$.status') = 'started'
           AND json_extract(NEW.body, '$.group.first') = 0
         BEGIN SELECT RAISE(ABORT, 'fixture rejected queued claim'); END;",
    ).unwrap();
    // A real operator is already attached when the claim fails. Do not wake
    // the queue until the CLI has exited with an actionable error.
    use tokio::io::{AsyncBufReadExt, BufReader};
    let chat_resume = || {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
        command.args(["chat", "--url", &gateway.http_url(), "--session", &chat.id, "--resume"])
            .env("MERCURY_DASHBOARD_SESSION_TOKEN", gateway.token())
            .env("NO_PROXY", "127.0.0.1").env("no_proxy", "127.0.0.1")
            .kill_on_drop(true);
        command
    };
    let check_blocked_exit = |exit: &std::process::Output| {
        assert!(!exit.status.success());
        let diagnostic: Value = serde_json::from_slice(&exit.stderr).unwrap();
        let detail = diagnostic["error"]["message"].as_str().unwrap();
        assert!(detail.contains("Could not claim queued turn") && detail.contains("still queued")
            && detail.contains("without resubmitting"), "{detail}");
    };
    let mut cli = chat_resume()
        .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        .spawn().unwrap();
    let mut lines = BufReader::new(cli.stdout.take().unwrap()).lines();
    let attached = timeout(Duration::from_secs(10), lines.next_line()).await.unwrap().unwrap().unwrap();
    let attached: Value = serde_json::from_str(&attached).unwrap();
    assert_eq!(attached["type"], "session.resume");
    assert_eq!(&attached["payload"]["group_round"]["group_round_id"], round);
    assert_eq!(attached["payload"]["group_round"]["status"], "pending");
    client.ok("approval.respond", json!({
        "session_id":chat.id,"prompt_id":approval["payload"]["prompt_id"],
        "execution_generation":approval["execution_generation"],"choice":"deny",
    })).await;
    let completed = client.event("message.complete").await;
    assert_eq!(&completed["admission_id"], round);
    assert_eq!(completed["payload"]["status"], "complete");
    let failed_claim = client.event("error").await;
    let message = failed_claim["payload"]["message"].as_str().unwrap();
    assert!(message.starts_with("Could not claim queued turn: ") && message.contains("fixture rejected queued claim"), "{message}");

    let mut viewer = Client::native(&gateway).await;
    let watched = json!({"session_id":chat.id,"group_round_id":round});
    let no_tail = viewer.ok("session.resume", watched.clone()).await;
    assert_eq!(no_tail["running"], false);
    assert_eq!(no_tail["group_round"]["status"], "pending");
    let child = no_tail["pending"].as_array().unwrap().iter()
        .find(|receipt| &receipt["group_round_id"] == round).expect("the failed claim is still queued");
    assert_eq!(child["status"], "queued");
    assert_eq!(failed_claim["payload"]["reason"], "queued_claim_failed");
    assert_eq!(failed_claim["payload"]["admission_id"], child["admission_id"]);
    assert_eq!(&failed_claim["payload"]["group_round_id"], round);
    let (exit, records) = timeout(Duration::from_secs(10), async {
        tokio::join!(cli.wait_with_output(), async {
            let mut records = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                records.push(serde_json::from_str::<Value>(&line).unwrap());
            }
            records
        })
    }).await.expect("packaged chat did not exit while its child was still queued");
    let exit = exit.unwrap();
    check_blocked_exit(&exit);
    assert!(records.iter().any(|event| event["type"] == "error" && event["payload"] == failed_claim["payload"]));
    let stale = viewer.ok("session.resume", json!({
        "session_id":chat.id,"group_round_id":round,
        "last_sequence":before["last_sequence"],"replay_epoch":"stale-epoch",
    })).await;
    assert_eq!(stale["snapshot_required"], true);
    assert_eq!(stale["group_round"], no_tail["group_round"]);
    assert_eq!(stale["queued_claim_failure"], failed_claim["payload"]);
    let before_failure = completed["seq"].as_u64().unwrap().to_string();
    let at_failure = failed_claim["seq"].as_u64().unwrap().to_string();
    let epoch = failed_claim["replay_epoch"].as_str().unwrap();
    // The same queued admission is blocked whether the stale attempt is in
    // the reader's replay tail, already behind its cursor, or not requested.
    for after in [None, Some(before_failure.as_str()), Some(at_failure.as_str())] {
        let mut command = chat_resume();
        if let Some(after) = after {
            command.args(["--after", after, "--epoch", epoch]);
        }
        let exit = timeout(Duration::from_secs(10), command.output()).await
            .expect("reattached chat hung instead of reporting the blocked queue").unwrap();
        check_blocked_exit(&exit);
        let stdout = String::from_utf8(exit.stdout).unwrap();
        let snapshot: Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
        assert_eq!(snapshot["type"], "session.resume");
        assert_eq!(snapshot["payload"]["queued_claim_failure"], failed_claim["payload"]);
    }

    db.execute_batch("DROP TRIGGER reject_queued_group_claim;").unwrap();
    drop(db);
    // Cancelling other queued work normally wakes this idle owner. It must run
    // the original unclaimed child, not resubmit a member or poison its round.
    let cancelled = client.ok("prompt.cancel", json!({
        "session_id":chat.id,"admission_id":unrelated["admission_id"],
    })).await;
    assert_eq!(cancelled["outcome"], "cancelled");
    let cancelled_round = client.event("group.round.settled").await;
    assert_eq!(cancelled_round["payload"]["group_round_id"], unrelated["admission_id"]);
    assert_eq!(cancelled_round["payload"]["status"], "cancelled");
    let grace = client.event("message.complete").await;
    assert_eq!(grace["admission_id"], child["admission_id"]);
    assert_eq!(grace["payload"]["status"], "complete");
    assert_eq!(grace["payload"]["text"], "Grace saw Ada");
    let settled = client.event("group.round.settled").await;
    let expected = &settled["payload"];
    assert_eq!(&expected["group_round_id"], round);
    assert_eq!(expected["status"], "complete");
    assert!(expected["error"].is_null());
    assert_eq!(settled["seq"].as_u64(), grace["seq"].as_u64().map(|seq| seq + 1));
    let recovered = viewer.ok("session.resume", watched.clone()).await;
    assert_eq!(&recovered["group_round"], expected);
    assert_eq!(recovered["pending"], json!([]));
    assert!(recovered.get("queued_claim_failure").is_none());
    let output = timeout(Duration::from_secs(10),
        chat_resume().args(["--after", &before_failure, "--epoch", epoch]).output(),
    ).await.unwrap().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let records: Vec<Value> = stdout.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(records.iter().any(|event| event["type"] == "error" && event["payload"] == failed_claim["payload"]));
    assert!(records.iter().any(|event| event["type"] == "group.round.settled" && &event["payload"] == expected));

    let tail = viewer.ok("session.events.since", json!({
        "session_id":chat.id,"last_sequence":before["last_sequence"],"replay_epoch":before["replay_epoch"],
    })).await;
    assert_eq!(tail["snapshot_required"], false);
    let boundaries: Vec<_> = tail["events"].as_array().unwrap().iter().filter(|event| {
        event["type"] == "group.round.settled" && &event["payload"]["group_round_id"] == round
    }).collect();
    assert_eq!(boundaries, [&settled]);
    client.socket.close(None).await.unwrap();
    viewer.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();

    let gateway = provider.gateway(&root).await;
    let mut viewer = Client::native(&gateway).await;
    let restarted = viewer.ok("session.resume", watched).await;
    assert_eq!(&restarted["group_round"], expected);
    assert!(restarted.get("queued_claim_failure").is_none());
    viewer.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[cfg(feature = "reliquary")]
#[tokio::test]
async fn native_gateway_captures_the_verified_ego_package_and_reviews_identity() {
    use mercury_engine::settings::ProfileSettings;
    use mercury_gateway::{
        client::{ClientMessage, ClientOptions, GatewayClient},
        owner,
    };
    use mercury_library::Library;
    use std::{fs, path::{Path, PathBuf}, sync::Mutex};

    let fixture = std::env::var_os("MERCURY_EGO_CAPTURE_FIXTURE").map(PathBuf::from);
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("work").unwrap().path;
    let library = Library::open(&home).unwrap();
    let older_chat = library
        .create_session(None, Some("Chat before enrollment"))
        .unwrap();
    let fixture_phy = fixture.map(|fixture| {
        let directory = home.join("reliquary");
        fs::create_dir(&directory).unwrap();
        let mut copies = std::collections::BTreeMap::new();
        for entry in fs::read_dir(fixture).unwrap() {
            let path = entry.unwrap().path();
            let Some(extension @ ("rel" | "phy")) = path.extension().and_then(|extension| extension.to_str()) else {
                continue;
            };
            let copy = directory.join(format!("fixture.{extension}"));
            assert!(copies.insert(extension.to_owned(), copy.clone()).is_none(), "ambiguous fixture");
            fs::copy(path, copy).unwrap();
        }
        let rel = "a2".repeat(16);
        let phy = "a3".repeat(16);
        let topology = json!({
            "version":2,"profile_id":"work","principal_id":"fixture-principal",
            "main_rel":rel,"active_phy":phy,"projects":{},"owners":{
                rel.clone():{"kind":"rel","path":copies["rel"]},
                phy.clone():{"kind":"phylactery","path":copies["phy"]}
            }
        });
        fs::write(directory.join("topology-v1.json"), serde_json::to_vec(&topology).unwrap()).unwrap();
        fs::write(directory.join("capture-enrollment-v1.json"), br#"{"version":1,"cutoff":1}"#).unwrap();
        phy
    });
    let options = json!({
        "memory_provider":"reliquary","memory_ego_enabled":true,"timezone":"UTC",
        "mcp_tools":false,"clock_tools":false,"terminal_tools":false,"file_tools":false,"skill_tools":false,
    });
    ProfileSettings::update(&library, options.as_object().unwrap()).unwrap();
    fs::write(home.join("SOUL.md"), "Host fallback sentinel.").unwrap();
    fs::create_dir_all(home.join("memories")).unwrap();
    fs::write(home.join("memories/MEMORY.md"), "Built-in MEMORY sentinel.").unwrap();
    fs::write(home.join("memories/USER.md"), "Built-in USER sentinel.").unwrap();

    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    async fn model(State(requests): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>) -> Response {
        requests.lock().unwrap().push(body);
        Response::builder().header(header::CONTENT_TYPE, "text/event-stream").body(Body::from(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Fixture reply\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
        )).unwrap()
    }
    let router = Router::new().route("/v1/chat/completions", post(model)).with_state(requests.clone());
    let address = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", address.local_addr().unwrap());
    let provider = tokio::spawn(async move { axum::serve(address, router).await.unwrap(); });
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url, model: "fixture".into(), api_key: String::new() };

    let binary = Path::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    let gateway = PortableGateway::start(binary, &home, &config).await;
    assert_eq!(gateway.reconcile_memory().await["enrolled"], true);
    let mut chat = gateway.client().await;
    let session = chat.ok("session.create", json!({"title":"Disposable Ego fixture"})).await;
    let sid = session["session_id"].as_str().unwrap();
    for (submission, query) in [
        ("ego-previous","Earlier conversation sentinel."),
        ("ego-atlas","What is the guidance for Atlas payment?"),
    ] {
        chat.ok("prompt.submit", json!({"session_id":sid,"submission_id":submission,"text":query})).await;
        let complete = chat.event_with_timeout("message.complete", 65).await;
        assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    }
    let request = requests.lock().unwrap().last().unwrap().clone();
    let prompt = request["messages"][0]["content"].as_str().unwrap();
    let turn_prompt = request["messages"][3]["content"].as_str().unwrap();
    assert!(turn_prompt.starts_with("What is the guidance for Atlas payment?"));
    if fixture_phy.is_some() {
        assert_eq!(prompt.matches("Respond with practical precision.").count(), 1);
        assert!(!turn_prompt.contains("Respond with practical precision."));
        for standing in [
            "Always use metric units.",
            "Meetings use video.",
            "Every Atlas purchase request is reviewed before payment is released.",
        ] {
            assert!(!prompt.contains(standing));
            assert_eq!(turn_prompt.matches(standing).count(), 1, "expected one {standing:?} in {turn_prompt:?}");
        }
        assert!(!prompt.contains("Host fallback sentinel."));
        assert!(prompt.find("Respond with practical precision.").unwrap() < prompt.find("User timezone: UTC.").unwrap());
    } else {
        assert_eq!(prompt.matches("Host fallback sentinel.").count(), 1);
    }
    for absent in [
        "Built-in MEMORY sentinel.", "Built-in USER sentinel.",
        "Atlas reviews purchase requests before releasing payment.",
    ] {
        assert!(!prompt.contains(absent));
        assert!(!turn_prompt.contains(absent));
    }
    assert!(prompt.starts_with("You are Mercury, a helpful desktop agent."));
    assert_eq!(request["messages"][1]["content"], "Earlier conversation sentinel.");
    assert_eq!(request["messages"][2]["content"], "Fixture reply");
    if let Some(path) = std::env::var_os("MERCURY_EGO_CAPTURE_REQUEST") {
        fs::write(path, serde_json::to_vec_pretty(&request).unwrap()).unwrap();
    }

    let control = owner::discover(&home).await.unwrap().unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let mut events = client.subscribe();
    control.connect(&client).await.unwrap();
    client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    let before = client.request("slash.exec", json!({"session_id":sid,"command":"/identity"}))
        .await.unwrap();
    let draft = "Review this exact Mercury Identity.\nKeep the second line.";
    client.request("slash.exec", json!({"session_id":sid,"command":format!("/identity {draft}")}))
        .await.unwrap();
    let approval = timeout(Duration::from_secs(5), async {
        loop {
            if let ClientMessage::Event(event) = events.recv().await.unwrap()
                && event["type"] == "approval.request" { break event; }
        }
    }).await.unwrap();
    assert_eq!(approval["payload"]["command"], draft);
    if let Some(phy) = fixture_phy {
        assert_eq!(approval["payload"]["identity_draft"]["phy"], phy);
        assert_eq!(before["output"], "Respond with practical precision.");
    }
    assert_eq!(client.request("slash.exec", json!({"session_id":sid,"command":"/identity"}))
        .await.unwrap()["output"], before["output"]);
    let decision = json!({"session_id":sid,"prompt_id":approval["payload"]["prompt_id"],
        "execution_generation":approval["execution_generation"],"choice":"once"});
    assert!(chat.call("approval.respond", decision.clone()).await.get("error").is_some());
    client.request("approval.respond", decision).await.unwrap();
    assert_eq!(client.request("slash.exec", json!({"session_id":sid,"command":"/identity"}))
        .await.unwrap()["output"], draft);

    chat.ok("prompt.submit", json!({
        "session_id":sid,"submission_id":"ego-replaced-identity","text":"Continue the current conversation.",
    })).await;
    let complete = chat.event_with_timeout("message.complete", 65).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    let replaced = requests.lock().unwrap().last().unwrap().clone();
    let replacement_prompt = replaced["messages"][0]["content"].as_str().unwrap();
    assert!(replacement_prompt.contains("Host fallback sentinel."));
    assert!(!replacement_prompt.contains(draft));
    assert!(!replacement_prompt.contains("Respond with practical precision."));
    assert_eq!(client.request("session.context.refresh", json!({"session_id":sid}))
        .await.unwrap()["status"], "refresh_pending");
    chat.ok("prompt.submit", json!({
        "session_id":sid,"submission_id":"ego-refresh-identity","text":"Continue after refreshing.",
    })).await;
    let complete = chat.event_with_timeout("message.complete", 65).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    let refreshed = requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(refreshed["messages"][0]["content"].as_str().unwrap().matches(draft).count(), 1);

    ProfileSettings::update(&library, json!({"memory_ego_enabled":false}).as_object().unwrap()).unwrap();
    chat.ok("prompt.submit", json!({
        "session_id":sid,"submission_id":"ego-revoke-identity","text":"Continue with the local persona.",
    })).await;
    let complete = chat.event_with_timeout("message.complete", 65).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    let revoked = requests.lock().unwrap().last().unwrap().clone();
    let revoked_prompt = revoked["messages"][0]["content"].as_str().unwrap();
    assert!(revoked_prompt.contains("Host fallback sentinel."));
    assert!(!revoked_prompt.contains(draft));
    assert_eq!(revoked["tools"], refreshed["tools"]);
    ProfileSettings::update(&library, json!({"memory_ego_enabled":true}).as_object().unwrap()).unwrap();

    chat.ok("session.resume", json!({"session_id":older_chat.id})).await;
    chat.ok("prompt.submit", json!({
        "session_id":older_chat.id,"submission_id":"ego-older-chat","text":"Hello again.",
    })).await;
    let complete = chat.event_with_timeout("message.complete", 65).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    let request = requests.lock().unwrap().last().unwrap().clone();
    let prompt = request["messages"][0]["content"].as_str().unwrap();
    assert_eq!(prompt.matches(draft).count(), 1);
    assert!(!prompt.contains("Host fallback sentinel."));
    assert!(!request["tools"].as_array().unwrap().iter()
        .any(|tool| tool["function"]["name"] == "memory_query"));

    client.close();
    drop(chat);
    gateway.shutdown().await;
    provider.abort();
}

#[tokio::test]
async fn mercury_import_rewind_removes_superseded_copies_from_history_and_provider_request() {
    let root = TempDir::new().unwrap();
    let source_path = root.path().join("state.db");
    let connection = rusqlite::Connection::open(&source_path).unwrap();
    connection.execute_batch(r#"
        CREATE TABLE sessions (
            id TEXT PRIMARY KEY, source TEXT NOT NULL, model TEXT, model_config TEXT,
            parent_session_id TEXT, started_at REAL NOT NULL, ended_at REAL,
            end_reason TEXT, title TEXT, cwd TEXT
        );
        CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
            role TEXT NOT NULL, content TEXT, tool_call_id TEXT, tool_calls TEXT,
            tool_name TEXT, timestamp REAL NOT NULL, active INTEGER NOT NULL DEFAULT 1,
            compacted INTEGER NOT NULL DEFAULT 0, display_metadata TEXT,
            display_identity BLOB, message_uid TEXT, absorbed_message_uids TEXT
        );
        INSERT INTO sessions VALUES ('ancestor', 'cli', 'fixture-model', NULL, NULL, 1.0, 2.0, 'compression', 'Rewound import', NULL);
        INSERT INTO sessions VALUES ('compressed', 'cli', 'fixture-model', NULL, 'ancestor', 2.0, 3.0, 'compression', 'Rewound import', NULL);
        INSERT INTO sessions VALUES ('rewound', 'cli', 'fixture-model', NULL, 'compressed', 3.0, NULL, NULL, 'Rewound import', NULL);
    "#).unwrap();

    connection.execute_batch(r#"
        INSERT INTO messages (session_id, role, content, timestamp, active, compacted, display_identity, message_uid, absorbed_message_uids) VALUES
        ('ancestor','user','Rewound prompt',1.0,1,0,'prompt-display','prompt-uid',NULL),
        ('ancestor','assistant','Rewound response',2.0,1,0,'response-display','response-uid',NULL),
        ('ancestor','user','Shared display copy',3.0,1,0,'shared-display','shared-uid',NULL),
        ('ancestor','user','Cross-display UID copy',4.0,1,0,'uid-old-display','cross-display-uid',NULL),
        ('ancestor','user','Legacy copy',5.0,1,0,NULL,NULL,NULL),
        ('ancestor','user','Later surviving copy',6.0,1,0,'later-display','later-uid',NULL),
        ('ancestor','user','Compacted ancestor',7.0,0,1,'compacted-display','compacted-uid',NULL),
        ('ancestor','user','Repeated equal text',8.0,1,0,'repeat-a','repeat-uid-a',NULL),
        ('ancestor','user','Repeated equal text',9.0,1,0,'repeat-b','repeat-uid-b',NULL),
        ('ancestor','user','Absorbed source copy',10.0,1,0,'absorbed-source','absorbed-uid',NULL),
        ('ancestor','user','Same timestamp',13.0,1,0,NULL,'same-time-live',NULL),
        ('ancestor','user','Same timestamp',13.0,1,0,'same-time-removed','same-time-removed',NULL),
        ('ancestor','user','Mixed migrated copy',12.0,1,0,NULL,NULL,NULL),
        ('compressed','user','Rewound prompt',1.0,0,0,'prompt-display','prompt-uid',NULL),
        ('compressed','assistant','Rewound response',2.0,0,0,'response-display','response-uid',NULL),
        ('compressed','user','Shared display copy',3.0,0,0,'shared-display','shared-uid',NULL),
        ('compressed','user','Cross-display UID copy',4.0,0,0,'uid-new-display','cross-display-uid',NULL),
        ('compressed','user','Legacy copy',5.0,0,0,NULL,NULL,NULL),
        ('compressed','user','Later surviving copy',6.0,0,0,'later-display','later-uid',NULL),
        ('compressed','user','Absorbed merge marker',10.0,0,0,'absorbed-marker','merge-marker-uid','["absorbed-uid"]'),
        ('compressed','user','Mixed migrated copy',12.0,1,0,NULL,'backfilled-copy-one',NULL),
        ('rewound','user','Later surviving copy',6.0,1,0,'later-display','later-uid',NULL),
        ('rewound','user','Added after rewind',11.0,1,0,'after-rewind','after-rewind-uid',NULL),
        ('rewound','user','Same timestamp',13.0,0,0,'same-time-removed','same-time-removed',NULL),
        ('rewound','user','Mixed migrated copy',12.0,0,0,NULL,'backfilled-copy-two',NULL);
    "#).unwrap();
    drop(connection);

    let original_bytes = std::fs::read(&source_path).unwrap();
    let source = mercury_library::UpstreamHistory::open(&source_path).unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let imported = library.import_upstream(&source, "rewound", None).unwrap();

    let archive: Value =
        serde_json::from_slice(&std::fs::read(&imported.archive_path).unwrap()).unwrap();
    let archived_messages = archive["messages"].as_array().unwrap();
    assert_eq!(archived_messages.len(), 25);
    assert!(
        archived_messages
            .iter()
            .any(|row| row["content"] == "Rewound prompt" && row["active"] == false)
    );
    assert!(
        archived_messages
            .iter()
            .any(|row| row["content"] == "Compacted ancestor"
                && row["active"] == false
                && row["compacted"] == true)
    );
    assert_eq!(std::fs::read(&source_path).unwrap(), original_bytes);

    // Resume the public Gateway session and verify the engine sends the
    // projected native history, rather than only checking the stored rows.
    let provider = Provider::start_observing_requests().await;
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = imported.session.id;
    let resumed = client.ok("session.resume", json!({"session_id":sid})).await;
    let history: mercury_engine::History =
        serde_json::from_value(resumed["native_history"].clone()).unwrap();
    let prompts: Vec<_> = history.turns.iter().map(|turn| turn.prompt.as_str()).collect();
    assert_eq!(
        prompts,
        [
            "Later surviving copy",
            "Compacted ancestor",
            "Repeated equal text",
            "Repeated equal text",
            "Same timestamp",
            "Added after rewind",
        ]
    );
    assert_eq!(imported.imported_messages, prompts.len());
    assert!(history.turns.iter().all(|turn| {
        turn.entries.iter().all(|entry| {
            !matches!(entry, mercury_engine::Entry::Assistant { text, .. } if text == "Rewound response")
        })
    }));

    let visible = client
        .ok("session.search", json!({"query":"Later surviving copy"}))
        .await;
    let hits = visible["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["session_id"], sid);
    assert_eq!(hits[0]["turn_index"], 0);
    let removed = client
        .ok("session.search", json!({"query":"Rewound prompt"}))
        .await;
    assert!(removed["hits"].as_array().unwrap().is_empty());

    client
        .ok(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"after-rewind","text":"Continue after rewind"}),
        )
        .await;
    let complete = client.event_with_timeout("message.complete", 20).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    {
        let requests = provider.observed_requests.as_ref().unwrap().lock().unwrap();
        assert_eq!(requests.len(), 1);
        let submitted_prompts: Vec<_> = requests[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert_eq!(
            submitted_prompts,
            [
                "Later surviving copy",
                "Compacted ancestor",
                "Repeated equal text",
                "Repeated equal text",
                "Same timestamp",
                "Added after rewind",
                "Continue after rewind",
            ]
        );
        assert!(!requests[0].to_string().contains("Rewound prompt"));
        assert!(!requests[0].to_string().contains("Rewound response"));
        assert!(!requests[0].to_string().contains("Cross-display UID copy"));
    }
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_export_renders_jsonl_json_and_markdown_and_refuses_unknown_sessions() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let chat = library.create_session(None, Some("Export fixture")).unwrap();
    let secret = format!("sk-live{}", "SECRET1234567890");
    let history = json!({"version":1,"turns":[{"prompt":"Export prompt text sk-liveSECRET1234567890 password=hunter2secret {\"password\":\"jsonsecret99\"} password=\"alpha bravo charlie\"","model":"fixture-model","attachments":[],"entries":[
        {"role":"assistant","text":"Export answer text","calls":[]},
        {"role":"tool","id":"call-export","name":"fixture_tool","approved":true,"result":"tool output text"}
    ],"status":{"state":"complete"}}]});
    mercury_engine::restore_conversation(&chat.directory, history).unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let discovered = client.ok("rpc.discover", json!({})).await;
    assert!(
        discovered["methods"].as_array().unwrap().iter().any(|method| method == "session.export"),
        "{discovered}"
    );
    let export = client.ok("session.export", json!({"session_id":chat.id})).await;
    assert_eq!(export["session_id"], chat.id);
    assert_eq!(export["format"], "json");
    assert_eq!(export["message_count"], 3);
    assert!(export["filename"].as_str().unwrap().ends_with(".json"), "{export}");
    assert!(export["filename"].as_str().unwrap().contains(&chat.id), "{export}");
    let line: Value = serde_json::from_str(export["content"].as_str().unwrap().trim()).unwrap();
    assert_eq!(line["id"], chat.id);
    assert_eq!(line["title"], "Export fixture");
    assert_eq!(line["message_count"], 3);
    assert_eq!(line["messages"].as_array().unwrap().len(), 3);
    assert!(line["messages"][0]["text"].as_str().unwrap().starts_with("Export prompt text "));
    assert_eq!(line["messages"][1]["text"], "Export answer text");
    assert_eq!(line["messages"][2]["role"], "tool");
    let pretty = client
        .ok("session.export", json!({"session_id":chat.id,"format":"json"}))
        .await;
    assert_eq!(pretty["format"], "json");
    assert!(pretty["filename"].as_str().unwrap().ends_with(".json"), "{pretty}");
    let document: Value = serde_json::from_str(pretty["content"].as_str().unwrap()).unwrap();
    assert_eq!(document["id"], chat.id);
    assert_eq!(document["messages"].as_array().unwrap().len(), 3);
    assert!(pretty["content"].as_str().unwrap().contains(&secret), "unredacted export keeps the fixture secret");
    let lines = client
        .ok("session.export", json!({"session_id":chat.id,"format":"jsonl"}))
        .await;
    assert_eq!(lines["format"], "jsonl");
    assert!(lines["filename"].as_str().unwrap().ends_with(".jsonl"), "{lines}");
    assert_eq!(lines["content"].as_str().unwrap().trim().lines().count(), 1);
    for format in ["json", "md"] {
        let redacted = client
            .ok("session.export", json!({"session_id":chat.id,"format":format,"redact":true}))
            .await;
        let content = redacted["content"].as_str().unwrap();
        assert!(!content.contains(&secret), "redacted {format} export leaked the token: {content}");
        assert!(!content.contains("hunter2secret"), "redacted {format} export leaked the password: {content}");
        assert!(!content.contains("jsonsecret99"), "redacted {format} export leaked the JSON password: {content}");
        assert!(!content.contains("bravo charlie"), "redacted {format} export leaked the quoted password tail: {content}");
        assert!(!content.contains("alpha bravo"), "redacted {format} export leaked the quoted password: {content}");
        assert!(content.contains("***"), "redacted {format} export shows scrub markers: {content}");
    }
    let bad_redact = client
        .call("session.export", json!({"session_id":chat.id,"redact":"yes"}))
        .await;
    assert_eq!(bad_redact["error"]["code"], -32602, "{bad_redact}");
    assert_eq!(bad_redact["error"]["data"]["reason"], "invalid_params", "{bad_redact}");
    let markdown = client
        .ok("session.export", json!({"session_id":chat.id,"format":"md"}))
        .await;
    assert_eq!(markdown["format"], "md");
    assert_eq!(markdown["message_count"], 3);
    assert!(markdown["filename"].as_str().unwrap().ends_with(".md"), "{markdown}");
    let md = markdown["content"].as_str().unwrap();
    assert!(md.starts_with("# Session: Export fixture"), "{md}");
    assert!(md.contains(&format!("- Session ID: `{}`", chat.id)), "{md}");
    assert!(md.contains("- Title: Export fixture"), "{md}");
    assert!(md.contains("- Messages: 3"), "{md}");
    assert!(md.contains("## User"), "{md}");
    assert!(md.contains("Export prompt text"), "{md}");
    assert!(md.contains("## Assistant"), "{md}");
    assert!(md.contains("Export answer text"), "{md}");
    assert!(md.contains("## Tool: fixture_tool"), "{md}");
    assert!(md.contains("<details><summary>fixture_tool</summary>"), "{md}");
    assert!(md.contains("tool output text"), "{md}");
    let bad_format = client
        .call("session.export", json!({"session_id":chat.id,"format":"yaml"}))
        .await;
    assert_eq!(bad_format["error"]["code"], -32602, "{bad_format}");
    assert_eq!(bad_format["error"]["data"]["reason"], "invalid_params", "{bad_format}");
    let unknown = client
        .call("session.export", json!({"session_id":"session-export-missing"}))
        .await;
    assert_eq!(unknown["error"]["code"], 4004, "{unknown}");
    assert_eq!(unknown["error"]["data"]["reason"], "not_found", "{unknown}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_transcript_and_stats_match_history_and_refuse_unknown_sessions() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    let chat = library.create_session(None, Some("Transcript fixture")).unwrap();
    let history = json!({"version":1,"turns":[{"prompt":"Transcript prompt text","model":"fixture-model","attachments":[],"entries":[
        {"role":"assistant","text":"Transcript answer text","calls":[]},
        {"role":"tool","id":"call-transcript","name":"fixture_tool","approved":true,"result":"tool output text"}
    ],"status":{"state":"complete"}}]});
    mercury_engine::restore_conversation(&chat.directory, history).unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let discovered = client.ok("rpc.discover", json!({})).await;
    for method in ["session.transcript", "session.stats"] {
        assert!(
            discovered["methods"].as_array().unwrap().iter().any(|name| name == method),
            "{method} not discovered: {discovered}"
        );
    }
    let history = client.ok("session.history", json!({"session_id":chat.id})).await;
    assert_eq!(history["count"], 3, "{history}");
    let transcript = client.ok("session.transcript", json!({"session_id":chat.id})).await;
    assert_eq!(transcript["session_id"], chat.id, "{transcript}");
    assert_eq!(transcript["count"], 3, "{transcript}");
    assert_eq!(transcript["reset"], false, "{transcript}");
    assert!(transcript["next_cursor"].is_null(), "{transcript}");
    let rows = transcript["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{transcript}");
    assert_eq!(rows[0]["text"], "Transcript prompt text");
    assert_eq!(rows[0]["row_kind"], "message");
    assert_eq!(rows[1]["text"], "Transcript answer text");
    assert_eq!(rows[2]["role"], "tool");
    assert_eq!(transcript["messages"], transcript["rows"], "{transcript}");
    for (row, message) in rows.iter().zip(history["messages"].as_array().unwrap()) {
        assert_eq!(row["role"], message["role"], "{transcript} vs {history}");
        assert_eq!(row["text"], message["text"], "{transcript} vs {history}");
        assert_eq!(row["row_id"], message["row_id"], "{transcript} vs {history}");
    }
    let latest = client.ok("session.transcript", json!({"session_id":chat.id,"order":"latest","limit":1})).await;
    assert_eq!(latest["rows"], json!([rows[2]]));
    let cursor = latest["next_cursor"].as_str().unwrap();
    for (mut params, expected, next) in [
        (json!({"limit":2,"order":"latest","cursor":cursor}), json!([rows[1], rows[0]]), None),
        (json!({"limit":2}), json!([rows[0], rows[1]]), Some("2")),
        (json!({"limit":2,"cursor":"2"}), json!([rows[2]]), None),
        (json!({"limit":2,"order":"latest","cursor":"1"}), json!([rows[1], rows[0]]), None),
        (json!({"cursor":"3"}), json!([]), None),
    ] {
        params["session_id"] = json!(chat.id);
        let page = client.ok("session.transcript", params).await;
        assert_eq!(page["rows"], expected, "{page}");
        assert_eq!(page["messages"], expected, "{page}");
        assert_eq!(page["count"], expected.as_array().unwrap().len(), "{page}");
        assert_eq!(page["next_cursor"], json!(next), "{page}");
    }
    for params in [
        json!({"session_id":chat.id,"limit":0}),
        json!({"session_id":chat.id,"limit":501}),
        json!({"session_id":chat.id,"cursor":"bogus"}),
        json!({"session_id":chat.id,"cursor":"4"}),
        json!({"session_id":chat.id,"order":"sideways"}),
    ] {
        let refused = client.call("session.transcript", params.clone()).await;
        assert_eq!(refused["error"]["code"], -32602, "{params}: {refused}");
        assert_eq!(refused["error"]["data"]["reason"], "invalid_params", "{refused}");
    }
    let child = client
        .ok("session.transcript", json!({"session_id":chat.id,"subagent_id":"child-1"}))
        .await;
    assert_eq!(child["available"], false, "{child}");
    assert_eq!(child["subagent_id"], "child-1", "{child}");
    assert_eq!(child["rows"].as_array().unwrap().len(), 0, "{child}");
    let info = client.ok("session.info", json!({"session_id":chat.id})).await;
    let stats = client.ok("session.stats", json!({"session_id":chat.id})).await;
    assert_eq!(stats["session_id"], chat.id, "{stats}");
    assert_eq!(stats["message_count"], history["count"], "{stats}");
    assert_eq!(stats["counts_by_role"]["user"], 1, "{stats}");
    assert_eq!(stats["counts_by_role"]["assistant"], 1, "{stats}");
    assert_eq!(stats["counts_by_role"]["tool"], 1, "{stats}");
    assert_eq!(stats["turn_count"], 1, "{stats}");
    assert_eq!(stats["tool_call_count"], 0, "{stats}");
    assert_eq!(stats["compression_count"], 0, "{stats}");
    assert_eq!(
        stats["first_timestamp"].is_null(),
        stats["last_timestamp"].is_null(),
        "{stats}"
    );
    if let (Some(first), Some(last)) =
        (stats["first_timestamp"].as_f64(), stats["last_timestamp"].as_f64())
    {
        assert!(first <= last, "{stats}");
    }
    assert_eq!(stats["model"], info["model"], "{stats} vs {info}");
    assert_eq!(stats["provider"], info["provider"], "{stats} vs {info}");
    assert_eq!(stats["started_at"], info["started_at"], "{stats} vs {info}");
    assert_eq!(stats["input_tokens"], 0, "{stats}");
    assert_eq!(stats["total_tokens"], 0, "{stats}");
    for method in ["session.transcript", "session.stats"] {
        let unknown = client
            .call(method, json!({"session_id":"session-transcript-missing"}))
            .await;
        assert_eq!(unknown["error"]["code"], 4004, "{method}: {unknown}");
        assert_eq!(unknown["error"]["data"]["reason"], "not_found", "{method}: {unknown}");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn waiting_prompts_and_a_background_result_run_as_one_ordered_turn() {
    let provider = Provider::start_observing_requests().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client.ok("session.create", json!({"title":"Batch drain"})).await["session_id"].as_str().unwrap().to_owned();
    let head = client.ok("prompt.submit", json!({"session_id":sid,"text":"slow"})).await;
    client.event("message.delta").await;
    let first = client.ok("prompt.submit", json!({"session_id":sid,"submission_id":"first","text":"first queued","queued":true})).await;
    let second = client.ok("prompt.submit", json!({"session_id":sid,"submission_id":"second","text":"second queued","queued":true})).await;
    let note = client.ok("prompt.background", json!({"session_id":sid,"submission_id":"note","text":"background note"})).await;
    for receipt in [&first, &second, &note] {
        assert_eq!(receipt["status"], "queued", "{receipt}");
    }
    client.ok("session.interrupt", json!({"session_id":sid,"execution_generation":head["execution_generation"]})).await;
    assert_eq!(client.event_with_timeout("message.complete", 20).await["payload"]["status"], "interrupted");
    client.ok("prompt.resume_queue", json!({"session_id":sid})).await;
    let complete = client.event_with_timeout("message.complete", 20).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    let joined = {
        let requests = provider.observed_requests.as_ref().unwrap().lock().unwrap();
        requests.iter()
            .filter_map(|request| request["messages"].as_array())
            .flat_map(|messages| messages.iter())
            .filter(|message| message["role"] == "user")
            .filter_map(|message| message["content"].as_str())
            .find(|content| content.contains("first queued"))
            .expect("the claimed snapshot reached the provider")
            .to_owned()
    };
    assert_eq!(
        joined,
        "[User message]\nfirst queued\n\n[User message]\nsecond queued\n\n\
         [Internal notification, not user input]\nbackground note",
        "the provider reads the snapshot in arrival order and can tell the result from user input"
    );
    let mut generations = Vec::new();
    for (label, receipt) in [("first", &first), ("second", &second), ("note", &note)] {
        let saved = client.ok("prompt.receipt", json!({"session_id":sid,"admission_id":receipt["admission_id"]})).await;
        assert_eq!(saved["admission_id"], receipt["admission_id"], "{label}");
        assert_eq!(saved["status"], "terminal", "{label}: {saved}");
        assert_eq!(saved["outcome"], "complete", "{label}: {saved}");
        generations.push(saved["execution_generation"].clone());
    }
    assert!(generations.windows(2).all(|pair| pair[0] == pair[1]), "one execution: {generations:?}");
    let resumed = client.ok("session.resume", json!({"session_id":sid})).await;
    assert!(resumed["pending"].as_array().unwrap().is_empty(), "{resumed}");
    let turns = resumed["native_history"]["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "the snapshot is one turn: {turns:?}");
    assert!(turns[1]["prompt"].as_str().unwrap().contains("background note"), "{}", turns[1]);
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn input_after_a_claimed_snapshot_waits_for_the_next_claim() {
    let provider = Provider::start_observing_requests().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client.ok("session.create", json!({"title":"Batch boundary"})).await["session_id"].as_str().unwrap().to_owned();
    let head = client.ok("prompt.submit", json!({"session_id":sid,"text":"slow"})).await;
    client.event("message.delta").await;
    let first = client.ok("prompt.submit", json!({"session_id":sid,"submission_id":"first","text":"read the clock","queued":true})).await;
    let second = client.ok("prompt.submit", json!({"session_id":sid,"submission_id":"second","text":"second queued","queued":true})).await;
    client.ok("session.interrupt", json!({"session_id":sid,"execution_generation":head["execution_generation"]})).await;
    assert_eq!(client.event_with_timeout("message.complete", 20).await["payload"]["status"], "interrupted");
    client.ok("prompt.resume_queue", json!({"session_id":sid})).await;
    // The batch holds on its tool approval, so later input arrives after the claim.
    let approval = client.event_with_timeout("approval.request", 20).await;
    let late = client.ok("prompt.submit", json!({"session_id":sid,"submission_id":"late","text":"late arrival","queued":true})).await;
    assert_eq!(late["status"], "queued", "{late}");
    let running = client.ok("session.resume", json!({"session_id":sid})).await;
    let pending = running["pending"].as_array().unwrap();
    let row = |id: &Value| pending.iter().find(|row| row["admission_id"] == *id).cloned().unwrap_or_else(|| panic!("{id} missing from {pending:?}"));
    assert_eq!(row(&first["admission_id"])["status"], "started");
    assert_eq!(row(&second["admission_id"])["status"], "started");
    assert_eq!(row(&late["admission_id"])["status"], "queued", "later input waits for the next claim");
    assert!(approval["payload"]["prompt_id"].is_string(), "{approval}");
    // A started member answers for the one execution the claim built: cancelling it
    // stops that turn and reports this member's own receipt.
    let cancelled = client.ok("prompt.cancel", json!({
        "session_id": sid,
        "admission_id": second["admission_id"],
    })).await;
    assert_eq!(cancelled["admission_id"], second["admission_id"], "{cancelled}");
    assert_eq!(client.event_with_timeout("message.complete", 20).await["payload"]["status"], "interrupted");
    for (label, receipt) in [("first", &first), ("second", &second)] {
        let saved = client.ok("prompt.receipt", json!({"session_id":sid,"admission_id":receipt["admission_id"]})).await;
        assert_eq!(saved["outcome"], "interrupted", "{label}: {saved}");
    }
    // The later input was never part of the cancelled snapshot, so it runs on its own.
    assert_eq!(client.event_with_timeout("message.complete", 20).await["payload"]["status"], "complete");
    {
        let requests = provider.observed_requests.as_ref().unwrap().lock().unwrap();
        let prompt = |marker: &str| -> String {
            requests.iter()
                .filter_map(|request| request["messages"].as_array())
                .flat_map(|messages| messages.iter())
                .filter(|message| message["role"] == "user")
                .filter_map(|message| message["content"].as_str())
                .find(|content| content.contains(marker))
                .unwrap_or_else(|| panic!("{marker} never reached the provider"))
                .to_owned()
        };
        let batch = prompt("read the clock");
        assert!(batch.contains("second queued"), "{batch}");
        assert!(!batch.contains("late arrival"), "the snapshot ends before later input: {batch}");
        let alone = prompt("late arrival");
        assert!(!alone.contains("second queued"), "{alone}");
    }
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn resolving_one_unknown_member_resolves_the_whole_execution_after_restart() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let recovery = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::native(&gateway).await;
    let sid = client.ok("session.create", json!({"title":"Grouped recovery"})).await["session_id"].as_str().unwrap().to_owned();
    let head = client.ok("prompt.submit", json!({"session_id":sid,"text":"slow"})).await;
    client.event("message.delta").await;
    client.ok("prompt.submit", json!({"session_id":sid,"submission_id":"first","text":"read the clock","queued":true})).await;
    client.ok("prompt.submit", json!({"session_id":sid,"submission_id":"second","text":"second queued","queued":true})).await;
    client.ok("session.interrupt", json!({"session_id":sid,"execution_generation":head["execution_generation"]})).await;
    assert_eq!(client.event_with_timeout("message.complete", 20).await["payload"]["status"], "interrupted");
    client.ok("prompt.resume_queue", json!({"session_id":sid})).await;
    client.event_with_timeout("approval.request", 20).await;

    // Copy the durable checkpoint while the grouped execution is still running.
    let source = root.path().join("sessions").join(&sid);
    let copied = recovery.path().join("sessions").join(&sid);
    std::fs::create_dir_all(&copied).unwrap();
    for file in ["mercury.db", "mercury.db-wal"] {
        std::fs::copy(root.path().join(file), recovery.path().join(file)).unwrap();
    }
    std::fs::copy(source.join("gateway.json"), copied.join("gateway.json")).unwrap();
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();

    let gateway = provider.gateway(&recovery).await;
    let mut client = Client::native(&gateway).await;
    let restored = client.ok("session.resume", json!({"session_id":sid})).await;
    let pending = restored["pending"].as_array().unwrap().clone();
    assert_eq!(pending.len(), 2, "{restored}");
    assert!(pending.iter().all(|row| row["status"] == "unknown"), "{pending:?}");
    assert_eq!(pending[0]["execution_generation"], pending[1]["execution_generation"]);
    let requested = &pending[1];
    let resolved = client.ok("prompt.resolve_unknown", json!({
        "session_id": sid,
        "admission_id": requested["admission_id"],
        "execution_generation": requested["execution_generation"],
    })).await;
    assert_eq!(resolved["admission_id"], requested["admission_id"], "{resolved}");
    for row in &pending {
        let receipt = client.ok("prompt.receipt", json!({"session_id":sid,"admission_id":row["admission_id"]})).await;
        assert_eq!(receipt["status"], "terminal", "{receipt}");
        assert_eq!(receipt["outcome"], "interrupted", "{receipt}");
    }
    client.ok("prompt.submit", json!({"session_id":sid,"text":"after resolution"})).await;
    assert_eq!(client.event_with_timeout("message.complete", 20).await["payload"]["status"], "complete");
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn mobile_hidden_chat_keeps_active_session_and_visibility_on_retry() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::legacy(&gateway).await;
    let visible = client.ok("session.create", json!({"title":"Visible"})).await;
    let params = json!({"hidden":true,"follow_profile_config":true,"close_on_disconnect":false,
        "title":"Mobile","profile":"default","request_id":"mobile-hidden"});
    let hidden = client.ok("session.create", params.clone()).await;
    let sid = hidden["session_id"].as_str().unwrap();
    let library = mercury_library::Library::open(root.path()).unwrap();
    assert!(library.session(sid).unwrap().hidden);
    assert_eq!(library.active_session().unwrap().unwrap().id, visible["session_id"]);
    assert_eq!(client.ok("session.create", params.clone()).await["session_id"], sid);
    let conflict = json!({"title":"Mobile","request_id":"mobile-hidden"});
    assert!(client.call("session.create", conflict).await.get("error").is_some());
    for extra in [json!({"yolo":true}), json!({"model":"override"}), json!({"provider":"other"}), json!({"reasoning_effort":"high"})] {
        let mut invalid = params.clone();
        invalid.as_object_mut().unwrap().remove("request_id");
        invalid.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        assert!(client.call("session.create", invalid).await.get("error").is_some());
    }
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_matching_model_config_is_a_noop_without_changing_provider_settings() {
    let provider = Provider::start().await;
    let root = TempDir::new().unwrap();
    let gateway = provider.gateway(&root).await;
    let mut client = Client::legacy(&gateway).await;
    let created = client.ok("session.create", json!({"title":"Bot Mode chat","profile":"default"})).await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let info = client.ok("session.info", json!({"session_id":sid})).await;
    let model = info["model"].as_str().unwrap().to_owned();
    let active_provider = info["provider"].as_str().unwrap().to_owned();
    for value in [
        model.clone(),
        format!("{model} --provider {active_provider}"),
        format!("{model} --provider current"),
    ] {
        let reply = client.ok("config.set", json!({
            "session_id":sid, "profile":"default", "key":"model", "value":value
        })).await;
        assert_eq!(reply, json!({"key":"model","value":value,"scope":"session"}));
    }
    for value in [
        "other-model".to_owned(),
        format!("other-model --provider {active_provider}"),
        format!("{model} --provider other-provider"),
        format!("{model} --provider   "),
        "reset".to_owned(),
    ] {
        let reply = client.call("config.set", json!({
            "session_id":sid, "profile":"default", "key":"model", "value":value
        })).await;
        assert_eq!(reply["error"]["data"]["reason"], "unsupported_control", "{value}: {reply}");
    }
    let after = client.ok("session.info", json!({"session_id":sid})).await;
    assert_eq!(after["model"], info["model"]);
    assert_eq!(after["provider"], info["provider"]);
    client.socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}
