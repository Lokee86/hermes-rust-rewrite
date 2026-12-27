//! End-to-end peer ownership transfer over the profile owner's native WebSocket.
//!
//! These cases use only local profile owners and a deterministic loopback model. They exercise
//! route generations, attenuated peer tickets, durable admission identity, and result recovery.

#[path = "support/a2a_fixture.rs"]
mod a2a_fixture;

use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::post};
use mercury_engine::{Config, ConversationWriter, read_conversation};
use mercury_gateway::{
    GatewayConfig, GatewayHost, SessionGrant, SessionOperation,
    client::{ClientOptions, GatewayClient},
    owner::OwnerConnection,
};
use mercury_library::Library;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    net::SocketAddr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    sync::Notify,
    task::JoinHandle,
    time::{sleep, timeout},
};

#[derive(Default)]
struct ModelState {
    requests: AtomicUsize,
    captured_prompts: Mutex<Vec<String>>,
    held_started: Notify,
    release_held: Notify,
}

struct LocalModel {
    address: SocketAddr,
    state: Arc<ModelState>,
    task: JoinHandle<()>,
}

impl LocalModel {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(ModelState::default());
        let task_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            async fn complete(
                State(state): State<Arc<ModelState>>,
                Json(request): Json<Value>,
            ) -> impl IntoResponse {
                let number = state.requests.fetch_add(1, Ordering::Relaxed) + 1;
                let prompt = request["messages"]
                    .as_array()
                    .and_then(|messages| messages.last())
                    .and_then(|message| message["content"].as_str())
                    .unwrap_or_default();
                state
                    .captured_prompts
                    .lock()
                    .unwrap()
                    .push(prompt.to_owned());
                if prompt.contains("hold-peer-turn") {
                    state.held_started.notify_one();
                    state.release_held.notified().await;
                }
                let body = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    json!({"choices":[{"index":0,"delta":{"content":format!("fixture-result-{number}")},"finish_reason":"stop"}]})
                );
                ([(header::CONTENT_TYPE, "text/event-stream")], body)
            }
            axum::serve(
                listener,
                Router::new()
                    .route("/v1/chat/completions", post(complete))
                    .with_state(task_state),
            )
            .await
            .unwrap();
        });
        Self {
            address,
            state,
            task,
        }
    }

    fn config(&self, home: &Path) -> GatewayConfig {
        GatewayConfig::new(
            home,
            Config {
                base_url: format!("http://{}/v1", self.address),
                model: "peer-handoff-fixture".into(),
                api_key: String::new(),
                ..Default::default()
            },
        )
    }
}

impl Drop for LocalModel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn create_session(owner: &OwnerConnection, title: &str) -> (GatewayClient, String) {
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    let created = client
        .request("session.create", json!({"title":title,"source":"gui"}))
        .await
        .unwrap();
    (client, created["session_id"].as_str().unwrap().to_owned())
}

fn peer(agent: &str, actor: &str) -> Value {
    json!({"agent":agent,"tenant":"fixture-team","actor":actor,"context_id":"same-context"})
}

fn native_submit_grant(session_id: &str) -> SessionGrant {
    SessionGrant {
        actor: "scoped-native-submit".into(),
        sessions: BTreeSet::from([session_id.to_owned()]),
        operations: BTreeSet::from([SessionOperation::Submit]),
    }
}

async fn handoff(
    native: &GatewayClient,
    session_id: &str,
    expected_route_generation: u64,
    request_id: &str,
    identity: Option<Value>,
) -> Value {
    try_handoff(
        native,
        session_id,
        expected_route_generation,
        request_id,
        identity,
    )
    .await
    .unwrap()
}

async fn try_handoff(
    native: &GatewayClient,
    session_id: &str,
    expected_route_generation: u64,
    request_id: &str,
    identity: Option<Value>,
) -> Result<Value, mercury_gateway::client::ClientError> {
    native
        .request(
            "session.handoff",
            json!({
                "session_id":session_id,
                "expected_route_generation":expected_route_generation,
                "request_id":request_id,
                "peer":identity,
            }),
        )
        .await
}

async fn mint_peer(owner: &OwnerConnection, session_id: &str, generation: u64) -> GatewayClient {
    let ticket = owner.mint_peer(session_id, generation).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    ticket.connect(&client).await.unwrap();
    client
}

