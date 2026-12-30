use axum::{Json, Router, body::Body, http::header, response::Response, routing::post};
use mercury_engine::{Config, settings::ProfileSettings};
use mercury_gateway::{GatewayConfig, GatewayHost, client::{ClientMessage, ClientOptions, GatewayClient}, owner::OwnerConnection};
use mercury_library::Library;
use serde_json::{Value, json};
use std::{net::SocketAddr, path::Path, time::Duration};
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle, time::{sleep, timeout}};

struct Provider {
    base_url: String,
    requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    task: JoinHandle<()>,
}

impl Provider {
    async fn start() -> Self {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            async fn complete(
                axum::extract::State(requests): axum::extract::State<Arc<AtomicUsize>>,
                Json(request): Json<Value>,
            ) -> Response {
                requests.fetch_add(1, Ordering::Relaxed);
                let messages = request["messages"].as_array().unwrap();
                let last = messages.last().unwrap();
                let body = if last["role"] == "tool" {
                    let result: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
                    assert_eq!(result["exit_code"], 0, "{result}");
                    assert!(result.to_string().contains("drain-fixture"), "{result}");
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Approved tool finished.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_owned()
                } else {
                    let call = json!({"index":0,"id":"drain_fixture_tool","function":{
                        "name":"terminal","arguments":json!({"command":"echo drain-fixture"}).to_string()
                    }});
                    format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":"tool_calls"}]}))
                };
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(body))
                    .unwrap()
            }

            axum::serve(
                listener,
                Router::new()
                    .route("/v1/chat/completions", post(complete))
                    .with_state(observed),
            )
            .await
            .unwrap();
        });
        Self { base_url: format!("http://{address}/v1"), requests, task }
    }

    fn config(&self) -> Config {
        Config { base_url: self.base_url.clone(), model: "drain-fixture".into(), ..Default::default() }
    }
}

impl Drop for Provider {
    fn drop(&mut self) { self.task.abort(); }
}

fn config(home: &Path, provider: &Provider) -> GatewayConfig {
    GatewayConfig::new(home, provider.config())
}

fn manual_approvals(home: &Path) {
    let mut changes = serde_json::Map::new();
    changes.insert("approval_mode".into(), json!("manual"));
    ProfileSettings::update(&Library::open(home).unwrap(), &changes).unwrap();
}

async fn ready(owner: &OwnerConnection) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let state = owner.readiness().await.unwrap();
            if state["state"] != "degraded" || state["reasons"][0]["code"] != "pending" {
                return state;
            }
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("readiness was not sampled")
}

async fn wait_event(events: &mut tokio::sync::broadcast::Receiver<ClientMessage>, kind: &str) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            if let ClientMessage::Event(event) = events.recv().await.unwrap() {
                if event["type"] == kind { return event; }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {kind}"))
}

async fn client(owner: &OwnerConnection) -> GatewayClient {
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    client
}

async fn session(client: &GatewayClient, title: &str) -> String {
    client.request("session.create", json!({"title":title,"source":"gui"})).await.unwrap()["session_id"]
        .as_str().unwrap().to_owned()
}

async fn approval(client: &GatewayClient, sid: &str, submission: &str) -> (Value, String) {
    let mut events = client.subscribe();
    let receipt = client.request("prompt.submit", json!({"session_id":sid,"submission_id":submission,"text":"run an approved terminal tool"})).await.unwrap();
    let prompt = wait_event(&mut events, "approval.request").await;
    (prompt, receipt["admission_id"].as_str().unwrap().to_owned())
}

async fn resolve(client: &GatewayClient, sid: &str, prompt: &Value) {
    client.request("approval.respond", json!({
        "session_id":sid,
        "prompt_id":prompt["payload"]["prompt_id"],
        "execution_generation":prompt["execution_generation"],
        "choice":"once"
    })).await.unwrap();
}

