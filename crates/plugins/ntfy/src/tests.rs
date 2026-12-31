use crate::api::Auth;
use crate::delivery::{prepare, truncate};
use crate::{Role, Settings, valid_topic};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use flate2::{Compression, write::GzEncoder};
use futures_util::{StreamExt, stream};
use mercury_engine::plugins::{Installed, PluginProvenance, PluginSource, updates};
use mercury_gateway_core::{
    RunningGateway,
    messaging::{
        Adapter, DeliveryBody, DeliveryIntent, EnrollmentCredential, Message, PreparationFailure,
        Room, RoomKind,
        test_support::{Model, dispatch},
    },
};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    convert::Infallible,
    io::Write,
    path::Path as FsPath,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, sync::broadcast, task::JoinHandle};

const TOKEN: &str = "fixture-token";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum EchoMode {
    #[default]
    None,
    BeforeResponse,
    AfterResponse,
}

#[derive(Clone, Debug)]
struct Published {
    topic: String,
    body: String,
    markdown: bool,
    tags: Option<String>,
}

#[derive(Clone, Debug)]
struct StreamEvent {
    id: Option<String>,
    line: String,
}

struct Service {
    serial: u64,
    published: Vec<Published>,
    events: Vec<StreamEvent>,
    stream: broadcast::Sender<String>,
    subscribe_requests: Vec<(String, Option<String>, Option<String>)>,
    subscribe_status: Option<u16>,
    publish_status: Option<u16>,
    retry_after: Option<u64>,
    publish_pad_to: Option<usize>,
    subscribe_error_pad: Option<usize>,
    open_topic: Option<String>,
    echo_mode: EchoMode,
}

struct Fixture {
    origin: String,
    service: Arc<Mutex<Service>>,
    task: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let (stream, _) = broadcast::channel(64);
        let service = Arc::new(Mutex::new(Service {
            serial: 0,
            published: Vec::new(),
            events: Vec::new(),
            stream,
            subscribe_requests: Vec::new(),
            subscribe_status: None,
            publish_status: None,
            retry_after: None,
            publish_pad_to: None,
            subscribe_error_pad: None,
            open_topic: None,
            echo_mode: EchoMode::None,
        }));
        let app = Router::new()
            .route("/{topic}", post(publish))
            .route("/{topic}/json", get(subscribe))
            .with_state(service.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            origin,
            service,
            task,
        }
    }

    fn published(&self) -> Vec<Published> {
        self.service.lock().unwrap().published.clone()
    }

    fn take_published(&self) -> Vec<Published> {
        std::mem::take(&mut self.service.lock().unwrap().published)
    }

    fn subscribe_requests(&self) -> Vec<(String, Option<String>, Option<String>)> {
        self.service.lock().unwrap().subscribe_requests.clone()
    }

    fn set_subscribe_status(&self, status: Option<u16>) {
        self.service.lock().unwrap().subscribe_status = status;
    }

    fn set_publish_status(&self, status: Option<u16>) {
        self.service.lock().unwrap().publish_status = status;
    }

    fn set_retry_after(&self, seconds: Option<u64>) {
        self.service.lock().unwrap().retry_after = seconds;
    }

    fn set_publish_pad_to(&self, bytes: Option<usize>) {
        self.service.lock().unwrap().publish_pad_to = bytes;
    }

    fn set_subscribe_error_pad(&self, bytes: Option<usize>) {
        self.service.lock().unwrap().subscribe_error_pad = bytes;
    }

    fn set_open_topic(&self, topic: Option<&str>) {
        self.service.lock().unwrap().open_topic = topic.map(str::to_owned);
    }

    fn set_echo_mode(&self, mode: EchoMode) {
        self.service.lock().unwrap().echo_mode = mode;
    }

    fn push_message(&self, id: &str, topic: &str, message: &str, tags: Option<&str>) {
        send_event(&self.service, Some(id.to_owned()), topic, message, tags);
    }

    fn record_message(&self, id: &str, topic: &str, message: &str) {
        let line = message_line(Some(id), topic, message, None);
        self.service.lock().unwrap().events.push(StreamEvent {
            id: Some(id.to_owned()),
            line,
        });
    }

    fn broadcast_message(&self, id: &str, topic: &str, message: &str) {
        let line = message_line(Some(id), topic, message, None);
        let _ = self.service.lock().unwrap().stream.send(line);
    }

    fn push_raw(&self, line: &str) {
        send_raw(&self.service, line);
    }

    // A raw stream segment: no implicit newline, so a line can span reads.
    fn push_segment(&self, data: &str) {
        let line = data.to_owned();
        let mut service = self.service.lock().unwrap();
        service.events.push(StreamEvent {
            id: None,
            line: line.clone(),
        });
        let _ = service.stream.send(line);
    }
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        == Some(&format!("Bearer {TOKEN}"))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn message_line(id: Option<&str>, topic: &str, message: &str, tags: Option<&str>) -> String {
    let mut event = json!({
        "id": id,
        "time": now_secs(),
        "event": "message",
        "topic": topic,
        "message": message,
    });
    if let Some(tags) = tags {
        event["tags"] = json!(tags.split(',').collect::<Vec<_>>());
    }
    format!("{event}\n")
}

fn send_event(
    service: &Arc<Mutex<Service>>,
    id: Option<String>,
    topic: &str,
    message: &str,
    tags: Option<&str>,
) {
    let line = message_line(id.as_deref(), topic, message, tags);
    let mut service = service.lock().unwrap();
    service.events.push(StreamEvent {
        id,
        line: line.clone(),
    });
    let _ = service.stream.send(line);
}

fn send_raw(service: &Arc<Mutex<Service>>, line: &str) {
    let line = format!("{line}\n");
    let mut service = service.lock().unwrap();
    service.events.push(StreamEvent {
        id: None,
        line: line.clone(),
    });
    let _ = service.stream.send(line);
}

async fn publish(
    State(service): State<Arc<Mutex<Service>>>,
    AxumPath(topic): AxumPath<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let markdown = headers
        .get("x-markdown")
        .and_then(|value| value.to_str().ok())
        == Some("true");
    let tags = headers
        .get("x-tags")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let (id, status, echo_mode, retry_after, pad_to) = {
        let mut service = service.lock().unwrap();
        service.serial += 1;
        let id = format!("ntfy-msg-{}", service.serial);
        service.published.push(Published {
            topic: topic.clone(),
            body: body.clone(),
            markdown,
            tags: tags.clone(),
        });
        (
            id,
            service.publish_status,
            service.echo_mode,
            service.retry_after,
            service.publish_pad_to,
        )
    };
    if let Some(status) = status {
        let mut response =
            (StatusCode::from_u16(status).unwrap(), "publish failed").into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, seconds.to_string().parse().unwrap());
        }
        return response;
    }
    match echo_mode {
        EchoMode::None => {}
        EchoMode::BeforeResponse => {
            send_event(&service, Some(id.clone()), &topic, &body, tags.as_deref());
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        EchoMode::AfterResponse => {
            let service = service.clone();
            let id = id.clone();
            let topic = topic.clone();
            let body = body.clone();
            let tags = tags.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                send_event(&service, Some(id), &topic, &body, tags.as_deref());
            });
        }
    }
    let mut value = json!({"id": id, "topic": topic});
    if let Some(size) = pad_to {
        let overhead = value.to_string().len() + 9;
        if size > overhead {
            value["pad"] = json!("x".repeat(size - overhead));
        }
    }
    Json(value).into_response()
}