async fn peer_submit(
    client: &GatewayClient,
    session_id: &str,
    route_generation: u64,
    request_id: &str,
    identity: &Value,
    text: &str,
) -> Result<Value, mercury_gateway::client::ClientError> {
    client
        .request(
            "peer.submit",
            json!({
                "session_id":session_id,
                "route_generation":route_generation,
                "request_id":request_id,
                "peer":identity,
                "text":text,
            }),
        )
        .await
}

async fn peer_result(
    client: &GatewayClient,
    session_id: &str,
    route_generation: u64,
    request_id: &str,
) -> Result<Value, mercury_gateway::client::ClientError> {
    client
        .request(
            "peer.result",
            json!({
                "session_id":session_id,
                "route_generation":route_generation,
                "request_id":request_id,
            }),
        )
        .await
}

async fn peer_cancel(
    client: &GatewayClient,
    session_id: &str,
    route_generation: u64,
    request_id: &str,
) -> Result<Value, mercury_gateway::client::ClientError> {
    client
        .request(
            "peer.cancel",
            json!({
                "session_id":session_id,
                "route_generation":route_generation,
                "request_id":request_id,
            }),
        )
        .await
}

async fn wait_for_result(
    client: &GatewayClient,
    session_id: &str,
    route_generation: u64,
    request_id: &str,
) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let receipt = peer_result(client, session_id, route_generation, request_id)
                .await
                .unwrap();
            if receipt["status"] == "terminal" {
                return receipt;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("peer admission did not settle")
}

async fn wait_for_native_receipt(
    client: &GatewayClient,
    session_id: &str,
    admission_id: &str,
) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let receipt = client
                .request(
                    "prompt.receipt",
                    json!({"session_id":session_id,"admission_id":admission_id,"include_result":true}),
                )
                .await
                .unwrap();
            if receipt["status"] == "terminal" {
                return receipt;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("native admission did not settle")
}

async fn wait_for_http_receipt(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    session_id: &str,
    admission_id: &str,
) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let response = client
                .get(format!(
                    "{api_base}/api/sessions/{session_id}/runs/{admission_id}"
                ))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let run: Value = response.json().await.unwrap();
            if run["receipt"]["status"] == "terminal" {
                return run["receipt"].clone();
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("HTTP admission did not settle")
}

fn assert_reason(error: mercury_gateway::client::ClientError, expected: &[&str]) {
    let reason = error.reason().unwrap_or_default();
    assert!(
        expected.contains(&reason),
        "expected one of {expected:?}, received {error:?}"
    );
}

#[tokio::test]
async fn pause_an_armed_native_loop_before_handoff() {
    let sandbox = TempDir::new().unwrap();
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let home = sandbox.path().join("loop-owner");
    std::fs::create_dir_all(&home).unwrap();
    let owner = host.start_profile(model.config(&home)).await.unwrap();
    let (client, session_id) = create_session(&owner, "native loop before handoff").await;
    let loop_state = client
        .request(
            "slash.exec",
            json!({"session_id":session_id,"command":"/loop 1h check fixture --later --forever"}),
        )
        .await
        .unwrap();
    assert_eq!(loop_state["result"]["loop"]["status"], "running");

    let identity = peer("agent-a", "alice");
    let blocked = try_handoff(&client, &session_id, 1, "blocked-loop", Some(identity.clone()))
        .await
        .unwrap_err();
    assert_reason(blocked, &["session_busy"]);
    assert_eq!(
        client
            .request("session.route", json!({"session_id":session_id}))
            .await
            .unwrap()["generation"],
        1
    );

    let paused = client
        .request("slash.exec", json!({"session_id":session_id,"command":"/loop pause"}))
        .await
        .unwrap();
    assert_eq!(paused["result"]["loop"]["status"], "paused");
    let moved = handoff(&client, &session_id, 1, "paused-loop", Some(identity)).await;
    assert_eq!(moved["generation"], 2);
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 0);

    client.close();
    assert!(host.stop_profile(&home).await.unwrap());
}

