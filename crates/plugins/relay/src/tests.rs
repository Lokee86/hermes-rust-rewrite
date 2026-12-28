//! Loopback connector and native owner. No messaging account or external network.
use super::*;
use axum::{
    Json, Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message as Frame, WebSocket},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use mercury_gateway_core::RunningGateway;
use mercury_gateway_core::messaging::test_support::{Model, dispatch};
use serde_json::json;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::TcpListener,
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::timeout,
};

mod protocol;
mod redial;

const WAIT: Duration = Duration::from_secs(30);
const NAME: &str = "bridge";

struct Connector {
    origin: String,
    sessions: mpsc::UnboundedReceiver<(String, WebSocket)>,
    arrivals: mpsc::UnboundedReceiver<String>,
    scripts: Arc<Mutex<BTreeMap<String, VecDeque<Step>>>>,
    task: JoinHandle<()>,
    attempts: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
}

#[derive(Clone)]
enum Step {
    CloseBeforeDescriptor,
    CloseAfterDescriptor,
    Hold(Arc<Notify>),
}

impl Drop for Connector {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone)]
struct Service {
    secrets: Arc<Mutex<BTreeMap<String, String>>>,
    attempts: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
    sessions: mpsc::UnboundedSender<(String, WebSocket)>,
    arrivals: mpsc::UnboundedSender<String>,
    scripts: Arc<Mutex<BTreeMap<String, VecDeque<Step>>>>,
}

fn descriptor() -> Value {
    json!({
        "contract_version":1, "platform":"telegram", "label":"Telegram",
        "max_message_length":4096, "len_unit":"utf16", "markdown_dialect":"plain",
        "supports_draft_streaming":false, "supports_edit":false, "supports_threads":false,
        "supported_ops":["send"], "future_field":true
    })
}

async fn redeem(
    State(service): State<Service>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let id = body["gatewayId"].as_str().unwrap();
    if headers["authorization"] != "Bearer owner-access"
        || body["enrollmentToken"] != format!("once-{id}")
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if id == "redirect" {
        return axum::response::Redirect::temporary("/other").into_response();
    }
    if id == "oversized" {
        return "private-response".repeat(2000).into_response();
    }
    let mut secrets = service.secrets.lock().unwrap();
    if secrets.contains_key(id) {
        return (StatusCode::CONFLICT, "do not echo private connector data").into_response();
    }
    let key = format!("gateway-key-{id}");
    secrets.insert(id.into(), key.clone());
    Json(
        json!({"gatewayId":id, "tenant":"org", "secret":key, "deliveryKey":"unused-delivery",
        "platformToken":"private-platform-token"}),
    )
    .into_response()
}

fn authenticate(service: &Service, headers: &HeaderMap) -> Option<String> {
    let auth = headers
        .get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?;
    let raw = String::from_utf8(URL_SAFE_NO_PAD.decode(auth).ok()?).ok()?;
    let (signed, mac) = raw.rsplit_once(':')?;
    let (id, expiry) = signed.split_once(':')?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!((now + 240..=now + 300).contains(&expiry.parse::<u64>().unwrap()));
    let table = service.secrets.lock().unwrap();
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, table.get(id)?.as_bytes());
    let tag = ring::hmac::sign(&key, signed.as_bytes());
    let expected: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    (mac == expected).then(|| id.to_string())
}