async fn subscribe(
    State(service): State<Arc<Mutex<Service>>>,
    AxumPath(topic): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let (status, receiver, replay, open_topic, retry_after, error_pad) = {
        let mut service = service.lock().unwrap();
        service.subscribe_requests.push((
            topic.clone(),
            query.get("poll").cloned(),
            query.get("since").cloned(),
        ));
        let status = service.subscribe_status;
        let receiver = service.stream.subscribe();
        let replay = if let Some(since) = query.get("since") {
            let mut found = false;
            let mut lines = Vec::new();
            for event in &service.events {
                if found {
                    lines.push(event.line.clone());
                } else if event.id.as_deref() == Some(since.as_str()) {
                    found = true;
                }
            }
            if found {
                lines
            } else {
                service
                    .events
                    .iter()
                    .map(|event| event.line.clone())
                    .collect()
            }
        } else {
            Vec::new()
        };
        let open_topic = service.open_topic.clone().unwrap_or_else(|| topic.clone());
        (
            status,
            receiver,
            replay,
            open_topic,
            service.retry_after,
            service.subscribe_error_pad,
        )
    };
    if let Some(status) = status {
        let mut body = "subscribe failed".to_owned();
        if let Some(pad) = error_pad {
            body.push_str(&"x".repeat(pad));
        }
        let mut response = (StatusCode::from_u16(status).unwrap(), body).into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, seconds.to_string().parse().unwrap());
        }
        return response;
    }
    let open = format!("{}\n", json!({"event":"open","topic":open_topic}));
    let initial =
        stream::once(async move { Ok::<_, Infallible>(Bytes::from(open)) }).chain(stream::iter(
            replay
                .into_iter()
                .map(|line| Ok::<_, Infallible>(Bytes::from(line))),
        ));
    let live = stream::unfold(receiver, |mut receiver| async move {
        match receiver.recv().await {
            Ok(line) => Some((Ok::<_, Infallible>(Bytes::from(line)), receiver)),
            Err(broadcast::error::RecvError::Lagged(_)) => {
                Some((Ok::<_, Infallible>(Bytes::new()), receiver))
            }
            Err(broadcast::error::RecvError::Closed) => None,
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .body(Body::from_stream(initial.chain(live)))
        .unwrap()
}

fn install_ntfy_package(root: &FsPath) {
    let row = json!([
        "ntfy",
        "Fixture",
        "platform",
        "https://example.test/ntfy",
        "ntfy",
        "https://example.test/fixtures/plugins",
        "a".repeat(40),
        "ntfy",
        [],
        false
    ]);
    let catalog = serde_json::to_vec(&vec![row]).unwrap();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&catalog).unwrap();
    let gz = encoder.finish().unwrap();
    std::fs::create_dir_all(root.join("plugins")).unwrap();
    std::fs::write(root.join("plugins/catalog.json.gz"), gz).unwrap();
    let rows = updates::catalog_for_review(root).unwrap();
    let row = rows.into_iter().find(|row| row.name == "ntfy").unwrap();
    let source = PluginSource::from_catalog(&row.entry).unwrap();
    let checkout = root.join("plugins/ntfy");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(
        checkout.join("plugin.json"),
        serde_json::to_vec(&json!({
            "name": "ntfy",
            "version": "1.0.0",
            "description": "Fixture"
        }))
        .unwrap(),
    )
    .unwrap();
    let provenance = PluginProvenance::capture(source, &checkout, &[], None).unwrap();
    let installed = Installed {
        name: "ntfy".into(),
        title: "ntfy".into(),
        version: "1.0.0".into(),
        description: "Fixture".into(),
        sha: row.entry.sha,
        enabled: true,
        servers: vec![],
        skills: vec![],
        revision: 0,
        python_package_generation: None,
        provenance: Some(provenance),
    };
    std::fs::write(
        root.join("plugins/installed.json"),
        serde_json::to_vec_pretty(&vec![installed]).unwrap(),
    )
    .unwrap();
}

fn model() -> impl std::future::Future<Output = Model> {
    async { Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER) }
}

async fn configure_and_enroll(gateway: &RunningGateway, name: &str, settings: Value) {
    dispatch(
        gateway,
        "messaging.profile.ntfy.create",
        &json!({"name": name, "settings": settings}),
        true,
    )
    .await
    .unwrap();
    let lease = gateway
        .begin_adapter_enrollment(name, Duration::from_secs(60))
        .await
        .unwrap();
    gateway
        .complete_adapter_enrollment(
            name,
            &lease.id,
            EnrollmentCredential::new(TOKEN.into()).unwrap(),
        )
        .await
        .unwrap();
}

async fn wait_status(gateway: &RunningGateway, predicate: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = gateway.messaging_status().await.unwrap();
            if predicate(&status) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("ntfy gateway status condition")
}

async fn wait_requests(model: &Model, count: usize) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while model.requests().len() < count {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("ntfy model requests");
}

async fn wait_published(fixture: &Fixture, count: usize) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while fixture.published().len() < count {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("ntfy fixture publishes");
}

async fn wait_subscribe_since(fixture: &Fixture, count: usize, since: &str) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let requests = fixture.subscribe_requests();
            if requests.len() >= count && requests[count - 1].2.as_deref() == Some(since) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("ntfy subscribe resumed from committed checkpoint");
}

fn committed_checkpoint(root: &FsPath) -> String {
    let db = mercury_engine::db::open(root).unwrap();
    db.query_row("SELECT value FROM messaging_checkpoints", [], |row| {
        row.get(0)
    })
    .unwrap()
}

fn commit_checkpoint(root: &FsPath, checkpoint: &str) {
    let db = mercury_engine::db::open(root).unwrap();
    assert_eq!(
        db.execute("UPDATE messaging_checkpoints SET value = ?1", [checkpoint],)
            .unwrap(),
        1
    );
}