#[tokio::test]
async fn a_saved_peer_route_exposes_a2a_only_when_bundled() {
    use reqwest::StatusCode;
    let home = TempDir::new().unwrap();
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let owner = host.start_profile(model.config(home.path())).await.unwrap();
    let (client, session) = create_session(&owner, "optional transport").await;
    let identity = peer("worker", "alice");
    let route = handoff(&client, &session, 1, "to-worker", Some(identity.clone())).await;
    drop(client);
    assert!(host.stop_profile(home.path()).await.unwrap());
    let token = a2a_fixture::token();
    std::fs::write(
        home.path().join("a2a.json"),
        json!({"inbound":[{
            "session_id":session, "route_generation":route["generation"],
            "hosted_room":false, "token_sha256":a2a_fixture::token_hash(&token)
        }]})
        .to_string(),
    )
    .unwrap();

    let owner = host.start_profile(model.config(home.path())).await.unwrap();
    let native = GatewayClient::new(ClientOptions::default());
    owner.connect(&native).await.unwrap();
    assert_eq!(
        native
            .request("session.route", json!({"session_id":session}))
            .await
            .unwrap(),
        json!({"generation":2,"peer":identity})
    );
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let base = owner.api_base_url();
    let card = http
        .get(format!("{base}/.well-known/agent-card.json"))
        .send()
        .await
        .unwrap();
    let rpc_url = format!("{base}/a2a");
    let reply = http
        .post(&rpc_url)
        .header("A2A-Version", "1.0")
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc":"2.0", "id":1, "method":"SendMessage",
            "params":{"message":{
                "role":"ROLE_USER", "messageId":"after-restart",
                "parts":[{"text":"Use the saved handoff"}]
            }}
        }))
        .send()
        .await
        .unwrap();
    if cfg!(feature = "a2a") {
        assert_eq!(card.status(), StatusCode::OK);
        let card: Value = card.json().await.unwrap();
        assert_eq!(card["supportedInterfaces"][0]["url"], rpc_url);
        assert_eq!(reply.status(), StatusCode::OK);
        let reply: Value = reply.json().await.unwrap();
        let task = &reply["result"]["task"];
        assert_eq!(task["contextId"], identity["context_id"]);
        assert_eq!(task["status"]["state"], "TASK_STATE_COMPLETED");
        let client = mint_peer(&owner, &session, 2).await;
        let receipt = peer_result(&client, &session, 2, "after-restart")
            .await
            .unwrap();
        assert_eq!(receipt["admission_id"], task["id"]);
        assert_eq!(receipt["outcome"], "complete");
        assert_eq!(model.state.requests.load(Ordering::SeqCst), 1);
    } else {
        assert_eq!(card.status(), StatusCode::NOT_FOUND);
        assert_eq!(reply.status(), StatusCode::NOT_FOUND);
        assert_eq!(model.state.requests.load(Ordering::SeqCst), 0);
    }
    drop(native);
    assert!(host.stop_profile(home.path()).await.unwrap());
}