#[tokio::test]
async fn hosted_drain_accepts_old_approval_and_fences_new_work_per_profile() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let alpha_home = profiles.create_profile("alpha").unwrap().path;
    let beta_home = profiles.create_profile("beta").unwrap().path;
    manual_approvals(&alpha_home);
    manual_approvals(&beta_home);
    let provider = Provider::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let alpha = host.start_profile(config(&alpha_home, &provider)).await.unwrap();
    let beta = host.start_profile(config(&beta_home, &provider)).await.unwrap();

    let alpha_ready = ready(&alpha).await;
    let beta_ready = ready(&beta).await;
    assert_eq!(alpha_ready["state"], "ready", "{alpha_ready}");
    assert_eq!(beta_ready["state"], "ready", "{beta_ready}");
    assert_eq!(alpha_ready["accepting_work"], true);

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let health_url = format!("{}/health", alpha.api_base_url());
    let health = http.get(&health_url).send().await.unwrap();
    assert_eq!(health.status(), reqwest::StatusCode::OK);
    let body: Value = health.json().await.unwrap();
    assert_eq!(body["state"], "ready");
    assert!(body.get("reasons").is_none(), "public health must not expose private details: {body}");

    let alpha_client = client(&alpha).await;
    let beta_client = client(&beta).await;
    let alpha_session = session(&alpha_client, "alpha drain fixture").await;
    let beta_session = session(&beta_client, "beta remains available").await;
    let (pending, receipt_id) = approval(&alpha_client, &alpha_session, "pre-drain-work").await;

    let grace = alpha.begin_drain(Duration::from_secs(10)).await.unwrap();
    assert!(grace <= Duration::from_secs(10));
    let remaining = alpha.begin_drain(Duration::from_secs(60)).await.unwrap();
    assert!(remaining <= grace, "a repeated request must keep the original deadline");
    let draining = alpha.readiness().await.unwrap();
    assert_eq!(draining["state"], "draining", "{draining}");
    assert_eq!(draining["accepting_work"], false);
    let health = http.get(&health_url).send().await.unwrap();
    assert_eq!(health.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = health.json().await.unwrap();
    assert_eq!(body["state"], "draining");
    assert!(body.get("reasons").is_none(), "health exposed private drain details: {body}");

    // Replaying the admitted request remains safe and returns its original receipt.
    let retry = alpha_client.request("prompt.submit", json!({
        "session_id":alpha_session,"submission_id":"pre-drain-work","text":"run an approved terminal tool"
    })).await.unwrap();
    assert_eq!(retry["admission_id"], receipt_id);
    let refused = alpha_client.request("prompt.submit", json!({
        "session_id":alpha_session,"submission_id":"after-drain","text":"must not start"
    })).await.unwrap_err();
    assert_eq!(refused.reason(), Some("owner_draining"));

    let beta_health = http.get(format!("{}/health", beta.api_base_url())).send().await.unwrap();
    assert_eq!(beta_health.status(), reqwest::StatusCode::OK);
    assert_eq!(beta_health.json::<Value>().await.unwrap()["state"], "ready");
    let beta_receipt = beta_client.request("prompt.submit", json!({
        "session_id":beta_session,"submission_id":"beta-work","text":"beta remains accepting"
    })).await.unwrap();
    assert!(beta_receipt["admission_id"].as_str().is_some());

    let mut alpha_events = alpha_client.subscribe();
    resolve(&alpha_client, &alpha_session, &pending).await;
    let complete = wait_event(&mut alpha_events, "message.complete").await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    alpha.drain(Duration::from_secs(5)).await.unwrap();

    // The profile lock is released only after drain finishes, so a new owner can acquire it.
    let reopened = host.start_profile(config(&alpha_home, &provider)).await.unwrap();
    assert_eq!(ready(&reopened).await["state"], "ready");
    let beta_status = beta_client.request("runtime.describe", json!({})).await.unwrap();
    assert!(beta_status["profile_id"].as_str().is_some());

    alpha_client.close();
    beta_client.close();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn degraded_readiness_is_private_and_does_not_contact_provider() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let broken_home = profiles.create_profile("broken-provider").unwrap().path;
    let provider = Provider::start().await;
    let mut invalid = config(&broken_home, &provider);
    invalid.provider.base_url = "https://user:secret@provider.invalid/v1".into();
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let owner = host.start_profile(invalid).await.unwrap();

    let readiness = timeout(Duration::from_secs(10), async {
        loop {
            let value = owner.readiness().await.unwrap();
            if value["state"] == "degraded" && value["reasons"][0]["code"] != "pending" {
                break value;
            }
            sleep(Duration::from_millis(40)).await;
        }
    }).await.expect("degraded readiness was not sampled");
    assert_eq!(readiness["accepting_work"], true);
    assert!(readiness["reasons"].as_array().unwrap().iter().any(|reason| reason["code"] == "invalid_provider"));
    assert!(!readiness.to_string().contains("secret"));
    assert_eq!(provider.requests.load(std::sync::atomic::Ordering::Relaxed), 0, "readiness must not contact an inference provider");

    let response = reqwest::Client::builder().no_proxy().build().unwrap()
        .get(format!("{}/health", owner.api_base_url())).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let public: Value = response.json().await.unwrap();
    assert_eq!(public["state"], "degraded");
    assert!(public.get("reasons").is_none());
    assert!(!public.to_string().contains("secret"));
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn expired_grace_releases_lock_and_retry_keeps_the_original_receipt() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("deadline").unwrap().path;
    manual_approvals(&home);
    let provider = Provider::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let owner = host.start_profile(config(&home, &provider)).await.unwrap();
    assert_eq!(ready(&owner).await["state"], "ready");

    let original = client(&owner).await;
    let sid = session(&original, "deadline fallback").await;
    let (pending, receipt_id) = approval(&original, &sid, "recover-after-deadline").await;
    let started = tokio::time::Instant::now();
    owner.begin_drain(Duration::ZERO).await.unwrap();
    owner.drain(Duration::ZERO).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "zero grace did not impose a bounded fallback");
    original.close();

    let replacement = host.start_profile(config(&home, &provider)).await.unwrap();
    assert_eq!(ready(&replacement).await["state"], "ready");
    let recovered = client(&replacement).await;
    recovered.request("session.resume", json!({"session_id":sid})).await.unwrap();
    let retry = recovered.request("prompt.submit", json!({
        "session_id":sid,"submission_id":"recover-after-deadline","text":"run an approved terminal tool"
    })).await.unwrap();
    assert_eq!(retry["admission_id"], receipt_id);
    assert!(pending["payload"]["prompt_id"].as_str().is_some());
    assert_eq!(provider.requests.load(std::sync::atomic::Ordering::Relaxed), 1, "retry after deadline must not repeat model work");

    recovered.close();
    host.shutdown().await.unwrap();
}