fn suppressed_reason(root: &FsPath, suffix: &str) -> Option<String> {
    let db = mercury_engine::db::open(root).unwrap();
    db.query_row(
        "SELECT reason FROM messaging_ntfy_suppressed WHERE event LIKE ?1",
        [format!("%:{suffix}")],
        |row| row.get(0),
    )
    .optional()
    .unwrap()
}

fn input_row<'a>(status: &'a Value, suffix: &str) -> Option<&'a Value> {
    status["input"]
        .as_array()?
        .iter()
        .find(|row| row["id"].as_str().is_some_and(|id| id.ends_with(suffix)))
}

async fn wait_input_state(gateway: &RunningGateway, suffix: &str, state: &str) -> Value {
    wait_status(gateway, |status| {
        input_row(status, suffix).is_some_and(|row| row["state"] == state)
    })
    .await
}

fn bidirectional_settings(
    fixture: &Fixture,
    inbound: &str,
    publish: &str,
    users: &[&str],
) -> Value {
    json!({
        "role": "bidirectional",
        "endpoint": fixture.origin,
        "inbound_topic": inbound,
        "publish_topic": publish,
        "access": {"users": users, "direct_tools": true}
    })
}

fn publish_only_settings(fixture: &Fixture, topic: &str) -> Value {
    json!({
        "role": "publish_only",
        "endpoint": fixture.origin,
        "publish_topic": topic,
        "markdown": true,
        "max_bytes": 256,
        "access": {"users": [topic]}
    })
}

#[test]
fn topics_are_bounded_to_ntfy_names() {
    assert!(valid_topic("alerts"));
    assert!(valid_topic("mercury-7d4f9c8b_2026"));
    assert!(!valid_topic(""));
    assert!(!valid_topic("two words"));
    assert!(!valid_topic("../escape"));
    assert!(!valid_topic(&"a".repeat(65)));
}