#[tokio::test]
async fn peer_route_generations_fence_admissions_and_recover_committed_results() {
    let sandbox = TempDir::new().unwrap();
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let alpha_home = sandbox.path().join("alpha");
    let beta_home = sandbox.path().join("beta");
    std::fs::create_dir_all(&alpha_home).unwrap();
    std::fs::create_dir_all(&beta_home).unwrap();
    let mut alpha = host.start_profile(model.config(&alpha_home)).await.unwrap();
    let beta = host.start_profile(model.config(&beta_home)).await.unwrap();
    let (native, session_id) = create_session(&alpha, "peer route fixture").await;
    let (beta_native, beta_session) = create_session(&beta, "other profile fixture").await;

    let route = native
        .request("session.route", json!({"session_id":session_id}))
        .await
        .unwrap();
    assert_eq!(route, json!({"generation":1,"peer":null}));

    let sentinel_dir = TempDir::new().unwrap();
    let sentinel_content = "PEER_REFERENCE_SENTINEL_MUST_NOT_REACH_MODEL";
    let sentinel_path = sentinel_dir.path().join("peer-sentinel.txt");
    std::fs::write(&sentinel_path, sentinel_content).unwrap();
    let a_text = format!(
        "A turn; inspect @file:\"{}\" and tell me the result",
        sentinel_path.display()
    );

    let a = peer("agent-a", "alice");
    let to_a = handoff(&native, &session_id, 1, "handoff-a-1", Some(a.clone())).await;
    assert_eq!(to_a["generation"], 2);
    assert_eq!(to_a["previous_generation"], 1);
    assert_eq!(to_a["peer"], a);
    assert_eq!(to_a["request_id"], "handoff-a-1");
    assert_eq!(
        handoff(&native, &session_id, 1, "handoff-a-1", Some(a.clone())).await,
        to_a
    );

    // Native work is fenced while this route belongs to a peer.
    let native_submit = native
        .request(
            "prompt.submit",
            json!({"session_id":session_id,"submission_id":"native-while-peer","text":"must not run"}),
        )
        .await;
    assert!(
        native_submit.is_err(),
        "native submit crossed a peer-owned route"
    );

    let peer_a = mint_peer(&alpha, &session_id, 2).await;
    // Peer tickets expose only the peer protocol, not native session CRUD or controls.
    for (method, params) in [
        ("session.create", json!({"title":"forbidden"})),
        (
            "prompt.submit",
            json!({"session_id":session_id,"text":"forbidden"}),
        ),
        ("session.interrupt", json!({"session_id":session_id})),
    ] {
        assert!(
            peer_a.request(method, params).await.is_err(),
            "peer ticket exposed {method}"
        );
    }

    // An active admission owns the route and makes handoff refuse atomically.
    let held = peer_submit(&peer_a, &session_id, 2, "held", &a, "hold-peer-turn")
        .await
        .unwrap();
    assert!(held["admission_id"].as_str().is_some());
    timeout(Duration::from_secs(5), model.state.held_started.notified())
        .await
        .expect("fixture model did not receive the held peer turn");
    let busy = try_handoff(
        &native,
        &session_id,
        2,
        "handoff-busy",
        Some(peer("agent-b", "bob")),
    )
    .await
    .unwrap_err();
    assert_reason(busy, &["session_busy"]);
    assert_eq!(
        native
            .request("session.route", json!({"session_id":session_id}))
            .await
            .unwrap(),
        json!({"generation":2,"peer":a}),
        "refused handoff changed the route"
    );
    model.state.release_held.notify_one();
    let held_result = wait_for_result(&peer_a, &session_id, 2, "held").await;
    assert_eq!(held_result["status"], "terminal");

    // Retry is the same admission and result; a changed payload conflicts without another effect.
    let first = peer_submit(&peer_a, &session_id, 2, "shared-request", &a, &a_text)
        .await
        .unwrap();
    let first_result = wait_for_result(&peer_a, &session_id, 2, "shared-request").await;
    let captured = model
        .state
        .captured_prompts
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap();
    let readable = captured.replace('\u{200b}', "").replace('\u{2060}', "");
    assert!(
        readable.contains(&format!("@file:\"{}\"", sentinel_path.display())),
        "{captured}"
    );
    assert!(
        !captured.contains(sentinel_content),
        "peer-authored reference inlined the sentinel file"
    );
    let duplicate = peer_submit(&peer_a, &session_id, 2, "shared-request", &a, &a_text)
        .await
        .unwrap();
    assert_eq!(duplicate["admission_id"], first["admission_id"]);
    assert_eq!(duplicate["result"], first_result["result"]);
    assert_eq!(duplicate["route_generation"], 2);
    assert_eq!(duplicate["request_id"], "shared-request");
    assert_eq!(duplicate["peer"], a);
    let conflict = peer_submit(
        &peer_a,
        &session_id,
        2,
        "shared-request",
        &a,
        "changed A turn",
    )
    .await
    .unwrap_err();
    assert_reason(conflict, &["admission_conflict"]);
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 2);

    let b = peer("agent-b", "bob");
    let to_b = handoff(&native, &session_id, 2, "handoff-b-1", Some(b.clone())).await;
    assert_eq!(to_b["generation"], 3);
    assert_eq!(to_b["previous_generation"], 2);
    let peer_b = mint_peer(&alpha, &session_id, 3).await;

    // Different peer identities have independent idempotency namespaces, even with the same raw ID.
    let b_first = peer_submit(&peer_b, &session_id, 3, "shared-request", &b, "B turn")
        .await
        .unwrap();
    let b_result = wait_for_result(&peer_b, &session_id, 3, "shared-request").await;
    assert_ne!(b_first["admission_id"], first["admission_id"]);
    assert_ne!(b_result["result"], first_result["result"]);
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 3);

    let back_to_a = handoff(&native, &session_id, 3, "handoff-a-2", Some(a.clone())).await;
    assert_eq!(back_to_a["generation"], 4);
    assert_eq!(back_to_a["previous_generation"], 3);

    // A live ticket from A's earlier route is revoked by the ABA handoff, for both writes and reads.
    let old_submit = peer_submit(&peer_a, &session_id, 2, "stale-write", &a, "must not run")
        .await
        .unwrap_err();
    assert_reason(old_submit, &["stale_route"]);
    let old_read = peer_result(&peer_a, &session_id, 2, "shared-request")
        .await
        .unwrap_err();
    assert_reason(old_read, &["stale_route"]);
    assert_reason(
        peer_cancel(&peer_a, &session_id, 2, "shared-request")
            .await
            .unwrap_err(),
        &["stale_route"],
    );

    // A newly minted A grant cannot resurrect the old generation's request, but a fresh ID can run.
    let current_a = mint_peer(&alpha, &session_id, 4).await;
    assert_reason(
        peer_cancel(&current_a, &session_id, 4, "shared-request")
            .await
            .unwrap_err(),
        &["stale_route"],
    );
    let retired_retry = peer_submit(&current_a, &session_id, 4, "shared-request", &a, &a_text)
        .await
        .unwrap_err();
    assert_reason(retired_retry, &["stale_route", "admission_conflict"]);
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 3);
    let fresh_a = peer_submit(
        &current_a,
        &session_id,
        4,
        "fresh-a-request",
        &a,
        "A fresh turn",
    )
    .await
    .unwrap();
    let fresh_result = wait_for_result(&current_a, &session_id, 4, "fresh-a-request").await;
    assert_eq!(fresh_result["admission_id"], fresh_a["admission_id"]);
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 4);

    // Committed peer results survive owner restart and remain addressable through a new scoped ticket.
    drop(peer_a);
    drop(peer_b);
    drop(current_a);
    drop(native);
    assert!(host.stop_profile(&alpha_home).await.unwrap());
    alpha = host.start_profile(model.config(&alpha_home)).await.unwrap();
    let restarted_peer = mint_peer(&alpha, &session_id, 4).await;
    let recovered = peer_result(&restarted_peer, &session_id, 4, "fresh-a-request")
        .await
        .unwrap();
    assert_eq!(recovered["status"], "terminal");
    assert_eq!(recovered["result"], fresh_result["result"]);
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 4);

    // A profile-scoped ticket cannot read or submit another profile's session.
    let cross_profile = peer_result(&restarted_peer, &beta_session, 1, "shared-request")
        .await
        .unwrap_err();
    assert_reason(
        cross_profile,
        &["permission_denied", "not_found", "profile_mismatch"],
    );

    // Hand the route back to the native owner; the subsequent native admission is generation-fenced.
    let native_after_restart = GatewayClient::new(ClientOptions::default());
    alpha.connect(&native_after_restart).await.unwrap();
    native_after_restart
        .request("session.resume", json!({"session_id":session_id}))
        .await
        .unwrap();
    let hand_back = handoff(
        &native_after_restart,
        &session_id,
        4,
        "handoff-native",
        None,
    )
    .await;
    assert_eq!(hand_back["generation"], 5);
    assert_eq!(hand_back["previous_generation"], 4);
    let missing_fence = native_after_restart
        .request(
            "prompt.submit",
            json!({"session_id":session_id,"submission_id":"native-missing-route","text":"missing fence"}),
        )
        .await
        .unwrap_err();
    assert_reason(missing_fence, &["invalid_params", "stale_route"]);
    let native_again = native_after_restart
        .request(
            "prompt.submit",
            json!({"session_id":session_id,"submission_id":"native-after-handoff","expected_route_generation":5,"text":"native again"}),
        )
        .await
        .unwrap();
    assert!(native_again["admission_id"].as_str().is_some());
    let native_retry = native_after_restart
        .request(
            "prompt.submit",
            json!({"session_id":session_id,"submission_id":"native-after-handoff","expected_route_generation":5,"text":"native again"}),
        )
        .await
        .unwrap();
    assert_eq!(native_retry["admission_id"], native_again["admission_id"]);
    wait_for_native_receipt(
        &native_after_restart,
        &session_id,
        native_again["admission_id"].as_str().unwrap(),
    )
    .await;

    // The HTTP run route uses the same hand-back generation fence as native WebSocket admission.
    let local_token = alpha.local_token().await.unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let http_response = http
        .post(format!(
            "{}/api/sessions/{session_id}/runs",
            alpha.api_base_url()
        ))
        .bearer_auth(&local_token)
        .json(&json!({
            "submission_id":"http-after-handoff",
            "text":"HTTP after native handoff",
            "expected_route_generation":5,
        }))
        .send()
        .await
        .unwrap();
    assert!(
        matches!(
            http_response.status(),
            reqwest::StatusCode::ACCEPTED | reqwest::StatusCode::OK
        ),
        "HTTP submit returned {}",
        http_response.status()
    );
    let http_receipt: Value = http_response.json().await.unwrap();
    let http_admission = http_receipt["admission_id"].as_str().unwrap();
    let completed_http = wait_for_http_receipt(
        &http,
        &alpha.api_base_url(),
        &local_token,
        &session_id,
        http_admission,
    )
    .await;
    assert_eq!(completed_http["status"], "terminal");
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 6);

    drop(restarted_peer);
    drop(native_after_restart);
    drop(beta_native);
    assert!(host.stop_profile(&alpha_home).await.unwrap());
    assert!(host.stop_profile(&beta_home).await.unwrap());
}

