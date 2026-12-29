//! What a client hears when the durable write behind a streamed reply fails.
//!
//! The failure is injected in the profile database, not in the gateway: a trigger rejects exactly
//! the write under test, so the rest of the turn (and the restart that follows) still works.

use axum::{Json, Router, body::Body, extract::State, http::header, response::Response, routing::post};
use mercury_engine::Config;
use mercury_gateway::{
    GatewayConfig, GatewayHost,
    client::{ClientMessage, ClientOptions, GatewayClient},
};
use mercury_library::Library;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};

const REPLY: &str = "Fixture reply that streamed before the failed write.";

#[derive(Clone, Default)]
struct ProviderState {
    requests: Arc<AtomicUsize>,
}

struct Provider {
    base_url: String,
    state: ProviderState,
    task: JoinHandle<()>,
}

impl Provider {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = ProviderState::default();
        let served = state.clone();
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/v1/chat/completions", post(complete))
                    .with_state(served),
            )
            .await
            .unwrap();
        });
        Self { base_url: format!("http://{address}/v1"), state, task }
    }

    fn requests(&self) -> usize {
        self.state.requests.load(Ordering::Relaxed)
    }

    fn config(&self) -> Config {
        Config { base_url: self.base_url.clone(), model: "storage-fixture".into(), api_key: "fixture-key".into(), ..Default::default() }
    }
}

impl Drop for Provider {
    fn drop(&mut self) { self.task.abort(); }
}

async fn complete(State(state): State<ProviderState>, Json(_request): Json<Value>) -> Response {
    state.requests.fetch_add(1, Ordering::Relaxed);
    let chunk = json!({"choices":[{"index":0,"delta":{"content":REPLY},"finish_reason":"stop"}]});
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(format!("data: {chunk}\n\ndata: [DONE]\n\n")))
        .unwrap()
}

fn config(home: &Path, provider: &Provider) -> GatewayConfig {
    GatewayConfig::new(home, provider.config())
}

async fn connect(owner: &mercury_gateway::owner::OwnerConnection) -> GatewayClient {
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    client
}

async fn session(client: &GatewayClient, title: &str) -> String {
    client.request("session.create", json!({"title":title,"source":"gui"})).await.unwrap()["session_id"]
        .as_str().unwrap().to_owned()
}

/// Wait for the terminal frame of a turn, recording whether output was visible first.
async fn wait_terminal(events: &mut tokio::sync::broadcast::Receiver<ClientMessage>) -> (bool, Value) {
    let mut saw_delta = false;
    timeout(Duration::from_secs(30), async {
        loop {
            let ClientMessage::Event(event) = events.recv().await.unwrap() else { continue };
            match event["type"].as_str().unwrap_or_default() {
                "message.delta" => saw_delta = true,
                "message.complete" => return (saw_delta, event),
                _ => {}
            }
        }
    })
    .await
    .expect("the turn never settled")
}