async fn upgrade(
    State(service): State<Service>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(gateway) = authenticate(&service, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    ws.on_upgrade(move |mut socket| async move {
        let step = service
            .scripts
            .lock()
            .unwrap()
            .get_mut(&gateway)
            .and_then(VecDeque::pop_front);
        if step.is_some() {
            let _ = service.arrivals.send(gateway.clone());
        }
        let attempt = {
            let mut attempts = service.attempts.lock().unwrap();
            let upgrades = attempts.entry(gateway.clone()).or_default();
            upgrades.push(headers["sec-websocket-key"].to_str().unwrap().to_owned());
            upgrades.len()
        };
        let hello = read(&mut socket).await;
        assert_eq!(
            hello,
            json!({"type":"hello","platform":"telegram","botId":"12345"})
        );
        if matches!(&step, Some(Step::CloseBeforeDescriptor)) {
            send_close(&mut socket).await;
            return;
        }
        if gateway == "cold-always" || (gateway == "cold-once" && attempt == 1) {
            socket
                .send(Frame::Close(Some(axum::extract::ws::CloseFrame {
                    code: 4401,
                    reason: "not provisioned".into(),
                })))
                .await
                .unwrap();
            return;
        }
        let mut offer = descriptor();
        if gateway == "unsupported" {
            offer["supported_ops"] = json!(["edit"])
        }
        if gateway == "misrouted" {
            offer["tenant"] = json!("other")
        }
        let mut frame = json!({"type":"descriptor","descriptor":offer});
        if gateway == "foreign" {
            frame["gatewayId"] = json!("other");
        }
        if let Some(Step::Hold(notify)) = &step {
            notify.notified().await;
        }
        send(&mut socket, frame).await;
        if matches!(&step, Some(Step::CloseAfterDescriptor)) {
            send_close(&mut socket).await;
            return;
        }
        let _ = service.sessions.send((gateway, socket));
    })
}

impl Connector {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (tx, sessions) = mpsc::unbounded_channel();
        let (arrivals, arrival_rx) = mpsc::unbounded_channel();
        let scripts = Arc::new(Mutex::new(BTreeMap::new()));
        let attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let service = Service {
            attempts: attempts.clone(),
            sessions: tx,
            secrets: Default::default(),
            arrivals,
            scripts: scripts.clone(),
        };
        let app = Router::new()
            .route("/relay/enroll", post(redeem))
            .route("/relay", get(upgrade))
            .with_state(service);
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            origin,
            task,
            attempts,
            sessions,
            arrivals: arrival_rx,
            scripts,
        }
    }

    fn script(&self, id: &str, steps: Vec<Step>) {
        self.scripts
            .lock()
            .unwrap()
            .entry(id.into())
            .or_default()
            .extend(steps);
    }

    async fn arrival_id(&mut self) -> String {
        timeout(WAIT, self.arrivals.recv())
            .await
            .expect("relay arrival")
            .unwrap()
    }

    fn identity(&self, id: &str) -> Identity {
        Identity {
            connector: format!("{}/relay", self.origin),
            gateway_id: id.into(),
            tenant: "org".into(),
            bot_id: "12345".into(),
        }
    }

    async fn connected(&mut self, expected: &str) -> WebSocket {
        let (id, socket) = timeout(WAIT, self.sessions.recv()).await.unwrap().unwrap();
        assert_eq!(id, expected);
        socket
    }

    async fn attach(&mut self, owner: &RunningGateway, id: &str, user: &str) -> WebSocket {
        self.attach_named(owner, NAME, id, user).await
    }

    async fn attach_named(
        &mut self,
        owner: &RunningGateway,
        name: &str,
        id: &str,
        user: &str,
    ) -> WebSocket {
        let identity = self.identity(id);
        let document = json!({
            "settings":{"identity":identity,"users":[user]},
            "access_token":"owner-access", "enrollment_token":format!("once-{id}")
        });
        let input = cli::Enrollment::read(document.to_string().as_bytes()).unwrap();
        operate_named(owner, name, cli::Operation::Enroll(input)).await;
        // The private owner first authenticates the credential without running
        // intake. Only its new managed generation may handle any events.
        drop(self.connected(id).await);
        let active = self.connected(id).await;
        let public = dispatch(owner, "messaging.profile.relay.list", &json!({}), true)
            .await
            .unwrap();
        assert!(!public.to_string().contains("gateway-key"));
        active
    }
}

async fn operate(owner: &RunningGateway, operation: cli::Operation) {
    operate_named(owner, NAME, operation).await;
}

async fn operate_named(owner: &RunningGateway, name: &str, operation: cli::Operation) {
    cli::apply(name, operation, async |method: &str, params: Value| {
        let body = params.to_string();
        assert!(!body.contains("owner-access") && !body.contains("once-"));
        if method != "messaging.profile.enrollment_complete" {
            assert!(!body.contains("gateway-key"));
        }
        dispatch(owner, method, &params, true)
            .await
            .map_err(|code| anyhow::anyhow!("private operation {method} refused ({code})"))
    })
    .await
    .unwrap();
}

async fn send(socket: &mut WebSocket, frame: Value) {
    socket
        .send(Frame::Text(frame.to_string().into()))
        .await
        .unwrap();
}

async fn send_close(socket: &mut WebSocket) {
    let _ = socket
        .send(Frame::Close(Some(axum::extract::ws::CloseFrame {
            code: 1012,
            reason: "restart".into(),
        })))
        .await;
}

async fn read(socket: &mut WebSocket) -> Value {
    let frame = timeout(WAIT, socket.recv())
        .await
        .expect("relay frame")
        .unwrap()
        .unwrap();
    let Frame::Text(text) = frame else {
        panic!("expected Relay text")
    };
    serde_json::from_str(&text).unwrap()
}