#[tokio::test]
async fn peer_cancel_settles_only_the_queued_request_and_replays_its_receipt() {
    let home = TempDir::new().unwrap();
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let owner = host.start_profile(model.config(home.path())).await.unwrap();
    let (native, sid) = create_session(&owner, "queued cancellation").await;
    let identity = peer("agent-a", "alice");
    handoff(&native, &sid, 1, "transfer", Some(identity.clone())).await;
    let client = mint_peer(&owner, &sid, 2).await;
    let active = peer_submit(&client, &sid, 2, "active", &identity, "hold-peer-turn")
        .await
        .unwrap();
    timeout(Duration::from_secs(5), model.state.held_started.notified())
        .await
        .expect("fixture did not receive the active turn");
    let queued = peer_submit(&client, &sid, 2, "queued", &identity, "never execute")
        .await
        .unwrap();
    assert_eq!(queued["status"], "queued");
    assert_reason(
        peer_cancel(&native, &sid, 2, "active").await.unwrap_err(),
        &["permission_denied"],
    );
    assert_reason(
        peer_cancel(&client, "other-session", 2, "active").await.unwrap_err(),
        &["permission_denied"],
    );
    assert_reason(
        peer_cancel(&client, &sid, 3, "active").await.unwrap_err(),
        &["stale_route"],
    );
    // An admission ID is not a peer request ID and cannot select the active turn.
    assert_reason(
        peer_cancel(&client, &sid, 2, active["admission_id"].as_str().unwrap())
            .await
            .unwrap_err(),
        &["not_found"],
    );
    let cancelled = peer_cancel(&client, &sid, 2, "queued").await.unwrap();
    assert_eq!(cancelled["admission_id"], queued["admission_id"]);
    assert_eq!(cancelled["status"], "terminal");
    assert_eq!(cancelled["outcome"], "cancelled");
    assert_eq!(cancelled["request_id"], "queued");
    assert_eq!(cancelled["peer"], identity);
    assert_eq!(peer_result(&client, &sid, 2, "queued").await.unwrap(), cancelled);
    assert_eq!(peer_cancel(&client, &sid, 2, "queued").await.unwrap(), cancelled);
    assert_eq!(
        peer_submit(&client, &sid, 2, "queued", &identity, "never execute")
            .await
            .unwrap(),
        cancelled
    );
    model.state.release_held.notify_one();
    assert_eq!(wait_for_result(&client, &sid, 2, "active").await["outcome"], "complete");
    drop(client);
    drop(native);
    assert!(host.stop_profile(home.path()).await.unwrap());
    let owner = host.start_profile(model.config(home.path())).await.unwrap();
    let client = mint_peer(&owner, &sid, 2).await;
    let recovered = peer_result(&client, &sid, 2, "queued").await.unwrap();
    assert_eq!(recovered["admission_id"], queued["admission_id"]);
    assert_eq!(recovered["outcome"], "cancelled");
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 1);
    drop(client);
    assert!(host.stop_profile(home.path()).await.unwrap());
}