async fn wait_event(events: &mut tokio::sync::broadcast::Receiver<ClientMessage>, kind: &str) -> Value {
    timeout(Duration::from_secs(30), async {
        loop {
            let ClientMessage::Event(event) = events.recv().await.unwrap() else { continue };
            if event["type"] == kind { return event; }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {kind}"))
}

fn database(home: &Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(home.join("mercury.db")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    db
}

fn reject_reply(db: &rusqlite::Connection, sid: &str) {
    db.execute_batch(&format!(
        "CREATE TRIGGER reject_reply_insert BEFORE INSERT ON turns
         WHEN NEW.conversation = 'sessions/{sid}' AND instr(NEW.body, 'Fixture reply') > 0
         BEGIN SELECT RAISE(ABORT, 'fixture rejected the reply commit'); END;
         CREATE TRIGGER reject_reply_update BEFORE UPDATE ON turns
         WHEN NEW.conversation = 'sessions/{sid}' AND instr(NEW.body, 'Fixture reply') > 0
         BEGIN SELECT RAISE(ABORT, 'fixture rejected the reply commit'); END;"
    ))
    .unwrap();
}

#[tokio::test]
async fn an_unsaved_turn_degrades_only_its_owner_until_durable_resolution() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("alpha").unwrap().path;
    let sibling = profiles.create_profile("beta").unwrap().path;
    let provider = Provider::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let owner = host.start_profile(config(&home, &provider)).await.unwrap();
    let other = host.start_profile(config(&sibling, &provider)).await.unwrap();
    let client = connect(&owner).await;
    let sid = session(&client, "private fixture title").await;
    let mut events = client.subscribe();
    let db = database(&home);
    reject_reply(&db, &sid);
    client
        .request("prompt.submit", json!({"session_id":sid,"submission_id":"private-submit","text":"private prompt"}))
        .await
        .unwrap();
    let (_, terminal) = wait_terminal(&mut events).await;
    assert_eq!(terminal["payload"]["saved"], false, "{terminal}");
    let info = wait_event(&mut events, "session.info").await;
    let pending = &info["payload"]["pending"][0];
    let status = owner.readiness().await.unwrap();
    assert_eq!(status["state"], "degraded", "{status}");
    assert_eq!(status["accepting_work"], true);
    let reason = status["reasons"].as_array().unwrap().iter()
        .find(|r| r["component"] == "storage" && r["code"] == "storage_unavailable")
        .unwrap_or_else(|| panic!("missing write failure in {status}"));
    assert!(reason["message"].as_str().unwrap().contains("reply"));
    for private in [
        "fixture-key", "private fixture title", "private prompt", "private-submit",
        "fixture rejected", REPLY, &sid, pending["admission_id"].as_str().unwrap(),
    ] {
        assert!(!status.to_string().contains(private), "{status}");
    }

    let second = connect(&other).await;
    let second_id = session(&second, "unaffected").await;
    let mut second_events = second.subscribe();
    second.request("prompt.submit", json!({
        "session_id":second_id, "submission_id":"sibling", "text":"continue"
    })).await.unwrap();
    let (_, complete) = wait_terminal(&mut second_events).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    assert_eq!(other.readiness().await.unwrap()["state"], "ready");

    let resolve = |generation: u64| json!({
        "session_id":sid,"admission_id":pending["admission_id"],"execution_generation":generation
    });
    let generation = pending["execution_generation"].as_u64().unwrap();
    assert!(client.request("prompt.resolve_unknown", resolve(generation + 1)).await.is_err());
    assert_eq!(owner.readiness().await.unwrap()["state"], "degraded");
    db.execute_batch("DROP TRIGGER reject_reply_insert; DROP TRIGGER reject_reply_update;").unwrap();
    client.request("prompt.resolve_unknown", resolve(generation)).await.unwrap();
    let status = owner.readiness().await.unwrap();
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(provider.requests(), 2, "resolution cannot replay the failed reply");
    second.close();
    client.close();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_commit_marks_the_streamed_reply_unsaved_and_recovery_fences_it() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("alpha").unwrap().path;
    let provider = Provider::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let owner = host.start_profile(config(&home, &provider)).await.unwrap();
    let client = connect(&owner).await;
    let sid = session(&client, "unsaved reply fixture").await;
    let mut events = client.subscribe();

    // Only the row that carries the finished reply is refused; the prompt's own writes pass.
    let db = database(&home);
    reject_reply(&db, &sid);

    client
        .request("prompt.submit", json!({"session_id":sid,"submission_id":"unsaved-reply","text":"say something"}))
        .await
        .unwrap();
    let (saw_delta, terminal) = wait_terminal(&mut events).await;

    assert!(saw_delta, "the failure was reported without any reply having been visible");
    let payload = &terminal["payload"];
    assert_eq!(payload["status"], "error", "{terminal}");
    assert_eq!(payload["saved"], false, "{terminal}");
    assert_eq!(payload["code"], "storage_unavailable", "{terminal}");
    assert_eq!(payload["text"], REPLY, "the readable output rides on the terminal frame");
    assert!(
        payload["error"].as_str().unwrap().contains("was not saved"),
        "the client must be told the reply is not durable: {terminal}"
    );
    assert!(terminal.get("admission_id").is_none(), "a terminal frame is session-scoped: {terminal}");
    let info = wait_event(&mut events, "session.info").await;
    assert_eq!(info["payload"]["running"], false, "{info}");
    assert!(info["payload"]["turn_started_at"].is_null(), "a fenced turn is no longer running");
    assert!(info.get("admission_id").is_none(), "later session events cannot belong to a failed turn");
    assert!(!payload["error"].as_str().unwrap().contains("fixture rejected"));
    assert_eq!(info["payload"]["pending"][0]["status"], "unknown", "the fenced receipt is visible to the client: {info}");

    // The reply is not durable, and the receipt the next owner finds is still the started one.
    let turns: i64 = db
        .query_row("SELECT count(*) FROM turns WHERE conversation = ?1 AND instr(body, 'Fixture reply') > 0", [format!("sessions/{sid}")], |row| row.get(0))
        .unwrap();
    assert_eq!(turns, 0, "the failed commit must not leave the reply on disk");
    let receipt: String = db
        .query_row("SELECT body FROM receipts WHERE conversation = ?1", [format!("sessions/{sid}")], |row| row.get(0))
        .unwrap();
    assert!(receipt.contains("\"status\":\"started\""), "{receipt}");

    // A restart reconciles the started receipt as unknown instead of replaying the turn.
    client.close();
    owner.drain(Duration::from_secs(10)).await.unwrap();
    db.execute_batch("DROP TRIGGER reject_reply_insert; DROP TRIGGER reject_reply_update;").unwrap();
    let reopened = host.start_profile(config(&home, &provider)).await.unwrap();
    let recovered = connect(&reopened).await;
    recovered.request("session.resume", json!({"session_id":sid})).await.unwrap();
    let info = recovered.request("session.info", json!({"session_id":sid})).await.unwrap();
    let pending = info["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 1, "{info}");
    assert_eq!(pending[0]["status"], "unknown", "{info}");
    assert_eq!(provider.requests(), 1, "recovery must not repeat the model call");

    // Durable evidence settles it: the turn is closed as interrupted and the next prompt runs.
    recovered
        .request("prompt.resolve_unknown", json!({
            "session_id": sid,
            "admission_id": pending[0]["admission_id"],
            "execution_generation": pending[0]["execution_generation"],
        }))
        .await
        .unwrap();
    let mut events = recovered.subscribe();
    recovered
        .request("prompt.submit", json!({"session_id":sid,"submission_id":"after-recovery","text":"continue"}))
        .await
        .unwrap();
    let (_, terminal) = wait_terminal(&mut events).await;
    assert_eq!(terminal["payload"]["status"], "complete", "{terminal}");
    assert_eq!(provider.requests(), 2);

    recovered.close();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_catalog_update_keeps_the_saved_reply() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("alpha").unwrap().path;
    let provider = Provider::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let owner = host.start_profile(config(&home, &provider)).await.unwrap();
    let client = connect(&owner).await;
    let sid = session(&client, "catalog fixture").await;
    let mut events = client.subscribe();

    // The catalog write is refused only once the reply itself is committed.
    let db = database(&home);
    db.execute_batch(&format!(
        "CREATE TRIGGER reject_catalog_after_reply BEFORE UPDATE ON documents
         WHEN NEW.name = 'catalog'
          AND EXISTS (SELECT 1 FROM turns WHERE conversation = 'sessions/{sid}' AND instr(body, 'Fixture reply') > 0)
         BEGIN SELECT RAISE(ABORT, 'fixture rejected the catalog update'); END;"
    ))
    .unwrap();

    client
        .request("prompt.submit", json!({"session_id":sid,"submission_id":"catalog-reply","text":"say something"}))
        .await
        .unwrap();
    let complete = wait_event(&mut events, "message.complete").await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    let warning = wait_event(&mut events, "message.warning").await;
    assert_eq!(warning["payload"]["saved"], true, "{warning}");
    assert_eq!(warning["payload"]["code"], "catalog_update_failed", "{warning}");
    let status = owner.readiness().await.unwrap();
    assert!(status["reasons"].as_array().unwrap().iter().all(|r| r["component"] != "storage"), "{status}");
    assert_eq!(warning["payload"]["session_id"], sid, "{warning}");
    assert!(warning.get("admission_id").is_none());
    assert!(!warning["payload"]["message"].as_str().unwrap().contains("fixture rejected"));

    let turns: i64 = db
        .query_row("SELECT count(*) FROM turns WHERE conversation = ?1 AND instr(body, 'Fixture reply') > 0", [format!("sessions/{sid}")], |row| row.get(0))
        .unwrap();
    assert_eq!(turns, 1, "the reply is durable even though the catalog write failed");

    client.close();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_owner_whose_lock_cannot_be_taken_recovers_without_displacing_a_live_owner() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("alpha").unwrap().path;
    let provider = Provider::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();

    // The owner lock cannot be created, the way a full volume cannot add its file: the path is a
    // directory. The committed authority epoch stays readable beside it.
    std::fs::write(home.join("gateway-authority-epoch"), "7\n").unwrap();
    std::fs::create_dir(home.join("gateway-owner.lock")).unwrap();
    for _ in 0..2 {
        let failed = host.start_profile(config(&home, &provider)).await.unwrap_err();
        let message = format!("{failed:#}");
        assert!(message.contains("Could not lock this profile's gateway owner"), "{message}");
        assert_eq!(
            std::fs::read_to_string(home.join("gateway-authority-epoch")).unwrap(),
            "7\n",
            "the last committed epoch stays readable while the lock cannot be taken"
        );
    }

    // Space returns: the same profile starts, advances its committed epoch and serves a new chat.
    std::fs::remove_dir(home.join("gateway-owner.lock")).unwrap();
    let owner = host.start_profile(config(&home, &provider)).await.unwrap();
    let client = connect(&owner).await;
    let identity = client.request("runtime.describe", json!({})).await.unwrap();
    assert_eq!(identity["authority_epoch"], json!(8));
    let sid = session(&client, "unrelated chat").await;
    let mut events = client.subscribe();
    client
        .request("prompt.submit", json!({"session_id":sid,"submission_id":"after-recovery","text":"say something"}))
        .await
        .unwrap();
    let (_, terminal) = wait_terminal(&mut events).await;
    assert_eq!(terminal["payload"]["status"], "complete", "{terminal}");

    // A second owner for the same profile must not displace the live one.
    let other = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let displaced = other.start_profile(config(&home, &provider)).await.unwrap_err();
    assert!(
        format!("{displaced:#}").contains("An owner is running for this profile"),
        "{displaced:#}"
    );
    let still = client.request("runtime.describe", json!({})).await.unwrap();
    assert_eq!(still["instance_id"], identity["instance_id"]);

    other.shutdown().await.unwrap();
    client.close();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_owner_whose_rename_lock_cannot_be_taken_names_the_lock_operation() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("alpha").unwrap().path;
    let provider = Provider::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();

    // The rename fence beside the profiles folder cannot be created, the way a full volume cannot
    // add its file: the path is a directory. Starting a named profile reports the lock operation
    // and the recovery for its cause.
    let renames = home.parent().unwrap().join(".gateway-profile-renames.lock");
    std::fs::create_dir(&renames).unwrap();
    let failed = host.start_profile(config(&home, &provider)).await.unwrap_err();
    let message = format!("{failed:#}");
    assert!(message.contains("Could not lock this profile's gateway owner"), "{message}");
    assert!(
        message.contains("Check that this profile's folder is writable.")
            || message.contains("Check this profile's storage access."),
        "{message}"
    );

    // Space returns: removing the blocked path lets the same profile start.
    std::fs::remove_dir(&renames).unwrap();
    let owner = host.start_profile(config(&home, &provider)).await.unwrap();
    owner.drain(Duration::from_secs(10)).await.unwrap();
    host.shutdown().await.unwrap();
}


#[tokio::test]
async fn a_full_store_blocks_an_admission_until_the_owner_recovers() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("alpha").unwrap().path;
    let sibling = profiles.create_profile("beta").unwrap().path;
    let provider = Provider::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let owner = host.start_profile(config(&home, &provider)).await.unwrap();
    let other = host.start_profile(config(&sibling, &provider)).await.unwrap();
    let client = connect(&owner).await;
    let sid = session(&client, "private fixture title").await;
    let db = database(&home);
    db.execute_batch(
        "CREATE TRIGGER full_store BEFORE INSERT ON receipts \
         BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;",
    )
    .unwrap();
    let refused = client
        .request("prompt.submit", json!({
            "session_id":sid, "submission_id":"private-submit", "text":"private prompt"
        }))
        .await
        .unwrap_err();
    assert_eq!(refused.reason(), Some("disk_full"), "{refused:?}");
    let reported = format!("{refused:?}");
    assert!(reported.contains("A prompt could not be saved. Free disk space on the profile volume."), "{reported}");
    for private in [
        "database or disk is full", "fixture-key", "private fixture title", "private prompt", "private-submit", &sid,
    ] {
        assert!(!reported.contains(private), "{reported}");
    }
    let status = owner.readiness().await.unwrap();
    assert_eq!(status["state"], "degraded", "{status}");
    assert_eq!(status["accepting_work"], true);
    let reason = status["reasons"].as_array().unwrap().iter()
        .find(|r| r["component"] == "storage" && r["code"] == "disk_full")
        .unwrap_or_else(|| panic!("missing blocked admission in {status}"));
    assert!(reason["message"].as_str().unwrap().contains("prompt"), "{status}");
    for private in [
        "database or disk is full", "fixture-key", "private fixture title", "private prompt", "private-submit", &sid,
    ] {
        assert!(!status.to_string().contains(private), "{status}");
    }

    let second = connect(&other).await;
    let second_id = session(&second, "unaffected").await;
    let mut second_events = second.subscribe();
    second
        .request("prompt.submit", json!({
            "session_id":second_id, "submission_id":"sibling", "text":"continue"
        }))
        .await
        .unwrap();
    let (_, complete) = wait_terminal(&mut second_events).await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    assert_eq!(other.readiness().await.unwrap()["state"], "ready");

    db.execute_batch("DROP TRIGGER full_store;").unwrap();
    let mut events = client.subscribe();
    client
        .request("prompt.submit", json!({
            "session_id":sid, "submission_id":"after-recovery", "text":"say something"
        }))
        .await
        .unwrap();
    let (_, terminal) = wait_terminal(&mut events).await;
    assert_eq!(terminal["payload"]["status"], "complete", "{terminal}");
    assert_eq!(owner.readiness().await.unwrap()["state"], "ready");
    assert_eq!(provider.requests(), 2, "the refused admission never reached the model");

    let rebuilt = client.request("session.search.rebuild", json!({})).await.unwrap();
    assert!(rebuilt["indexed_messages"].as_u64().unwrap() >= 1, "{rebuilt}");
    let found = client.request("session.search", json!({"query":"say","limit":20})).await.unwrap();
    assert!(
        found["hits"].as_array().unwrap().iter().any(|hit| hit["session_id"] == sid.as_str()),
        "{found}"
    );
    second.close();
    client.close();
    host.shutdown().await.unwrap();
}