#[test]
fn truncation_is_unicode_safe_and_bounded() {
    let text = "🪐".repeat(10);
    let cut = truncate(&text, 20);
    assert!(cut.len() <= 20);
    assert!(cut.ends_with("\n[truncated]"));
    assert!(cut.is_char_boundary(cut.len()));
    assert_eq!(truncate("short", 20), "short");
    // Exactly max_bytes stays whole; one byte over drops to a boundary cut.
    assert_eq!(truncate("abc", 3), "abc");
    assert_eq!(truncate("abcd", 3), "abc");
    // max_bytes at the suffix length never appends the suffix.
    assert_eq!(truncate(&"a".repeat(20), 12), "a".repeat(12));
    assert_eq!(truncate(&"a".repeat(20), 13), "a
[truncated]");
    assert_eq!(truncate(&"a".repeat(20), 15), "aaa
[truncated]");
    assert_eq!(truncate("🪐🪐🪐", 8), "🪐🪐");
    assert_eq!(truncate("🪐🪐🪐", 7), "🪐");
}

#[test]
fn credentials_choose_bearer_or_basic_and_strip_whitespace() {
    assert_eq!(
        Auth::parse("  tk_fixture  ").unwrap(),
        Auth::Bearer("Bearer tk_fixture".into())
    );
    assert_eq!(
        Auth::parse("user:pass").unwrap(),
        Auth::Basic("Basic dXNlcjpwYXNz".into())
    );
    assert!(Auth::parse("").is_err());
    assert!(Auth::parse("user:").is_err());
    assert!(Auth::parse("bad\nvalue").is_err());
}

#[test]
fn settings_require_explicit_roles_and_valid_endpoints() {
    let base = json!({
        "role": "bidirectional",
        "endpoint": "https://ntfy.example/ntfy",
        "inbound_topic": "in",
        "publish_topic": "out",
        "access": {"users": ["in"]}
    });
    let settings: Settings = serde_json::from_value(base.clone()).unwrap();
    assert!(settings.validate().is_ok());
    assert_eq!(
        settings.endpoint_url().unwrap().as_str(),
        "https://ntfy.example/ntfy"
    );

    let mut publish_only = base.clone();
    publish_only["role"] = json!("publish_only");
    publish_only
        .as_object_mut()
        .unwrap()
        .remove("inbound_topic");
    let settings: Settings = serde_json::from_value(publish_only).unwrap();
    assert!(settings.validate().is_ok());

    let mut missing_role = base.clone();
    missing_role.as_object_mut().unwrap().remove("role");
    assert!(serde_json::from_value::<Settings>(missing_role).is_err());

    let mut plaintext = base.clone();
    plaintext["endpoint"] = json!("http://ntfy.example");
    assert!(
        serde_json::from_value::<Settings>(plaintext)
            .unwrap()
            .validate()
            .is_err()
    );

    let mut query = base.clone();
    query["endpoint"] = json!("https://ntfy.example/ntfy?x=1");
    assert!(
        serde_json::from_value::<Settings>(query)
            .unwrap()
            .validate()
            .is_err()
    );

    let mut bad_topic = base;
    bad_topic["inbound_topic"] = json!("../escape");
    assert!(
        serde_json::from_value::<Settings>(bad_topic)
            .unwrap()
            .validate()
            .is_err()
    );
}

#[test]
fn roles_serialize_explicitly() {
    assert_eq!(
        serde_json::to_value(Role::Bidirectional).unwrap(),
        json!("bidirectional")
    );
    assert_eq!(
        serde_json::to_value(Role::PublishOnly).unwrap(),
        json!("publish_only")
    );
}

#[test]
fn preparation_rejects_unapproved_rooms_and_edits() {
    let settings: Settings = serde_json::from_value(json!({
        "role": "bidirectional",
        "endpoint": "https://ntfy.example",
        "inbound_topic": "in",
        "publish_topic": "out",
        "access": {"users": ["in"]}
    }))
    .unwrap();
    let intent = |chat: &str, kind: RoomKind, body: DeliveryBody| DeliveryIntent {
        id: "intent".into(),
        room: Room {
            kind,
            chat: chat.into(),
            thread: None,
        },
        reply_anchor: None,
        edit_target: None,
        body,
    };
    let reply = || DeliveryBody::Reply(Message::text("hello"));
    assert!(prepare(&settings, &intent("in", RoomKind::Direct, reply())).is_ok());
    assert!(prepare(&settings, &intent("out", RoomKind::Direct, reply())).is_ok());
    // Threads are not sendable even on a direct room in a mapped topic.
    let mut threaded = intent("in", RoomKind::Direct, reply());
    threaded.room.thread = Some("thread-1".into());
    assert!(matches!(
        prepare(&settings, &threaded),
        Err(PreparationFailure::Rejected)
    ));
    assert!(matches!(
        prepare(&settings, &intent("other", RoomKind::Direct, reply())),
        Err(PreparationFailure::Rejected)
    ));
    assert!(matches!(
        prepare(&settings, &intent("in", RoomKind::Group, reply())),
        Err(PreparationFailure::Rejected)
    ));
    assert!(matches!(
        prepare(
            &settings,
            &intent(
                "in",
                RoomKind::Direct,
                DeliveryBody::Progress {
                    text: "progress".into(),
                    reply_id: "reply".into(),
                }
            )
        ),
        Err(PreparationFailure::Unsupported)
    ));
}

#[test]
fn settings_require_an_enabled_trusted_ntfy_package() {
    let root = tempfile::tempdir().unwrap();
    let settings = json!({
        "role": "publish_only",
        "endpoint": "https://ntfy.example",
        "publish_topic": "alerts"
    });
    assert!(crate::configure(root.path(), settings.clone()).is_err());
    install_ntfy_package(root.path());
    assert!(crate::configure(root.path(), settings.clone()).is_ok());
    let installed_path = root.path().join("plugins/installed.json");
    let mut installed: Vec<Installed> =
        serde_json::from_slice(&std::fs::read(&installed_path).unwrap()).unwrap();
    installed[0].enabled = false;
    std::fs::write(&installed_path, serde_json::to_vec(&installed).unwrap()).unwrap();
    assert!(crate::configure(root.path(), settings.clone()).is_err());
    installed[0].enabled = true;
    std::fs::write(&installed_path, serde_json::to_vec(&installed).unwrap()).unwrap();
    std::fs::write(
        root.path().join("plugins/ntfy/plugin.json"),
        serde_json::to_vec(&json!({
            "name": "ntfy",
            "version": "1.0.0",
            "description": "Tampered"
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(crate::configure(root.path(), settings).is_err());
}

#[test]
fn settings_require_an_ntfy_catalog_row() {
    let root = tempfile::tempdir().unwrap();
    let row = json!([
        "qqbot",
        "Fixture",
        "platform",
        "https://example.test/qqbot",
        "qqbot",
        "https://example.test/fixtures/plugins",
        "b".repeat(40),
        "qqbot",
        [],
        false
    ]);
    let catalog = serde_json::to_vec(&vec![row]).unwrap();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&catalog).unwrap();
    std::fs::create_dir_all(root.path().join("plugins")).unwrap();
    std::fs::write(
        root.path().join("plugins/catalog.json.gz"),
        encoder.finish().unwrap(),
    )
    .unwrap();
    let settings = json!({
        "role": "publish_only",
        "endpoint": "https://ntfy.example",
        "publish_topic": "alerts"
    });
    assert!(crate::configure(root.path(), settings).is_err());
}

#[tokio::test]
async fn publish_only_home_delivery_uses_no_stream_and_formats_markdown() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-publish",
        publish_only_settings(&fixture, "alerts"),
    )
    .await;
    let status = wait_status(&gateway, |status| {
        status["verification"]["ntfy-publish"]["home_route"].is_string()
    })
    .await;
    assert_eq!(
        status["verification"]["ntfy-publish"]["role"],
        "publish_only"
    );
    assert_eq!(
        status["verification"]["ntfy-publish"]["package_version"],
        "1.0.0"
    );
    assert!(status["verification"]["ntfy-publish"]["read_ready"].is_null());
    assert!(fixture.subscribe_requests().is_empty());
    let route = status["verification"]["ntfy-publish"]["home_route"]
        .as_str()
        .unwrap()
        .to_owned();
    let text = format!("{}🪐", "markdown **bold** ".repeat(40));
    dispatch(
        &gateway,
        "messaging.send",
        &json!({"route": route, "request_id": "ntfy-home-1", "text": text}),
        true,
    )
    .await
    .unwrap();
    wait_published(&fixture, 1).await;
    let sent = fixture.take_published().remove(0);
    assert_eq!(sent.topic, "alerts");
    assert!(sent.markdown);
    assert!(sent.body.len() <= 256);
    assert!(sent.body.ends_with("\n[truncated]"));
    assert!(sent.body.is_char_boundary(sent.body.len()));
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-publish"]["publish_ready"] == true
    })
    .await;
    assert!(fixture.subscribe_requests().is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn publish_only_requires_a_verified_home_destination() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = json!({
        "role": "publish_only",
        "endpoint": fixture.origin,
        "publish_topic": "alerts",
        "access": {"scope": {"denied_destinations": ["alerts"]}}
    });
    configure_and_enroll(&gateway, "ntfy-denied", settings).await;
    let status = wait_status(&gateway, |status| {
        status["verification"]["ntfy-denied"]["error"] == "home_unverified"
    })
    .await;
    assert!(status["verification"]["ntfy-denied"]["home_route"].is_null());
    assert!(fixture.subscribe_requests().is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn publish_only_uncertain_publish_holds_the_effect() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    fixture.set_publish_status(Some(500));
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-uncertain",
        publish_only_settings(&fixture, "alerts"),
    )
    .await;
    let status = wait_status(&gateway, |status| {
        status["verification"]["ntfy-uncertain"]["home_route"].is_string()
    })
    .await;
    let route = status["verification"]["ntfy-uncertain"]["home_route"]
        .as_str()
        .unwrap()
        .to_owned();
    let delivery = dispatch(
        &gateway,
        "messaging.send",
        &json!({"route": route, "request_id": "ntfy-uncertain-1", "text": "hold me"}),
        true,
    )
    .await
    .unwrap();
    let id = delivery["delivery_id"].as_str().unwrap().to_owned();
    wait_status(&gateway, |status| {
        status["deliveries"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["id"] == id && (row["state"] == "uncertain" || row["part_state"] == "uncertain")
            })
        })
    })
    .await;
    assert_eq!(fixture.published().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn bidirectional_inbound_admission_and_distinct_publish_topic() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-two-way",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-two-way"]["read_ready"] == true
    })
    .await;
    let requests = fixture.subscribe_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "in");
    assert_eq!(requests[0].1.as_deref(), Some("false"));
    assert_eq!(requests[0].2, None);

    fixture.push_message("m1", "in", "hello", None);
    wait_requests(&model, 1).await;
    wait_published(&fixture, 1).await;
    let sent = fixture.take_published().remove(0);
    assert_eq!(sent.topic, "out");
    assert_eq!(sent.body, "answer hello");
    assert!(!sent.markdown);
    let request = model.requests().remove(0);
    assert_eq!(
        request["messages"].as_array().unwrap().last().unwrap()["content"],
        "hello"
    );
    wait_input_state(&gateway, ":m1", "done").await;

    fixture.push_message("m2", "in", "second", None);
    wait_requests(&model, 2).await;
    wait_published(&fixture, 1).await;
    assert_eq!(fixture.take_published().remove(0).topic, "out");
    wait_input_state(&gateway, ":m2", "done").await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn bidirectional_refuses_disallowed_topic_and_claimed_identity() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-denied",
        bidirectional_settings(&fixture, "in", "out", &["alice"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-denied"]["read_ready"] == true
    })
    .await;
    fixture.push_message("denied-1", "in", "hello", None);
    wait_input_state(&gateway, ":denied-1", "refused").await;
    fixture.push_message("denied-2", "in", "hello", Some("alice"));
    wait_input_state(&gateway, ":denied-2", "refused").await;
    assert!(model.requests().is_empty());
    assert!(fixture.published().is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn bidirectional_shared_actor_cannot_use_operator_commands() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = bidirectional_settings(&fixture, "in", "out", &["in"]);
    settings["access"]["operators"] = json!(["in"]);
    configure_and_enroll(&gateway, "ntfy-shared", settings).await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-shared"]["read_ready"] == true
    })
    .await;
    fixture.push_message("cmd-1", "in", "/new", None);
    wait_input_state(&gateway, ":cmd-1", "refused").await;
    fixture.push_message("cmd-2", "in", "/status", None);
    wait_input_state(&gateway, ":cmd-2", "done").await;
    assert!(model.requests().is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn bidirectional_replay_dedup_across_restart() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-replay",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-replay"]["read_ready"] == true
    })
    .await;
    fixture.push_message("m1", "in", "hello", None);
    wait_requests(&model, 1).await;
    wait_published(&fixture, 1).await;
    wait_input_state(&gateway, ":m1", "done").await;
    gateway.shutdown().await.unwrap();

    fixture.push_message("m2", "in", "after restart", None);
    let resumed = model.gateway(root.path(), vec![]).await;
    wait_status(&resumed, |status| {
        status["verification"]["ntfy-replay"]["read_ready"] == true
    })
    .await;
    wait_requests(&model, 2).await;
    wait_published(&fixture, 1).await;
    wait_status(&resumed, |status| {
        status["deliveries"]
            .as_array()
            .is_some_and(|rows| rows.iter().filter(|row| row["state"] == "sent").count() >= 2)
    })
    .await;
    fixture.take_published();
    let requests = fixture.subscribe_requests();
    assert!(requests.len() >= 2);
    assert_eq!(requests.last().unwrap().2.as_deref(), Some("m1"));
    wait_input_state(&resumed, ":m2", "done").await;

    fixture.push_message("m2", "in", "after restart", None);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(model.requests().len(), 2);
    assert!(fixture.published().is_empty());

    fixture.push_message("m3", "in", "third", None);
    wait_requests(&model, 3).await;
    wait_published(&fixture, 1).await;
    wait_input_state(&resumed, ":m3", "done").await;
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_writer_resumes_from_committed_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-stale",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-stale"]["read_ready"] == true
    })
    .await;
    fixture.push_message("m1", "in", "hello", None);
    wait_requests(&model, 1).await;
    wait_published(&fixture, 1).await;
    wait_input_state(&gateway, ":m1", "done").await;

    let newer = json!({"id": "m2", "time": now_secs()}).to_string();
    fixture.record_message("m2", "in", "newer");
    commit_checkpoint(root.path(), &newer);
    fixture.broadcast_message("stale-1", "in", "stale");
    wait_subscribe_since(&fixture, 2, "m2").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(committed_checkpoint(root.path()), newer);
    let status = gateway.messaging_status().await.unwrap();
    assert!(input_row(&status, ":stale-1").is_none());
    assert_eq!(model.requests().len(), 1);
    assert_eq!(fixture.published().len(), 1);

    fixture.push_message("m3", "in", "third", None);
    wait_requests(&model, 2).await;
    wait_published(&fixture, 2).await;
    wait_input_state(&gateway, ":m3", "done").await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_suppressed_writer_resumes_from_committed_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-stale-suppressed",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-stale-suppressed"]["read_ready"] == true
    })
    .await;
    fixture.push_message("m1", "in", "hello", None);
    wait_requests(&model, 1).await;
    wait_published(&fixture, 1).await;
    wait_input_state(&gateway, ":m1", "done").await;

    let newer = json!({"id": "m2", "time": now_secs()}).to_string();
    fixture.record_message("m2", "in", "newer");
    commit_checkpoint(root.path(), &newer);
    fixture.broadcast_message("stale-empty", "in", "   ");
    wait_subscribe_since(&fixture, 2, "m2").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(committed_checkpoint(root.path()), newer);
    assert_eq!(
        suppressed_reason(root.path(), "stale-empty").as_deref(),
        Some("empty_message")
    );
    let status = gateway.messaging_status().await.unwrap();
    assert!(input_row(&status, ":stale-empty").is_none());
    assert_eq!(model.requests().len(), 1);
    assert_eq!(fixture.published().len(), 1);

    fixture.push_message("m3", "in", "third", None);
    wait_requests(&model, 2).await;
    wait_published(&fixture, 2).await;
    wait_input_state(&gateway, ":m3", "done").await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn bidirectional_same_topic_echo_is_suppressed_before_and_after_response() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-echo",
        bidirectional_settings(&fixture, "same", "same", &["same"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-echo"]["read_ready"] == true
    })
    .await;

    fixture.set_echo_mode(EchoMode::BeforeResponse);
    fixture.push_message("m1", "same", "hello", None);
    wait_requests(&model, 1).await;
    wait_published(&fixture, 1).await;
    let mut published = fixture.published();
    let first = published.remove(0);
    assert!(
        first
            .tags
            .as_deref()
            .is_some_and(|tags| tags.starts_with("mercury-echo-"))
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(model.requests().len(), 1);
    assert_eq!(fixture.published().len(), 1);
    let status = gateway.messaging_status().await.unwrap();
    assert!(input_row(&status, ":ntfy-msg-1").is_none());

    fixture.set_echo_mode(EchoMode::AfterResponse);
    fixture.push_message("m2", "same", "second", None);
    wait_requests(&model, 2).await;
    wait_published(&fixture, 2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(model.requests().len(), 2);
    assert_eq!(fixture.published().len(), 2);
    let status = gateway.messaging_status().await.unwrap();
    assert!(input_row(&status, ":ntfy-msg-2").is_none());

    fixture.set_echo_mode(EchoMode::None);
    fixture.push_message("m3", "same", "third", None);
    wait_requests(&model, 3).await;
    wait_published(&fixture, 3).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(model.requests().len(), 3);
    assert_eq!(fixture.published().len(), 3);

    fixture.push_message("fresh-1", "same", "third", None);
    wait_requests(&model, 4).await;
    wait_published(&fixture, 4).await;
    wait_input_state(&gateway, ":fresh-1", "done").await;

    fixture.push_message(
        "forged-1",
        "same",
        "forged",
        Some("mercury-echo-0123456789abcdef0123456789abcdef"),
    );
    wait_requests(&model, 5).await;
    wait_published(&fixture, 5).await;
    wait_input_state(&gateway, ":forged-1", "done").await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn bidirectional_ignores_foreign_malformed_and_empty_messages() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-filter",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-filter"]["read_ready"] == true
    })
    .await;
    fixture.push_message("foreign-1", "other", "hello", None);
    fixture.push_raw("not json");
    fixture.push_message("empty-1", "in", "   ", None);
    fixture.push_raw(r#"{"id":"no-topic-1","event":"message","message":"hello"}"#);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(model.requests().is_empty());
    assert!(fixture.published().is_empty());
    let status = gateway.messaging_status().await.unwrap();
    assert!(input_row(&status, ":foreign-1").is_none());
    assert!(input_row(&status, ":empty-1").is_none());
    assert!(input_row(&status, ":no-topic-1").is_none());

    fixture.push_message("valid-1", "in", "hello", None);
    wait_requests(&model, 1).await;
    wait_published(&fixture, 1).await;
    wait_input_state(&gateway, ":valid-1", "done").await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn bidirectional_configuration_errors_are_terminal() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    fixture.set_subscribe_status(Some(401));
    configure_and_enroll(
        &gateway,
        "ntfy-401",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    let status = wait_status(&gateway, |status| {
        status["verification"]["ntfy-401"]["error"] == "unauthorized"
    })
    .await;
    assert_eq!(status["verification"]["ntfy-401"]["read_ready"], false);

    fixture.set_subscribe_status(Some(404));
    configure_and_enroll(
        &gateway,
        "ntfy-404",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-404"]["error"] == "topic_not_found"
    })
    .await;

    fixture.set_subscribe_status(None);
    fixture.set_open_topic(Some("wrong"));
    configure_and_enroll(
        &gateway,
        "ntfy-mismatch",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-mismatch"]["error"] == "topic_mismatch"
    })
    .await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn disabling_adapter_stops_input() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-disable",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-disable"]["read_ready"] == true
    })
    .await;
    fixture.push_message("m1", "in", "hello", None);
    wait_requests(&model, 1).await;
    wait_published(&fixture, 1).await;
    fixture.take_published();
    gateway.enable_adapter("ntfy-disable", false).await.unwrap();
    fixture.push_message("m2", "in", "disabled", None);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(model.requests().len(), 1);
    assert!(fixture.published().is_empty());
    gateway.shutdown().await.unwrap();
}