#[tokio::test]
async fn peer_cancel_interrupts_the_active_claim_but_refuses_unknown_recovery() {
    let home = TempDir::new().unwrap();
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let owner = host.start_profile(model.config(home.path())).await.unwrap();
    let (native, sid) = create_session(&owner, "active cancellation").await;
    let identity = peer("agent-b", "bob");
    handoff(&native, &sid, 1, "transfer", Some(identity.clone())).await;
    let client = mint_peer(&owner, &sid, 2).await;
    let active = peer_submit(&client, &sid, 2, "active", &identity, "hold-peer-turn")
        .await
        .unwrap();
    timeout(Duration::from_secs(5), model.state.held_started.notified())
        .await
        .expect("fixture did not receive the active turn");
    let directory = Library::open(home.path()).unwrap().session(&sid).unwrap().directory;
    let (history, authority) = read_conversation(&directory).unwrap();
    let next = peer_submit(&client, &sid, 2, "next", &identity, "run after interrupt")
        .await
        .unwrap();
    assert_eq!(next["status"], "queued");
    assert_eq!(peer_cancel(&client, &sid, 2, "active").await.unwrap(), active);
    let interrupted = wait_for_result(&client, &sid, 2, "active").await;
    assert_eq!(interrupted["outcome"], "interrupted");
    assert_eq!(peer_cancel(&client, &sid, 2, "active").await.unwrap(), interrupted);
    let complete = wait_for_result(&client, &sid, 2, "next").await;
    assert_eq!(complete["outcome"], "complete");
    assert_eq!(peer_cancel(&client, &sid, 2, "next").await.unwrap(), complete);
    drop(client);
    drop(native);
    assert!(host.stop_profile(home.path()).await.unwrap());

    // Restore the actual pre-interrupt commit, as if the owner had died during execution.
    {
        let (writer, _) = ConversationWriter::open(&directory).unwrap();
        writer.commit(Some(&history), &authority.unwrap()).unwrap();
    }
    let owner = host.start_profile(model.config(home.path())).await.unwrap();
    let client = mint_peer(&owner, &sid, 2).await;
    let unknown = peer_result(&client, &sid, 2, "active").await.unwrap();
    assert_eq!(unknown["status"], "unknown");
    assert_reason(
        peer_cancel(&client, &sid, 2, "active").await.unwrap_err(),
        &["unknown_execution"],
    );
    assert_eq!(peer_result(&client, &sid, 2, "active").await.unwrap(), unknown);
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 2);
    drop(client);
    assert!(host.stop_profile(home.path()).await.unwrap());
}

