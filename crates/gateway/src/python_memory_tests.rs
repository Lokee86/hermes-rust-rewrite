use super::*;
use axum::{extract::State, response::IntoResponse};
use tempfile::TempDir;
use tokio::time::{Instant, sleep, timeout};

const FIXTURE_ID: &str = "fixture-memory";
const SYNTHETIC_NOTE_KEY: &str = "sk-synthetic-fixture-zcDx17NEs4TqZ11V";

fn install_provider(root: &Path) {
    let dir = root.join("plugins").join(FIXTURE_ID);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.yaml"),
        "name: fixture-memory\nversion: 0.0.1\n",
    )
    .unwrap();
    fs::write(dir.join("__init__.py"), r#"
from pathlib import Path
import json
from agent.memory_provider import MemoryProvider

class Provider(MemoryProvider):
    name = "Fixture memory"
    def is_available(self): return True
    def initialize(self, session_id, *, hermes_home, **kwargs):
        self.path = Path(hermes_home) / "memory-fixture.jsonl"
        self.sid = session_id
    def get_tool_schemas(self):
        return [{"name":"remember_fixture","description":"Local memory fixture","parameters":{"type":"object"}}]
    def handle_tool_call(self, tool_name, args, **kwargs):
        return '{"answer":"committed fixture knowledge"}'
    def system_prompt_block(self):
        return "fixture provider context"
    def prefetch(self, query, **kwargs):
        return "fixture memory loaded" if self.path.exists() else ""
    def sync_turn(self, user_content, assistant_content, *, session_id, messages, **kwargs):
        assert self.sid == session_id
        with self.path.open("a", encoding="utf-8") as writer:
            writer.write(json.dumps({"session":session_id,"user":user_content,
                "assistant":assistant_content,"messages":messages}) + "\n")

def register(host):
    host.register_memory_provider(Provider())
"#).unwrap();
    crate::install_python_fixture(root, mercury_engine::plugins::Installed {
        name: FIXTURE_ID.into(), title: "Fixture memory".into(), version: "0.0.1".into(),
        enabled: true, servers: vec!["python".into()], ..Default::default()
    });
}

#[derive(Clone, Default)]
struct ModelFixture {
    requests: Arc<StdMutex<Vec<Value>>>,
    waiting: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

async fn reply(
    State(fixture): State<ModelFixture>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    lock(&fixture.requests).push(request.clone());
    let latest = request["messages"].as_array().unwrap().last().unwrap();
    let prompt = latest["content"].as_str().unwrap_or_default().lines().next().unwrap_or_default();
    if prompt == "Pause until the provider changes." {
        fixture.waiting.notify_one();
        fixture.release.notified().await;
    }
    let (delta, finish) = if latest["role"] == "user" && prompt == "Use the memory tool." {
        (
            json!({"tool_calls":[{"index":0,"id":"check-memory","type":"function","function":{
                "name":"remember_fixture","arguments":"{}"
            }}]}),
            "tool_calls",
        )
    } else {
        (json!({"content":"A committed fixture response."}), "stop")
    };
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]}),
        ),
    )
}