#[test]
fn scope_keys_are_deterministic_hex_and_input_dependent() {
    let key = crate::scope_key(&["alpha", "beta"]);
    assert_eq!(key.len(), 16);
    assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(key, crate::scope_key(&["alpha", "beta"]));
    assert_ne!(key, crate::scope_key(&["alpha", "gamma"]));
    // Parts are length-separated: ("ab","c") and ("a","bc") must differ.
    assert_ne!(
        crate::scope_key(&["ab", "c"]),
        crate::scope_key(&["a", "bc"])
    );
}

#[test]
fn connection_keys_and_topic_scopes_track_the_endpoint_and_topics() {
    let make = |inbound: &str, publish: &str| {
        serde_json::from_value::<Settings>(json!({
            "role": "bidirectional",
            "endpoint": "https://ntfy.example",
            "inbound_topic": inbound,
            "publish_topic": publish
        }))
        .unwrap()
    };
    let a = make("in-a", "out-a");
    let b = make("in-b", "out-a");
    let key = a.connection_key();
    assert_eq!(key.len(), 16);
    assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(key, a.connection_key());
    assert_ne!(key, b.connection_key());
    let publish_only = serde_json::from_value::<Settings>(json!({
        "role": "publish_only",
        "endpoint": "https://ntfy.example",
        "publish_topic": "out-a"
    }))
    .unwrap();
    assert_ne!(key, publish_only.connection_key());
    assert_eq!(a.topic_scope("in-a").len(), 16);
    assert_ne!(a.topic_scope("in-a"), a.topic_scope("out-a"));
}

