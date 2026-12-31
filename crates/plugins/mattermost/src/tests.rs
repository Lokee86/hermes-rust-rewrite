use axum::{
    Json, Router,
    extract::{
        Query, State,
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use mercury_gateway_core::{
    RunningGateway,
    messaging::{
        Adapter, DeliveryBody, DeliveryIntent, EnrollmentCredential, Prompt, Room, RoomKind,
        test_support::{Model, dispatch},
    },
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

const ALICE: &str = "alice-user";
const BOT: &str = "bot-user";
const BOT_NAME: &str = "mercury-bot";
const TOKEN: &str = "fixture-token";

#[derive(Default)]
struct Service {
    serial: u64,
    posts: Vec<Value>,
    events: Vec<Value>,
    socket: Option<mpsc::UnboundedSender<Value>>,
    queries: Vec<HashMap<String, String>>,
    rate_limit: Option<u64>,
    pongs: u64,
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
        let service = Arc::new(Mutex::new(Service::default()));
        let app = Router::new()
            .route("/api/v4/users/me", get(me))
            .route("/api/v4/posts", post(create_post))
            .route("/api/v4/websocket", get(upgrade))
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

    fn posts(&self) -> Vec<Value> {
        self.service.lock().unwrap().posts.clone()
    }

    fn take_posts(&self) -> Vec<Value> {
        std::mem::take(&mut self.service.lock().unwrap().posts)
    }

    fn set_rate_limit(&self, seconds: u64) {
        self.service.lock().unwrap().rate_limit = Some(seconds);
    }

    fn close_socket(&self) {
        self.service.lock().unwrap().socket.take();
    }

    fn push_ping(&self) {
        if let Some(socket) = &self.service.lock().unwrap().socket {
            let _ = socket.send(json!({"__frame": "ping"}));
        }
    }

    fn pongs(&self) -> u64 {
        self.service.lock().unwrap().pongs
    }

    async fn wait_socket(&self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if self.service.lock().unwrap().socket.is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Mattermost fixture socket");
    }

    fn queries(&self) -> Vec<HashMap<String, String>> {
        self.service.lock().unwrap().queries.clone()
    }

    fn push_posted(&self, seq: i64, channel_type: &str, post: Value) {
        let event = json!({
            "event": "posted",
            "data": {
                "post": post.to_string(),
                "channel_type": channel_type,
                "sender_name": "Alice",
            },
            "broadcast": {},
            "seq": seq,
        });
        let mut service = self.service.lock().unwrap();
        service.events.push(event.clone());
        if let Some(socket) = &service.socket {
            let _ = socket.send(event);
        }
    }
}

fn check_auth(headers: &HeaderMap) {
    assert_eq!(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer fixture-token")
    );
}

async fn me(headers: HeaderMap) -> Json<Value> {
    check_auth(&headers);
    Json(json!({"id": BOT, "username": BOT_NAME}))
}

async fn create_post(
    State(service): State<Arc<Mutex<Service>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    check_auth(&headers);
    let mut service = service.lock().unwrap();
    if let Some(seconds) = service.rate_limit {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", seconds.to_string())],
            Json(json!({})),
        )
            .into_response();
    }
    let ambiguous = body["message"]
        .as_str()
        .is_some_and(|message| message.contains("ambiguous"));
    service.posts.push(body);
    if ambiguous {
        return (StatusCode::BAD_GATEWAY, Json(json!({}))).into_response();
    }
    service.serial += 1;
    (
        StatusCode::CREATED,
        Json(json!({"id": format!("mm-post-{}", service.serial)})),
    )
        .into_response()
}

async fn upgrade(
    State(service): State<Arc<Mutex<Service>>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    websocket: WebSocketUpgrade,
) -> Response {
    check_auth(&headers);
    service.lock().unwrap().queries.push(query.clone());
    websocket.on_upgrade(move |socket| run_socket(service, socket, query))
}

async fn run_socket(
    service: Arc<Mutex<Service>>,
    mut socket: WebSocket,
    query: HashMap<String, String>,
) {
    let (to_bot, mut outbound) = mpsc::unbounded_channel::<Value>();
    let (connection_id, sequence, replay) = {
        let mut service = service.lock().unwrap();
        service.socket = Some(to_bot);
        let connection_id = query
            .get("connection_id")
            .cloned()
            .unwrap_or_else(|| "conn-1".into());
        let sequence = query
            .get("sequence_number")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let replay: Vec<Value> = service
            .events
            .iter()
            .filter(|event| event["seq"].as_i64().unwrap_or(0) > sequence)
            .cloned()
            .collect();
        (connection_id, sequence, replay)
    };
    let _ = sequence;
    let hello = json!({
        "event": "hello",
        "data": {"connection_id": connection_id, "server_version": "fixture"},
        "broadcast": {},
        "seq": 0,
    });
    if socket
        .send(WsMessage::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    for event in replay {
        if socket
            .send(WsMessage::Text(event.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }
    loop {
        tokio::select! {
            event = outbound.recv() => match event {
                Some(event) => {
                    if event["__frame"] == "ping" {
                        if socket.send(WsMessage::Ping(Vec::new().into())).await.is_err() {
                            return;
                        }
                    } else if socket.send(WsMessage::Text(event.to_string().into())).await.is_err() {
                        return;
                    }
                }
                None => return,
            },
            received = socket.recv() => match received {
                Some(Ok(WsMessage::Pong(_))) => service.lock().unwrap().pongs += 1,
                Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => return,
                _ => {}
            },
        }
    }
}

fn model() -> impl std::future::Future<Output = Model> {
    async { Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER) }
}

async fn configure_and_enroll(gateway: &RunningGateway, fixture: &Fixture, name: &str) -> Value {
    let settings = json!({
        "server_url": fixture.origin,
        "access": {
            "users": [ALICE],
            "operators": [ALICE],
            "direct_tools": true,
            "rooms": {"town-1": {"mention_required": true}}
        }
    });
    dispatch(
        gateway,
        "messaging.profile.mattermost.create",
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
    wait_status(gateway, |status| {
        status["verification"][name]["ready"] == true
    })
    .await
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
    .expect("Mattermost gateway status condition")
}

async fn wait_posts(fixture: &Fixture, count: usize) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while fixture.posts().len() < count {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Mattermost fixture posts");
}

fn dm_post(id: &str, message: &str) -> Value {
    json!({
        "id": id,
        "channel_id": "dm-1",
        "user_id": ALICE,
        "message": message,
        "root_id": "",
        "type": "",
    })
}

fn channel_post(id: &str, root_id: &str, message: &str) -> Value {
    json!({
        "id": id,
        "channel_id": "town-1",
        "user_id": ALICE,
        "message": message,
        "root_id": root_id,
        "type": "",
    })
}

#[tokio::test]
async fn mattermost_dm_thread_reconnect_and_replay() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let status = configure_and_enroll(&gateway, &fixture, "mattermost-one").await;
    assert_eq!(status["verification"]["mattermost-one"]["user_id"], BOT);
    assert_eq!(
        status["verification"]["mattermost-one"]["username"],
        BOT_NAME
    );
    fixture.wait_socket().await;

    fixture.push_posted(1, "D", dm_post("post-1", "hello"));
    wait_posts(&fixture, 1).await;
    let first = fixture.take_posts().remove(0);
    assert_eq!(first["channel_id"], "dm-1");
    assert_eq!(first["message"], "answer hello");
    assert!(first.get("root_id").is_none());
    assert_eq!(model.requests().len(), 1);

    fixture.push_posted(
        2,
        "O",
        channel_post("post-2", "root-1", &format!("@{BOT_NAME} thread hello")),
    );
    wait_posts(&fixture, 1).await;
    let second = fixture.take_posts().remove(0);
    assert_eq!(second["channel_id"], "town-1");
    assert_eq!(second["root_id"], "root-1");
    assert_eq!(
        second["message"],
        format!("answer @{BOT_NAME} thread hello")
    );
    assert_eq!(model.requests().len(), 2);
    gateway.shutdown().await.unwrap();

    fixture.push_posted(3, "D", dm_post("post-3", "missed while down"));
    let resumed = model.gateway(root.path(), vec![]).await;
    wait_status(&resumed, |status| {
        status["verification"]["mattermost-one"]["ready"] == true
    })
    .await;
    fixture.wait_socket().await;
    wait_posts(&fixture, 1).await;
    let replayed = fixture.take_posts().remove(0);
    assert_eq!(replayed["channel_id"], "dm-1");
    assert_eq!(replayed["message"], "answer missed while down");
    assert_eq!(model.requests().len(), 3);
    let queries = fixture.queries();
    let reconnect = queries.last().unwrap();
    assert_eq!(
        reconnect.get("connection_id").map(String::as_str),
        Some("conn-1")
    );
    assert_eq!(
        reconnect.get("sequence_number").map(String::as_str),
        Some("2")
    );

    fixture.push_posted(4, "D", dm_post("post-1", "hello"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fixture.posts().len(), 0);
    assert_eq!(model.requests().len(), 3);

    fixture.push_posted(5, "D", dm_post("post-4", "after reconnect"));
    wait_posts(&fixture, 1).await;
    let followup = fixture.take_posts().remove(0);
    assert_eq!(followup["channel_id"], "dm-1");
    assert_eq!(followup["message"], "answer after reconnect");
    assert_eq!(model.requests().len(), 4);

    resumed
        .enable_adapter("mattermost-one", false)
        .await
        .unwrap();
    fixture.push_posted(6, "D", dm_post("post-5", "disabled"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fixture.posts().len(), 0);
    assert_eq!(model.requests().len(), 4);
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_ambiguous_post_does_not_allow_automatic_retry() {
    let fixture = Fixture::start().await;
    let api = crate::api::Api::new(fixture.origin.parse().unwrap(), TOKEN.into());
    let cancel = tokio_util::sync::CancellationToken::new();
    let result = api.create_post("dm-1", None, "ambiguous", &cancel).await;
    assert!(matches!(result, Err(crate::api::ApiError::Uncertain)));
    assert_eq!(fixture.take_posts().len(), 1);
}

fn connection(fixture: &Fixture) -> crate::Connection {
    crate::Connection {
        api: crate::api::Api::new(fixture.origin.parse().unwrap(), TOKEN.into()),
        settings: crate::Settings {
            server_url: fixture.origin.clone(),
            access: Default::default(),
            home: None,
        },
        auth_token: TOKEN.into(),
        user_id: BOT.into(),
        username: BOT_NAME.into(),
        status: Arc::new(Mutex::new(Value::Null)),
    }
}

#[tokio::test]
async fn a_server_dropped_socket_reconnects() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(&gateway, &fixture, "mattermost-reconnect").await;
    fixture.wait_socket().await;
    assert_eq!(fixture.queries().len(), 1);
    fixture.close_socket();
    tokio::time::timeout(Duration::from_secs(10), async {
        while fixture.queries().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Mattermost socket reconnect");
}

#[tokio::test]
async fn a_server_ping_is_ponged_without_reconnect() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(&gateway, &fixture, "mattermost-ping").await;
    fixture.wait_socket().await;
    assert_eq!(fixture.queries().len(), 1);
    fixture.push_ping();
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixture.pongs() < 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Mattermost fixture pong");
    assert_eq!(fixture.queries().len(), 1);
}

#[tokio::test]
async fn a_rate_limited_post_reports_the_server_delay() {
    let fixture = Fixture::start().await;
    fixture.set_rate_limit(7);
    let api = crate::api::Api::new(fixture.origin.parse().unwrap(), TOKEN.into());
    let cancel = tokio_util::sync::CancellationToken::new();
    match api.create_post("dm-1", None, "hello", &cancel).await {
        Err(crate::api::ApiError::RateLimited { retry_after }) => {
            assert_eq!(retry_after, Duration::from_secs(7));
        }
        other => panic!("expected rate limiting, got {other:?}"),
    }
}

#[tokio::test]
async fn a_deny_only_approval_prompt_posts_no_approval_command() {
    let fixture = Fixture::start().await;
    let connection = Arc::new(connection(&fixture));
    let adapter = crate::Mattermost(connection.clone());
    let intent = DeliveryIntent {
        id: "approval-1".into(),
        room: Room {
            kind: RoomKind::Direct,
            chat: "dm-1".into(),
            thread: None,
        },
        reply_anchor: None,
        edit_target: None,
        body: DeliveryBody::Prompt {
            action_id: "action-1".into(),
            prompt: Prompt::Approval {
                text: "Preview shortened and the full command could not be shown here, so only Deny is offered.".into(),
                allow_session: false,
                allow_persistent: false,
                deny_only: true,
            },
        },
    };
    let parts = adapter.prepare(&intent).expect("deny-only prompt");
    assert_eq!(parts.len(), 1);
    let DeliveryBody::Reply(message) = &parts[0].body else {
        panic!("approval prompt must render as text");
    };
    assert!(message.text.ends_with("Reply with /deny"));
    assert!(!message.text.contains("/approve"));
    let cancel = tokio_util::sync::CancellationToken::new();
    connection
        .api
        .create_post("dm-1", None, &message.text, &cancel)
        .await
        .unwrap();
    let posts = fixture.take_posts();
    assert_eq!(posts.len(), 1);
    let posted = posts[0]["message"].as_str().unwrap();
    assert!(posted.ends_with("Reply with /deny"));
    assert!(!posted.contains("/approve"));
}

#[tokio::test]
async fn a_recorded_post_returning_502_is_held_uncertain() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure_and_enroll(&gateway, &fixture, "mattermost-uncertain").await;
    fixture.wait_socket().await;

    fixture.push_posted(1, "D", dm_post("post-1", "ambiguous"));
    wait_posts(&fixture, 1).await;
    wait_status(&gateway, |status| {
        status["deliveries"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["part_state"] == "uncertain"))
    })
    .await;
    assert_eq!(fixture.posts().len(), 1);
    tokio::time::sleep(Duration::from_millis(2_000)).await;
    assert_eq!(fixture.posts().len(), 1);
    assert_eq!(model.requests().len(), 1);
    let recorded = fixture.take_posts();
    assert_eq!(recorded[0]["message"], "answer ambiguous");
    gateway.shutdown().await.unwrap();
}