#[tokio::test]
async fn native_scoped_submit_grant_is_bound_to_the_route_generation() {
    let sandbox = TempDir::new().unwrap();
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let alpha_home = sandbox.path().join("alpha");
    std::fs::create_dir_all(&alpha_home).unwrap();
    let alpha = host.start_profile(model.config(&alpha_home)).await.unwrap();
    let (native, session_id) = create_session(&alpha, "scoped route grant fixture").await;
    assert_eq!(
        native
            .request("session.route", json!({"session_id":session_id}))
            .await
            .unwrap(),
        json!({"generation":1,"peer":null})
    );

    let grant = native_submit_grant(&session_id);
    let route_one = alpha.mint_scoped(grant.clone()).await.unwrap();
    let stale_submitter = GatewayClient::new(ClientOptions::default());
    route_one.connect(&stale_submitter).await.unwrap();

    let attachment = json!({"session_id":session_id,"name":"note.txt","data_url":"data:text/plain;base64,aGVsbG8="});
    let staged = native
        .request("file.attach", attachment.clone())
        .await
        .unwrap();

    let a = peer("agent-a", "alice");
    let b = peer("agent-b", "bob");
    assert_eq!(
        handoff(&native, &session_id, 1, "route-a", Some(a.clone())).await["generation"],
        2
    );
    assert_eq!(
        handoff(&native, &session_id, 2, "route-b", Some(b)).await["generation"],
        3
    );
    assert_eq!(
        handoff(&native, &session_id, 3, "route-a-again", Some(a)).await["generation"],
        4
    );
    let handed_back = handoff(&native, &session_id, 4, "route-native", None).await;
    assert_eq!(handed_back["generation"], 5);
    assert_eq!(handed_back["peer"], Value::Null);
    assert!(alpha.mint_scoped_at_route(grant.clone(), 1).await.is_err());

    let stale_attachment = native
        .request("file.attach", attachment.clone())
        .await
        .unwrap_err();
    assert_reason(stale_attachment, &["stale_route"]);
    let expired_attachment = native.request("prompt.submit", json!({
        "session_id":session_id, "expected_route_generation":5, "text":"use draft attachment",
        "attachments":[{"path":staged["path"]}],
    })).await.unwrap_err();
    assert_reason(expired_attachment, &["invalid_params"]);
    let mut current_attachment = attachment;
    current_attachment["expected_route_generation"] = json!(5);
    assert_eq!(
        native
            .request("file.attach", current_attachment)
            .await
            .unwrap()["attached"],
        true
    );

    // The old generic submit grant cannot spoof the current fence in its request payload.
    let stale = stale_submitter
        .request(
            "prompt.submit",
            json!({"session_id":session_id,"submission_id":"old-grant","expected_route_generation":5,"text":"must be fenced"}),
        )
        .await
        .unwrap_err();
    assert_reason(stale, &["stale_route"]);
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 0);

    // A fresh grant minted against the current native route is still a usable Submit-only grant.
    let route_five = alpha.mint_scoped_at_route(grant, 5).await.unwrap();
    let current_submitter = GatewayClient::new(ClientOptions::default());
    route_five.connect(&current_submitter).await.unwrap();
    let accepted = current_submitter
        .request(
            "prompt.submit",
            json!({"session_id":session_id,"submission_id":"current-grant","text":"authorized route-five submit"}),
        )
        .await
        .unwrap();
    let admission = accepted["admission_id"].as_str().unwrap();
    let read_denied = current_submitter
        .request(
            "prompt.receipt",
            json!({"session_id":session_id,"admission_id":admission}),
        )
        .await
        .unwrap_err();
    assert_reason(read_denied, &["permission_denied"]);
    let settled = wait_for_native_receipt(&native, &session_id, admission).await;
    assert_eq!(settled["status"], "terminal");
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 1);

    drop(stale_submitter);
    drop(current_submitter);
    drop(native);
    assert!(host.stop_profile(&alpha_home).await.unwrap());
}