#[test]
fn endpoint_urls_require_https_or_an_explicit_loopback_port() {
    let endpoint_url = |endpoint: &str| {
        serde_json::from_value::<Settings>(json!({
            "role": "publish_only",
            "endpoint": endpoint,
            "publish_topic": "alerts"
        }))
        .unwrap()
        .endpoint_url()
    };
    assert!(endpoint_url("https://ntfy.example").is_ok());
    assert!(endpoint_url("http://localhost:8080").is_ok());
    assert!(endpoint_url("http://127.0.0.1:8080/base/path").is_ok());
    // Plain http only survives with an explicit loopback port.
    assert!(endpoint_url("http://localhost").is_err());
    assert!(endpoint_url("http://ntfy.example").is_err());
    assert!(endpoint_url("http://ntfy.example:8080").is_err());
    // Credentials, query, and fragments are never allowed.
    assert!(endpoint_url("https://user@ntfy.example").is_err());
    assert!(endpoint_url("https://user:pass@ntfy.example").is_err());
    assert!(endpoint_url("https://ntfy.example/?x=1").is_err());
    assert!(endpoint_url("https://ntfy.example/#frag").is_err());
    // The path must be single-quoted plain text within bounds.
    assert!(endpoint_url("https://ntfy.example/a%20b").is_err());
    assert!(endpoint_url("https://ntfy.example/a//b").is_err());
    let long = format!("https://ntfy.example/{}", "a".repeat(513));
    assert!(endpoint_url(&long).is_err());
    assert_eq!(
        endpoint_url("https://ntfy.example/base/").unwrap().path(),
        "/base"
    );
}

#[test]
fn credential_replacement_tracks_connection_relevant_fields() {
    let base = json!({
        "role": "publish_only",
        "endpoint": "https://ntfy.example",
        "publish_topic": "alerts",
        "max_bytes": 512
    });
    assert!(!crate::replace_credential(&base, &base));
    for key in ["endpoint", "inbound_topic", "publish_topic", "role", "ca_cert"] {
        let mut changed = base.clone();
        changed[key] = json!("different");
        assert!(crate::replace_credential(&base, &changed), "{key}");
    }
    let mut unrelated = base.clone();
    unrelated["max_bytes"] = json!(4096);
    assert!(!crate::replace_credential(&base, &unrelated));
}