fn peer() -> (Peer, Arc<socket_events::SocketEvents>) {
    let events = Arc::<socket_events::SocketEvents>::default();
    (
        Peer {
            id: new_id(),
            events: events.clone(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: true,
            verified_identity: None, member: None,
            provider_admin: true,
            principal: None,
            allow_unattached: false,
        },
        events,
    )
}

async fn call(owner: &Arc<Shared>, peer: &Peer, method: &str, params: Value) -> Value {
    let result = owner
        .dispatch(method, &params, peer)
        .await
        .unwrap_or_else(|error| panic!("{method}: {}", error.message));
    if method == "session.resume"
        && let Some(sid) = params["session_id"].as_str()
        && let Some(generation) = peer.events.paused_generation(sid)
    {
        peer.events.unpause(sid, generation);
    }
    result
}

async fn create(owner: &Arc<Shared>, peer: &Peer) -> String {
    let response = call(owner, peer, "session.create", json!({"source":"gui"})).await;
    response["session_id"]
        .as_str()
        .or_else(|| response["stored_session_id"].as_str())
        .or_else(|| response["session"]["session_id"].as_str())
        .expect("session identity missing")
        .to_owned()
}

async fn send_prompt(owner: &Arc<Shared>, peer: &Peer, sid: &str, text: &str) {
    call(
        owner,
        peer,
        "prompt.submit",
        json!({"session_id":sid,"text":text}),
    )
    .await;
}

async fn completed(events: &socket_events::SocketEvents) {
    timeout(Duration::from_secs(25), async {
        loop {
            let frame: Value = serde_json::from_str(&events.next().await).unwrap();
            if frame["params"]["type"] == "message.complete" {
                assert_eq!(frame["params"]["payload"]["status"], "complete", "{frame}");
                return;
            }
        }
    })
    .await
    .expect("model turn did not complete");
}

fn handoffs(root: &Path) -> Vec<Value> {
    fs::read_to_string(root.join("memory-fixture.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

async fn wait_for_handoffs(root: &Path, count: usize) -> Vec<Value> {
    let limit = Instant::now() + Duration::from_secs(15);
    loop {
        let present = handoffs(root);
        if present.len() >= count {
            return present;
        }
        assert!(
            Instant::now() < limit,
            "only {} of {count} memory handoffs",
            present.len()
        );
        sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test]
async fn provider_recalls_committed_context_and_switches_without_crossing_revisions() {
    let home = TempDir::new().unwrap();
    install_provider(home.path());
    ProfileSettings::update(
        home.path(),
        json!({"approval_mode":"off","mcp_tools":false,"memory_provider":"off"})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let fixture = ModelFixture::default();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "fixture-model".into(),
        api_key: "local-gateway-fixture-secret".into(),
    };
    let router = Router::new()
        .route("/v1/chat/completions", post(reply))
        .with_state(fixture.clone());
    let model = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let gateway = Gateway::start(GatewayConfig::new(home.path(), config.clone()))
        .await
        .unwrap();
    let (owner, events) = peer();
    let (mut viewer, _) = peer();
    viewer.local_native = false;
    let error = gateway
        .shared
        .dispatch("memory.provider.set", &json!({"provider":"off"}), &viewer)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, 4403);
    let choice = format!("plugin:{FIXTURE_ID}");
    let selected = call(
        &gateway.shared,
        &owner,
        "memory.provider.set",
        json!({"provider":choice}),
    )
    .await;
    assert_eq!(selected["effective"], choice);
    let first = create(&gateway.shared, &owner).await;
    send_prompt(
        &gateway.shared,
        &owner,
        &first,
        &format!("A first fact. {SYNTHETIC_NOTE_KEY}"),
    )
    .await;
    completed(&events).await;
    let handoff = wait_for_handoffs(home.path(), 1).await.pop().unwrap();
    assert_eq!(handoff["session"], first);
    assert!(!handoff.to_string().contains(SYNTHETIC_NOTE_KEY));
    let messages = handoff["messages"].as_array().unwrap();
    assert!(messages.len() >= 2);
    assert!(
        messages[0]["message_uid"]
            .as_str()
            .unwrap()
            .starts_with("generation-")
    );
    assert!(messages[0]["timestamp"].as_f64().unwrap() > 0.0);

    send_prompt(
        &gateway.shared,
        &owner,
        &first,
        &format!("This uses {}.", config.api_key),
    )
    .await;
    completed(&events).await;

    send_prompt(
        &gateway.shared,
        &owner,
        &first,
        "Pause until the provider changes.",
    )
    .await;
    timeout(Duration::from_secs(10), fixture.waiting.notified())
        .await
        .unwrap();
    call(
        &gateway.shared,
        &owner,
        "memory.provider.set",
        json!({"provider":"off"}),
    )
    .await;
    call(
        &gateway.shared,
        &owner,
        "memory.provider.set",
        json!({"provider":choice}),
    )
    .await;
    fixture.release.notify_one();
    completed(&events).await;

    let stale_start = lock(&fixture.requests).len();
    send_prompt(&gateway.shared, &owner, &first, "Use the memory tool.").await;
    completed(&events).await;
    let delivered = wait_for_handoffs(home.path(), 2).await;
    assert_eq!(delivered.len(), 2);
    assert_eq!(delivered[1]["user"], "Use the memory tool.");
    assert!(!delivered[1].to_string().contains("A first fact"));
    assert!(!delivered[1].to_string().contains("Pause until"));
    {
        let requests = lock(&fixture.requests);
        let stale = &requests[stale_start..];
        assert_eq!(stale.len(), 2, "the mock called the cached tool");
        assert_eq!(stale[0]["messages"][0], requests[0]["messages"][0]);
        assert_eq!(stale[0]["tools"], requests[0]["tools"]);
        assert!(stale[0]["tools"].as_array().unwrap().iter().any(|tool| {
            tool["function"]["name"] == "remember_fixture"
        }));
        let last = stale[1]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "tool");
        assert_eq!(last["tool_call_id"], "check-memory");
        assert_eq!(
            serde_json::from_str::<Value>(last["content"].as_str().unwrap()).unwrap()["error"],
            "Tool is unavailable for this turn"
        );
    }

    let refresh = call(
        &gateway.shared,
        &owner,
        "session.context.refresh",
        json!({"session_id":first}),
    )
    .await;
    assert_eq!(refresh["status"], "refresh_pending");
    let refreshed_start = lock(&fixture.requests).len();
    send_prompt(&gateway.shared, &owner, &first, "Use the memory tool.").await;
    completed(&events).await;
    let delivered = wait_for_handoffs(home.path(), 3).await;
    assert_eq!(delivered[2]["session"], first);
    assert!(!delivered[2].to_string().contains("A first fact"));
    assert!(!delivered[2].to_string().contains("committed fixture knowledge"));
    {
        let requests = lock(&fixture.requests);
        let refreshed = &requests[refreshed_start..];
        assert_eq!(refreshed.len(), 2);
        let messages = refreshed[0]["messages"].as_array().unwrap();
        assert!(messages[..messages.len() - 1].iter().all(|message| {
            !message.to_string().contains("fixture provider context")
                && !message.to_string().contains("fixture memory loaded")
        }));
        let user = messages.last().unwrap();
        assert_eq!(user["role"], "user");
        let user = user["content"].as_str().unwrap();
        assert!(user.contains("fixture provider context"));
        assert!(user.contains("fixture memory loaded"));
        let followup = refreshed[1]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(followup["role"], "tool");
        assert_eq!(
            serde_json::from_str::<Value>(followup["content"].as_str().unwrap()).unwrap()["answer"],
            "committed fixture knowledge"
        );
    }

    call(
        &gateway.shared,
        &owner,
        "catalog.session.set",
        json!({"session_id":first,"archived":true}),
    )
    .await;
    call(
        &gateway.shared,
        &owner,
        "catalog.session.set",
        json!({"session_id":first,"archived":false}),
    )
    .await;
    gateway.shutdown().await.unwrap();

    let gateway = Gateway::start(GatewayConfig::new(home.path(), config))
        .await
        .unwrap();
    let (owner, events) = peer();
    call(
        &gateway.shared,
        &owner,
        "session.resume",
        json!({"session_id":first}),
    )
    .await;
    send_prompt(
        &gateway.shared,
        &owner,
        &first,
        "Do not capture a restored source.",
    )
    .await;
    completed(&events).await;
    let other = create(&gateway.shared, &owner).await;
    send_prompt(&gateway.shared, &owner, &other, "Use the memory tool.").await;
    completed(&events).await;
    let delivered = wait_for_handoffs(home.path(), 4).await;
    assert_eq!(delivered.len(), 4);
    assert_eq!(delivered[3]["session"], other);
    assert!(
        lock(&fixture.requests)
            .iter()
            .any(|body| body.to_string().contains("fixture memory loaded"))
    );
    gateway.shutdown().await.unwrap();
    model.abort();
}

#[tokio::test]
async fn restart_delivers_a_committed_pending_handoff_once() {
    let home = TempDir::new().unwrap();
    install_provider(home.path());
    ProfileSettings::update(
        home.path(),
        json!({"approval_mode":"off","mcp_tools":false,"memory_provider":"off"})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let fixture = ModelFixture::default();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "fixture-model".into(),
        api_key: String::new(),
    };
    let router = Router::new()
        .route("/v1/chat/completions", post(reply))
        .with_state(fixture.clone());
    let model = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let gateway = Gateway::start(GatewayConfig::new(home.path(), config.clone()))
        .await
        .unwrap();
    let (owner, events) = peer();
    let choice = format!("plugin:{FIXTURE_ID}");
    call(
        &gateway.shared,
        &owner,
        "memory.provider.set",
        json!({"provider":choice}),
    )
    .await;
    let id = create(&gateway.shared, &owner).await;
    send_prompt(
        &gateway.shared,
        &owner,
        &id,
        "Pause until the provider changes.",
    )
    .await;
    timeout(Duration::from_secs(10), fixture.waiting.notified())
        .await
        .unwrap();

    // Provider preparation has finished. Hold only its dispatch lane while the
    // turn commits so shutdown leaves a real Pending receipt for recovery.
    let lane = gateway.shared.python_memory.session(&id).await;
    let guard = lane.lock().await;
    fixture.release.notify_one();
    completed(&events).await;
    let admission_id = {
        let session = gateway.shared.session(&id).await.unwrap();
        let view = lock(&session.view);
        let receipt = view.authority.receipts.back().unwrap();
        assert_eq!(receipt.python_delivery, Some(PythonDelivery::Pending));
        receipt.id.clone()
    };
    gateway.shared.shutdown.cancel();
    drop(guard);
    gateway.shutdown().await.unwrap();
    assert!(handoffs(home.path()).is_empty());

    let gateway = Gateway::start(GatewayConfig::new(home.path(), config))
        .await
        .unwrap();
    let (owner, _events) = peer();
    call(
        &gateway.shared,
        &owner,
        "session.resume",
        json!({"session_id":id}),
    )
    .await;
    let received = wait_for_handoffs(home.path(), 1).await;
    assert_eq!(received[0]["session"], id);
    let limit = Instant::now() + Duration::from_secs(15);
    loop {
        let receipt = call(
            &gateway.shared,
            &owner,
            "prompt.receipt",
            json!({"session_id":id,"admission_id":admission_id,"include_result":true}),
        )
        .await;
        if receipt["memory_delivery"] == "acknowledged" {
            break;
        }
        assert!(
            Instant::now() < limit,
            "handoff was never acknowledged"
        );
        sleep(Duration::from_millis(15)).await;
    }
    gateway.shutdown().await.unwrap();
    assert_eq!(handoffs(home.path()).len(), 1);
    model.abort();
}

#[tokio::test]
async fn recovery_identifies_python_work_without_decoding_unrelated_transcripts() {
    let home = TempDir::new().unwrap();
    ProfileSettings::update(
        home.path(),
        json!({"memory_provider":"off","mcp_tools":false})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture-model".into(),
        api_key: String::new(),
    };
    let gateway = Gateway::start(GatewayConfig::new(home.path(), config))
        .await
        .unwrap();
    let library = gateway.shared.library.clone();
    let pending = library.create_session(None, Some("Pending")).unwrap();
    let unrelated = library.create_session(None, Some("Unrelated")).unwrap();
    let damaged = library.create_session(None, Some("Damaged")).unwrap();
    let receipt = |status: &str| {
        json!({
            "id": "python-receipt", "input_id": null, "text": "saved", "attachments": [],
            "model": "fixture", "options": {}, "sequence": 1, "generation": 0,
            "status": status, "outcome": "complete", "result": null, "turn_index": 0,
            "admitted_ns": 1
        })
    };
    let mut pending_receipt = receipt("terminal");
    pending_receipt["python_delivery"] = json!("pending");
    let (writer, mut history) = ConversationWriter::open(&pending.directory).unwrap();
    history.turns.push(mercury_engine::Turn {
        attachments: vec![],
        prompt: "pending prompt".into(),
        context: String::new(),
        model: "fixture".into(),
        entries: vec![],
        status: mercury_engine::Status::Complete,
        message_times: vec![],
    });
    writer
        .commit(
            Some(&history),
            &json!({"version": 1, "generation": 0, "receipts": [pending_receipt]}),
        )
        .unwrap();
    let (writer, mut history) = ConversationWriter::open(&unrelated.directory).unwrap();
    history.turns.push(mercury_engine::Turn {
        attachments: vec![],
        prompt: "long unrelated transcript".into(),
        context: String::new(),
        model: "fixture".into(),
        entries: vec![],
        status: mercury_engine::Status::Complete,
        message_times: vec![],
    });
    writer
        .commit(
            Some(&history),
            &json!({"version": 1, "generation": 0, "receipts": [receipt("terminal")]}),
        )
        .unwrap();
    let (writer, _) = ConversationWriter::open(&damaged.directory).unwrap();
    writer
        .commit(
            None,
            &json!({"version": 1, "generation": 0, "receipts": [receipt("terminal")]}),
        )
        .unwrap();
    let db = rusqlite::Connection::open(home.path().join("mercury.db")).unwrap();
    db.execute(
        "UPDATE turns SET body = '{' WHERE conversation = ?1",
        [format!("sessions/{}", unrelated.id)],
    )
    .unwrap();
    db.execute(
        "UPDATE conversations SET authority = '{' WHERE id = ?1",
        [format!("sessions/{}", damaged.id)],
    )
    .unwrap();

    lock(&gateway.shared.python_memory.pending).clear();
    gateway.shared.recover_python_work().unwrap();
    {
        let pending_ids = lock(&gateway.shared.python_memory.pending);
        assert!(pending_ids.contains(&pending.id), "{pending_ids:?}");
        assert!(!pending_ids.contains(&unrelated.id), "{pending_ids:?}");
        assert!(!pending_ids.contains(&damaged.id), "{pending_ids:?}");
    }
    gateway.shutdown().await.unwrap();
}