fn input(chat: &str, buffer: &str, text: &str) -> Value {
    json!({"type":"inbound","bufferId":buffer,"event":{
        "message_id":"8","message_type":"text","text":text,
        "source":{"platform":"telegram","chat_type":"dm","chat_id":chat,"user_id":chat}
    }})
}

async fn submit(socket: &mut WebSocket, chat: &str, buffer: &str, text: &str) {
    send(socket, input(chat, buffer, text)).await;
    assert_eq!(
        read(socket).await,
        json!({"type":"inbound_ack","bufferId":buffer})
    );
}

async fn accept(socket: &mut WebSocket, chat: &str, expected: &str, receipt: &str) {
    let outbound = read(socket).await;
    assert_eq!(outbound["type"], "outbound");
    assert_eq!(outbound["botId"], "12345");
    assert_eq!(outbound["action"]["op"], "send");
    assert_eq!(outbound["action"]["chat_id"], chat);
    assert_eq!(outbound["action"]["metadata"]["user_id"], chat);
    assert_eq!(outbound["action"]["content"], expected);
    send(
        socket,
        json!({"type":"outbound_result","requestId":outbound["requestId"],
        "result":{"success":true,"message_id":receipt}}),
    )
    .await;
}

async fn status(owner: &RunningGateway, ready: impl Fn(&Value) -> bool) -> Value {
    timeout(WAIT, async {
        loop {
            let state = owner.messaging_status().await.unwrap();
            if ready(&state) {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("native owner state")
}

async fn sent(owner: &RunningGateway, n: usize) -> Value {
    status(owner, |state| {
        state["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|delivery| delivery["state"] == "sent")
            .count()
            == n
    })
    .await
}

#[tokio::test]
async fn a_policy_change_after_the_lease_leaves_the_single_use_token_unspent() {
    let server = Connector::new().await;
    let home = tempfile::tempdir().unwrap();
    let model = Model::new().await.with_stock_adapter(STOCK_ADAPTER);
    let owner = model.gateway(home.path(), vec![]).await;
    let identity = server.identity("alpha");
    let document = json!({
        "settings":{"identity":identity,"users":["42"]},
        "access_token":"owner-access", "enrollment_token":"once-alpha"
    });
    let input = cli::Enrollment::read(document.to_string().as_bytes()).unwrap();
    let result = cli::apply(
        NAME,
        cli::Operation::Enroll(input),
        async |method: &str, params: Value| {
            let response = dispatch(&owner, method, &params, true).await.unwrap();
            if method == "messaging.profile.enrollment_begin" {
                let revision = owner.adapter_settings().await.unwrap()[0].revision;
                let update = json!({"name":NAME, "revision":revision,
                "settings":{"identity":identity,"users":["71"]}});
                dispatch(&owner, "messaging.profile.relay.update", &update, true)
                    .await
                    .unwrap();
            }
            Ok(response)
        },
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("access policy"));
    assert!(!owner.adapter_settings().await.unwrap()[0].enabled);
    assert!(identity.enroll("owner-access", "once-alpha").await.is_ok());
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn two_profiles_replay_once_and_resume_a_private_notification_on_a_cold_socket() {
    let mut server = Connector::new().await;
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let model = Model::new().await.with_stock_adapter(STOCK_ADAPTER);
    let first = model.gateway(a.path(), vec![]).await;
    let second = model.gateway(b.path(), vec![]).await;
    let mut left = server.attach(&first, "alpha", "42").await;
    let mut right = server.attach(&second, "bravo", "73").await;
    // Invalid buffer IDs must not enter the ledger or steal a later valid event.
    send(&mut left, input("42", "", "invalid")).await;
    submit(&mut left, "42", "one", "apple").await;
    submit(&mut right, "73", "two", "pear").await;
    accept(&mut left, "42", "answer apple", "21").await;
    accept(&mut right, "73", "answer pear", "22").await;
    let before = sent(&first, 1).await;
    let other = sent(&second, 1).await;
    assert_ne!(
        before["input"][0]["connection"],
        other["input"][0]["connection"]
    );
    let route = before["input"][0]["route"].as_str().unwrap().to_owned();
    first.shutdown().await.unwrap();
    drop(left);
    let resumed = model.gateway(a.path(), vec![]).await;
    let mut left = server.connected("alpha").await;
    status(&resumed, |value| {
        value["connections"][0]["health"] == "ready"
    })
    .await;
    resumed
        .send_messaging_notification(&route, "schedule-1", "scheduled".into())
        .unwrap();
    accept(&mut left, "42", "scheduled", "23").await;
    sent(&resumed, 2).await;
    // Only the matching replay may advance the connector buffer.
    send(&mut left, input("42", "conflict", "different")).await;
    submit(&mut left, "42", "replay", "apple").await;
    let after = resumed.messaging_status().await.unwrap();
    assert_eq!(after["input"].as_array().unwrap().len(), 1);
    assert_eq!(after["deliveries"].as_array().unwrap().len(), 2);
    assert_eq!(model.requests().len(), 2);
    operate(&resumed, cli::Operation::Disable).await;
    let closed = timeout(WAIT, left.recv()).await.unwrap();
    assert!(!matches!(closed, Some(Ok(Frame::Text(_)))));
    assert!(!resumed.adapter_settings().await.unwrap()[0].enabled);
    assert!(second.adapter_settings().await.unwrap()[0].enabled);
    resumed.shutdown().await.unwrap();
    second.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failure_with_a_receipt_holds_the_reply_for_review() {
    let mut server = Connector::new().await;
    let home = tempfile::tempdir().unwrap();
    let model = Model::new().await.with_stock_adapter(STOCK_ADAPTER);
    let owner = model.gateway(home.path(), vec![]).await;
    let mut socket = server.attach(&owner, "alpha", "42").await;
    submit(&mut socket, "42", "one", "apple").await;
    let outbound = read(&mut socket).await;
    assert_eq!(outbound["type"], "outbound");
    send(
        &mut socket,
        json!({
            "type": "outbound_result",
            "requestId": outbound["requestId"],
            "result": {"success": false, "message_id": "71"}
        }),
    )
    .await;
    let held = status(&owner, |state| {
        state["deliveries"][0]["part_state"] == "uncertain"
    })
    .await;
    assert_eq!(held["deliveries"][0]["attempt"], 1);
    submit(&mut socket, "42", "replay", "apple").await;
    assert_eq!(
        owner.messaging_status().await.unwrap()["deliveries"],
        held["deliveries"]
    );
    assert_eq!(model.requests().len(), 1);
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_lost_reply_is_uncertain_and_a_revoked_connection_stops() {
    let mut server = Connector::new().await;
    let home = tempfile::tempdir().unwrap();
    let model = Model::new().await.with_stock_adapter(STOCK_ADAPTER);
    let owner = model.gateway(home.path(), vec![]).await;
    let mut socket = server.attach(&owner, "alpha", "42").await;
    submit(&mut socket, "42", "one", "apple").await;
    let outbound = read(&mut socket).await;
    assert_eq!(outbound["type"], "outbound");
    send(
        &mut socket,
        json!({"type":"outbound_result", "requestId":outbound["requestId"],
        "result":{"success":true,"message_id":"69","gatewayId":"bravo"}}),
    )
    .await;
    send(
        &mut socket,
        json!({"type":"outbound_result", "requestId":"wrong-id",
        "result":{"success":true,"message_id":"70"}}),
    )
    .await;
    drop(socket);
    let mut next = server.connected("alpha").await;
    let held = status(&owner, |state| {
        state["deliveries"][0]["part_state"] == "uncertain"
    })
    .await;
    assert_eq!(held["deliveries"][0]["attempt"], 1);
    submit(&mut next, "42", "retry", "apple").await;
    let replayed = owner.messaging_status().await.unwrap();
    assert_eq!(replayed["deliveries"], held["deliveries"]);
    assert_eq!(replayed["input"].as_array().unwrap().len(), 1);
    next.send(Frame::Close(Some(axum::extract::ws::CloseFrame {
        code: 4401,
        reason: "revoked".into(),
    })))
    .await
    .unwrap();
    status(&owner, |state| {
        state["connections"][0]["health"] == "credentials"
    })
    .await;
    assert!(
        timeout(Duration::from_millis(500), server.sessions.recv())
            .await
            .is_err()
    );
    assert_eq!(model.requests().len(), 1);
    owner.shutdown().await.unwrap();
}

fn connection<'a>(state: &'a Value, name: &str) -> &'a Value {
    state["connections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap()
}

fn route_for(state: &Value, connection: &str) -> String {
    state["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["connection"] == connection)
        .unwrap()["route"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn sent_count(state: &Value) -> usize {
    state["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|delivery| delivery["state"] == "sent")
        .count()
}

#[tokio::test]
async fn several_enrolled_identities_keep_their_cold_notifications_across_a_restart() {
    let mut server = Connector::new().await;
    let home = tempfile::tempdir().unwrap();
    let model = Model::new().await.with_stock_adapter(STOCK_ADAPTER);
    let owner = model.gateway(home.path(), vec![]).await;
    let mut left = server.attach_named(&owner, "left", "alpha", "42").await;
    let mut right = server.attach_named(&owner, "right", "bravo", "73").await;
    submit(&mut left, "42", "one", "apple").await;
    submit(&mut right, "73", "two", "pear").await;
    accept(&mut left, "42", "answer apple", "21").await;
    accept(&mut right, "73", "answer pear", "22").await;
    let ready = status(&owner, |state| sent_count(state) == 2).await;
    let alpha_id = connection(&ready, "left")["identity"].as_str().unwrap().to_owned();
    let bravo_id = connection(&ready, "right")["identity"].as_str().unwrap().to_owned();
    assert_ne!(alpha_id, bravo_id);
    let alpha_route = route_for(&ready, &alpha_id);
    let bravo_route = route_for(&ready, &bravo_id);
    assert_ne!(alpha_route, bravo_route);
    owner.shutdown().await.unwrap();
    drop(left);
    drop(right);

    let alpha_hold = Arc::new(Notify::new());
    let bravo_hold = Arc::new(Notify::new());
    server.script(
        "alpha",
        vec![
            Step::CloseAfterDescriptor,
            Step::Hold(alpha_hold.clone()),
        ],
    );
    server.script("bravo", vec![Step::Hold(bravo_hold.clone())]);
    let resumed = model.gateway(home.path(), vec![]).await;
    let mut arrivals = BTreeMap::<String, usize>::new();
    for _ in 0..3 {
        *arrivals.entry(server.arrival_id().await).or_default() += 1;
    }
    assert_eq!(arrivals.get("alpha"), Some(&2));
    assert_eq!(arrivals.get("bravo"), Some(&1));
    let held = status(&resumed, |state| {
        state["connections"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["health"] == "connecting")
    })
    .await;
    assert_eq!(connection(&held, "left")["enabled"].as_bool(), Some(true));
    assert_eq!(connection(&held, "right")["enabled"].as_bool(), Some(true));

    resumed
        .send_messaging_notification(&alpha_route, "schedule-a", "cold alpha".into())
        .unwrap();
    resumed
        .send_messaging_notification(&bravo_route, "schedule-b", "cold bravo".into())
        .unwrap();
    let waiting = resumed.messaging_status().await.unwrap();
    assert_eq!(waiting["deliveries"].as_array().unwrap().len(), 4);
    assert_eq!(sent_count(&waiting), 2);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(sent_count(&resumed.messaging_status().await.unwrap()), 2);

    alpha_hold.notify_one();
    let mut left = server.connected("alpha").await;
    accept(&mut left, "42", "cold alpha", "31").await;
    let between = sent(&resumed, 3).await;
    assert_eq!(sent_count(&between), 3);

    bravo_hold.notify_one();
    let mut right = server.connected("bravo").await;
    accept(&mut right, "73", "cold bravo", "32").await;
    let done = sent(&resumed, 4).await;
    assert_eq!(connection(&done, "left")["health"], "ready");
    assert_eq!(connection(&done, "right")["health"], "ready");
    assert_eq!(model.requests().len(), 2);
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_wake_keeps_the_reconnect_pacing_and_preserves_the_queued_message() {
    let mut server = Connector::new().await;
    let home = tempfile::tempdir().unwrap();
    let model = Model::new().await.with_stock_adapter(STOCK_ADAPTER);
    let owner = model.gateway(home.path(), vec![]).await;
    let mut socket = server.attach(&owner, "alpha", "42").await;
    submit(&mut socket, "42", "one", "apple").await;
    accept(&mut socket, "42", "answer apple", "21").await;
    let ready = sent(&owner, 1).await;
    let route = route_for(&ready, connection(&ready, NAME)["identity"].as_str().unwrap());
    owner.shutdown().await.unwrap();
    drop(socket);

    let hold = Arc::new(Notify::new());
    server.script(
        "alpha",
        vec![Step::CloseBeforeDescriptor, Step::Hold(hold.clone())],
    );
    let resumed = model.gateway(home.path(), vec![]).await;
    assert_eq!(server.arrival_id().await, "alpha");
    resumed
        .send_messaging_notification(&route, "schedule-1", "cold after wake".into())
        .unwrap();
    assert_eq!(server.arrival_id().await, "alpha");
    let held = status(&resumed, |state| {
        connection(state, NAME)["health"] == "connecting"
    })
    .await;
    assert_eq!(sent_count(&held), 1);
    hold.notify_one();
    let mut socket = server.connected("alpha").await;
    accept(&mut socket, "42", "cold after wake", "31").await;
    let done = sent(&resumed, 2).await;
    assert_eq!(connection(&done, NAME)["health"], "ready");
    resumed.shutdown().await.unwrap();
}