#[test]
fn auth_enforces_secret_bounds() {
    assert!(Auth::parse(&"t".repeat(4096)).is_ok());
    assert!(matches!(
        Auth::parse(&"t".repeat(4097)),
        Err(crate::ApiError::Credentials)
    ));
    assert!(matches!(
        Auth::parse("   "),
        Err(crate::ApiError::Credentials)
    ));
    assert!(matches!(
        Auth::parse("bad\ntoken"),
        Err(crate::ApiError::Credentials)
    ));
    assert!(matches!(
        Auth::parse("user:"),
        Err(crate::ApiError::Credentials)
    ));
    assert!(matches!(
        Auth::parse(":pass"),
        Err(crate::ApiError::Credentials)
    ));
    assert!(matches!(
        Auth::parse("user:pass").unwrap(),
        Auth::Basic(_)
    ));
    assert!(matches!(Auth::parse("token").unwrap(), Auth::Bearer(_)));
    assert!(Auth::parse("user:pass").unwrap().is_basic());
    assert!(!Auth::parse("token").unwrap().is_basic());
}

#[test]
fn basic_credentials_require_an_https_endpoint() {
    let https = reqwest::Url::parse("https://ntfy.example").unwrap();
    let http = reqwest::Url::parse("http://127.0.0.1:8080").unwrap();
    assert!(crate::api::Api::new(https.clone(), "user:pass", None).is_ok());
    assert!(matches!(
        crate::api::Api::new(http.clone(), "user:pass", None),
        Err(crate::ApiError::Configuration)
    ));
    assert!(crate::api::Api::new(http, "bearer-token", None).is_ok());
}

#[test]
fn adapter_reports_transport_readiness_installation_and_descriptor() {
    let settings = |role: &str| {
        serde_json::from_value::<Settings>(json!({
            "role": role,
            "endpoint": "https://ntfy.example",
            "inbound_topic": "in",
            "publish_topic": "out"
        }))
        .unwrap()
    };
    let adapter = |role: &str| {
        let api = crate::api::Api::new(
            reqwest::Url::parse("https://ntfy.example").unwrap(),
            "token",
            None,
        )
        .unwrap();
        crate::Ntfy(Arc::new(crate::Connection {
            api,
            settings: settings(role),
            status: Arc::new(Mutex::new(json!({}))),
        }))
    };
    assert!(adapter("publish_only").initial_transport_ready());
    assert!(!adapter("bidirectional").initial_transport_ready());
    let installation = adapter("bidirectional").verified_installation().unwrap();
    assert_eq!(installation.origin.as_deref(), Some("https://ntfy.example"));
    assert!(installation.installation.starts_with("ntfy:"));

    let factory = crate::Factory {
        settings: settings("bidirectional"),
        status: Arc::new(Mutex::new(json!({}))),
    };
    let descriptor = mercury_gateway_core::messaging::AdapterFactory::descriptor(&factory);
    assert_eq!(descriptor.platform, "ntfy");
}

#[test]
fn default_endpoint_is_the_public_ntfy_service() {
    let settings: Settings = serde_json::from_value(json!({
        "role": "publish_only",
        "publish_topic": "alerts"
    }))
    .unwrap();
    assert_eq!(settings.endpoint, "https://ntfy.sh");
    assert!(settings.endpoint_url().is_ok());
}

/// ntfy senders are shared actors, so every requester command is refused by
/// authority — which is exactly what distinguishes a parsed command (refused)
/// from a text that fell through to a plain message (done).
async fn wait_command_refused(gateway: &RunningGateway, suffix: &str) {
    wait_input_state(gateway, suffix, "refused").await;
}