async fn wait_state(owner: &OwnerConnection, wanted: &str) -> Value {
    timeout(Duration::from_secs(30), async {
        loop {
            let value = owner.readiness().await.unwrap();
            if value["state"] == wanted && value["reasons"][0]["code"] != "pending" {
                return value;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("readiness never reached {wanted}"))
}

async fn health_response(http: &reqwest::Client, owner: &OwnerConnection) -> (reqwest::StatusCode, Value) {
    let response = http.get(format!("{}/health", owner.api_base_url())).send().await.unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

#[tokio::test]
async fn an_unreadable_store_degrades_health_until_the_directory_is_restored() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("alpha").unwrap().path;
    let provider = Provider::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let owner = host.start_profile(config(&home, &provider)).await.unwrap();
    assert_eq!(wait_state(&owner, "ready").await["state"], "ready");
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let (status, body) = health_response(&http, &owner).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");

    let sessions = home.join("sessions");
    let parked = home.join("sessions.parked");
    std::fs::rename(&sessions, &parked).unwrap();
    let degraded = wait_state(&owner, "degraded").await;
    assert!(degraded["reasons"].as_array().unwrap().iter().any(|reason| {
        reason["component"] == "storage" && reason["code"] == "unavailable"
    }), "{degraded}");
    let (status, body) = health_response(&http, &owner).await;
    assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["state"], "degraded");
    assert!(body.get("reasons").is_none());

    std::fs::rename(&parked, &sessions).unwrap();
    assert_eq!(wait_state(&owner, "ready").await["state"], "ready");
    let (status, body) = health_response(&http, &owner).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_external_catalog_change_degrades_health_until_the_store_is_repaired() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("alpha").unwrap().path;
    let provider = Provider::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let owner = host.start_profile(config(&home, &provider)).await.unwrap();
    assert_eq!(wait_state(&owner, "ready").await["state"], "ready");
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    assert_eq!(health_response(&http, &owner).await.0, reqwest::StatusCode::OK);

    let db = rusqlite::Connection::open(home.join("mercury.db")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    let body: String = db
        .query_row("SELECT body FROM documents WHERE name = 'catalog'", [], |row| row.get(0))
        .unwrap();
    db.execute("UPDATE documents SET body = '{', revision = revision + 1 WHERE name = 'catalog'", [])
        .unwrap();
    let degraded = wait_state(&owner, "degraded").await;
    assert!(degraded["reasons"].as_array().unwrap().iter().any(|reason| {
        reason["component"] == "storage" && reason["code"] == "unavailable"
    }), "{degraded}");
    let (status, public) = health_response(&http, &owner).await;
    assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE, "{public}");
    assert_eq!(public["state"], "degraded");
    assert!(public.get("reasons").is_none());

    db.execute("UPDATE documents SET body = ?1, revision = revision + 1 WHERE name = 'catalog'", [&body])
        .unwrap();
    assert_eq!(wait_state(&owner, "ready").await["state"], "ready");
    assert_eq!(health_response(&http, &owner).await.0, reqwest::StatusCode::OK);
    drop(db);
    host.shutdown().await.unwrap();
}