#[tokio::test]
async fn unresolved_legacy_flight_blocks_handoff_until_native_resolution() {
    let sandbox = TempDir::new().unwrap();
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let alpha_home = sandbox.path().join("alpha");
    std::fs::create_dir_all(&alpha_home).unwrap();
    let alpha = host.start_profile(model.config(&alpha_home)).await.unwrap();
    let (before_restart, session_id) = create_session(&alpha, "legacy unresolved fixture").await;

    // Seed the old owner queue's durable in-flight shape. Import happens on resume, so restart
    // after writing this file and let the attached private owner recover it as unknown.
    let session_directory = Library::open(&alpha_home)
        .unwrap()
        .session(&session_id)
        .unwrap()
        .directory;
    std::fs::write(
        session_directory.join("queued-prompts.json"),
        serde_json::to_vec(&json!({
            "entries":[],
            "in_flight":{"entry":{"id":1,"text":"uncertain legacy turn","attachments":[]},"turn_index":0}
        }))
        .unwrap(),
    )
    .unwrap();
    drop(before_restart);
    assert!(host.stop_profile(&alpha_home).await.unwrap());

    let alpha = host.start_profile(model.config(&alpha_home)).await.unwrap();
    let native = GatewayClient::new(ClientOptions::default());
    alpha.connect(&native).await.unwrap();
    let resumed = native
        .request("session.resume", json!({"session_id":session_id}))
        .await
        .unwrap();
    let unknown = resumed["pending"]
        .as_array()
        .and_then(|pending| pending.first())
        .expect("legacy in-flight row was not imported");
    assert_eq!(unknown["status"], "unknown");
    let admission_id = unknown["admission_id"].as_str().unwrap().to_owned();
    let execution_generation = unknown["execution_generation"].as_u64().unwrap();

    let initial_route = native
        .request("session.route", json!({"session_id":session_id}))
        .await
        .unwrap();
    assert_eq!(initial_route, json!({"generation":1,"peer":null}));
    let blocked = native
        .request(
            "session.handoff",
            json!({
                "session_id":session_id,
                "expected_route_generation":1,
                "request_id":"handoff-before-resolution",
                "peer":peer("agent-a","alice"),
            }),
        )
        .await
        .unwrap_err();
    assert_reason(blocked, &["unknown_execution"]);
    assert_eq!(
        native
            .request("session.route", json!({"session_id":session_id}))
            .await
            .unwrap(),
        initial_route,
        "unresolved handoff changed route generation"
    );
    let still_unknown = native
        .request("session.resume", json!({"session_id":session_id}))
        .await
        .unwrap()["pending"][0]
        .clone();
    assert_eq!(still_unknown["admission_id"], admission_id);
    assert_eq!(still_unknown["execution_generation"], execution_generation);
    assert_eq!(still_unknown["status"], "unknown");

    let resolved = native
        .request(
            "prompt.resolve_unknown",
            json!({
                "session_id":session_id,
                "admission_id":admission_id,
                "execution_generation":execution_generation,
            }),
        )
        .await
        .unwrap();
    assert_eq!(resolved["status"], "terminal");
    assert_eq!(resolved["outcome"], "interrupted");
    let handed_off = handoff(
        &native,
        &session_id,
        1,
        "handoff-after-resolution",
        Some(peer("agent-a", "alice")),
    )
    .await;
    assert_eq!(handed_off["generation"], 2);
    assert_eq!(handed_off["previous_generation"], 1);
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 0);

    drop(native);
    assert!(host.stop_profile(&alpha_home).await.unwrap());
}