#[tokio::test]
async fn bidirectional_tolerates_a_denied_home_destination() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = bidirectional_settings(&fixture, "in", "out", &["in"]);
    settings["access"]["scope"] = json!({"denied_destinations": ["out"]});
    configure_and_enroll(&gateway, "ntfy-bi-denied", settings).await;
    let status = wait_status(&gateway, |status| {
        status["verification"]["ntfy-bi-denied"]["read_ready"] == true
    })
    .await;
    // A denied home only clears the publish route; the read side still subscribes.
    assert!(status["verification"]["ntfy-bi-denied"]["home_route"].is_null());
    assert_eq!(fixture.subscribe_requests().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_since_checkpoint_retries_without_since() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    fixture.set_subscribe_status(Some(400));
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = bidirectional_settings(&fixture, "in", "out", &["in"]);
    settings["baseline"] = json!("baseline-id");
    configure_and_enroll(&gateway, "ntfy-since", settings).await;
    tokio::time::timeout(Duration::from_secs(15), async {
        while fixture.subscribe_requests().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the rejected since resume retries without a since filter");
    let requests = fixture.subscribe_requests();
    assert_eq!(requests[0].2.as_deref(), Some("baseline-id"));
    assert_eq!(requests[1].2, None);
    // The retry without since hits the terminal rejection path.
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-since"]["error"] == "rejected"
    })
    .await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_subscribe_without_since_is_terminal() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    fixture.set_subscribe_status(Some(400));
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-rejected",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-rejected"]["error"] == "rejected"
    })
    .await;
    assert_eq!(fixture.subscribe_requests().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn stream_lines_reassemble_at_and_beyond_the_limits() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-limits",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-limits"]["read_ready"] == true
    })
    .await;

    // A multi-kilobyte line split across two stream reads reassembles.
    fixture.push_segment(&format!(
        "{}{}",
        r#"{"event":"message","id":"big","topic":"in","time":1700000001,"message":""#,
        "y".repeat(2000)
    ));
    fixture.push_segment("\"}\n");
    wait_input_state(&gateway, ":big", "done").await;

    // A line exactly at the 64KiB boundary is still processed.
    let base = json!({"event":"message","id":"exact","topic":"in","time":1700000002,"message":""});
    let mut value = base.clone();
    value["message"] = json!("x".repeat(65536 - base.to_string().len()));
    fixture.push_raw(&format!("{value}"));
    wait_input_state(&gateway, ":exact", "done").await;

    // A line past the limit is skipped without breaking the stream.
    let mut value = base.clone();
    value["id"] = json!("over");
    value["message"] = json!("x".repeat(65536 - base.to_string().len() + 128));
    fixture.push_raw(&format!("{value}"));
    fixture.push_message("after", "in", "after the big line", None);
    wait_input_state(&gateway, ":after", "done").await;
    let status = gateway.messaging_status().await.unwrap();
    assert!(input_row(&status, ":over").is_none());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn message_time_uses_the_event_time_with_a_clock_fallback() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-times",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-times"]["read_ready"] == true
    })
    .await;

    // A missing/zero event time falls back to the local clock in seconds.
    fixture.push_raw("{\"event\":\"message\",\"id\":\"t0\",\"topic\":\"in\",\"time\":0,\"message\":\"m\"}");
    wait_input_state(&gateway, ":t0", "done").await;
    let checkpoint: Value =
        serde_json::from_str(&committed_checkpoint(root.path())).unwrap();
    let fallback = checkpoint["time"].as_i64().unwrap();
    assert!((1_000_000_000..2_000_000_000).contains(&fallback), "{fallback}");

    // A positive event time wins over the clock.
    fixture.push_raw(
        "{\"event\":\"message\",\"id\":\"t2\",\"topic\":\"in\",\"time\":2100000000,\"message\":\"m\"}",
    );
    wait_input_state(&gateway, ":t2", "done").await;
    let checkpoint: Value =
        serde_json::from_str(&committed_checkpoint(root.path())).unwrap();
    assert_eq!(checkpoint["time"].as_i64().unwrap(), 2_100_000_000);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn publish_rate_limit_records_and_obeys_a_bounded_cooldown() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    fixture.set_publish_status(Some(429));
    fixture.set_retry_after(Some(5));
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-cooldown",
        publish_only_settings(&fixture, "alerts"),
    )
    .await;
    let status = wait_status(&gateway, |status| {
        status["verification"]["ntfy-cooldown"]["home_route"].is_string()
    })
    .await;
    let route = status["verification"]["ntfy-cooldown"]["home_route"]
        .as_str()
        .unwrap()
        .to_owned();
    dispatch(
        &gateway,
        "messaging.send",
        &json!({"route": route, "request_id": "cd-1", "text": "first"}),
        true,
    )
    .await
    .unwrap();
    wait_published(&fixture, 1).await;

    // The Retry-After hint lands as a stored cooldown close to five seconds out.
    let db = mercury_engine::db::open(root.path()).unwrap();
    let until: i64 = db
        .query_row(
            "SELECT until_ms FROM messaging_ntfy_cooldowns WHERE topic = 'alerts'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let remaining = until - now_ms();
    assert!((3_000..7_000).contains(&remaining), "{remaining}");

    // A second send inside the window is deferred instead of hitting the API.
    dispatch(
        &gateway,
        "messaging.send",
        &json!({"route": route, "request_id": "cd-2", "text": "second"}),
        true,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(fixture.published().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn subscribe_rate_limit_honors_the_retry_after_hint() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    fixture.set_subscribe_status(Some(429));
    fixture.set_retry_after(Some(7));
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-sub-rl",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-sub-rl"]["error"] == "rate_limited"
    })
    .await;
    // The seven-second hint spaces the retry well past the one-second fallback.
    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert_eq!(fixture.subscribe_requests().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn response_and_error_bodies_are_bounded_exactly() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    fixture.set_publish_pad_to(Some(65536));
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-pad",
        publish_only_settings(&fixture, "alerts"),
    )
    .await;
    let status = wait_status(&gateway, |status| {
        status["verification"]["ntfy-pad"]["home_route"].is_string()
    })
    .await;
    let route = status["verification"]["ntfy-pad"]["home_route"]
        .as_str()
        .unwrap()
        .to_owned();
    dispatch(
        &gateway,
        "messaging.send",
        &json!({"route": route, "request_id": "pad-1", "text": "send"}),
        true,
    )
    .await
    .unwrap();
    wait_published(&fixture, 1).await;
    // A publish response of exactly 64KiB is still accepted.
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-pad"]["publish_ready"] == true
    })
    .await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn subscribe_error_bodies_are_bounded_exactly() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    fixture.set_subscribe_status(Some(429));
    fixture.set_retry_after(Some(30));
    // "subscribe failed" (17 bytes) + 4079 pad bytes = exactly the 4KiB bound.
    fixture.set_subscribe_error_pad(Some(4079));
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-err-pad",
        bidirectional_settings(&fixture, "in", "out", &["in"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-err-pad"]["error"] == "rate_limited"
    })
    .await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn pending_echo_rows_are_cleared_after_publish() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(
        &gateway,
        "ntfy-pending",
        bidirectional_settings(&fixture, "same", "same", &["same"]),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-pending"]["read_ready"] == true
    })
    .await;
    fixture.push_message("m1", "same", "hello", None);
    wait_published(&fixture, 1).await;
    let db = mercury_engine::db::open(root.path()).unwrap();
    let pending: i64 = db
        .query_row("SELECT COUNT(*) FROM messaging_ntfy_pending_echoes", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(pending, 0);
    let confirmed: i64 = db
        .query_row("SELECT COUNT(*) FROM messaging_ntfy_echoes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(confirmed, 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn slash_commands_dispatch_as_commands_not_messages() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = bidirectional_settings(&fixture, "in", "out", &["in"]);
    settings["access"]["operators"] = json!(["in"]);
    configure_and_enroll(&gateway, "ntfy-commands", settings).await;
    wait_status(&gateway, |status| {
        status["verification"]["ntfy-commands"]["read_ready"] == true
    })
    .await;

    // Every recognized command is parsed and refused by shared-actor authority;
    // a deleted match arm would fall through to a plain message (done) instead.
    for (id, text) in [
        ("q1", "/queue"),
        ("h1", "/history"),
        ("c1", "/cpa scan"),
        ("m0", "/model"),
        ("m1", "/model gpt4o"),
        ("s1", "/sethome"),
        ("s2", "/set-home"),
        ("f1", "/fetch-result act-9"),
        ("b1", "/bg cleanup"),
        ("k1", "/skill mytool do things"),
        ("v0", "/voice"),
        ("v1", "/voice on"),
        ("v2", "/voice off"),
        ("v3", "/voice notes"),
        ("v4", "/voice toggle"),
    ] {
        fixture.push_message(id, "in", text, None);
        wait_command_refused(&gateway, &format!(":{id}")).await;
    }

    // Arg-required commands fall through to plain messages when the arg is empty.
    fixture.push_message("f2", "in", "/fetch-result", None);
    wait_input_state(&gateway, ":f2", "done").await;
    fixture.push_message("b2", "in", "/bg", None);
    wait_input_state(&gateway, ":b2", "done").await;
    fixture.push_message("k2", "in", "/skill oneword", None);
    wait_input_state(&gateway, ":k2", "done").await;

    // "/mute" stays last: the first toggle mutes, the second unmutes.
    fixture.push_message("u1", "in", "/mute bogus", None);
    wait_command_refused(&gateway, ":u1").await;
    fixture.push_message("u2", "in", "/mute", None);
    wait_command_refused(&gateway, ":u2").await;
    fixture.push_message("u3", "in", "/mute", None);
    wait_command_refused(&gateway, ":u3").await;

    // Only the empty-arg strings reached the model as messages.
    assert_eq!(model.requests().len(), 3);
    gateway.shutdown().await.unwrap();
}


