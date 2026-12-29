use axum::{
    Json, Router,
    extract::{
        Path, State,
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
    },
    http::HeaderMap,
    response::Response,
    routing::{get, post},
};
use mercury_gateway_core::{
    RunningGateway,
    messaging::{
        EnrollmentCredential,
        test_support::{Model, dispatch},
    },
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

pub(super) const APP_ID: &str = "qq-app-fixture";
pub(super) const APP_SECRET: &str = "qq-app-secret";
const ALICE: &str = "ou_alice";

#[derive(Clone, Debug)]
struct Sent {
    path: String,
    body: Value,
}

#[derive(Default)]
struct Service {
    serial: u64,
    sends: Vec<Sent>,
    identifies: Vec<Value>,
    resumes: Vec<Value>,
    socket: Option<mpsc::UnboundedSender<Value>>,
    sequence: i64,
}

pub(super) struct Fixture {
    pub(super) origin: String,
    service: Arc<Mutex<Service>>,
    task: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    pub(super) async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let ws_url = format!("ws://127.0.0.1:{port}/ws");
        let service = Arc::new(Mutex::new(Service::default()));
        let app = Router::new()
            .route("/app/getAppAccessToken", post(token))
            .route(
                "/gateway",
                get(move || async move { Json(json!({"url": ws_url})) }),
            )
            .route("/users/@me", get(bot))
            .route("/v2/users/{openid}/messages", post(send_user))
            .route("/v2/groups/{group}/messages", post(send_group))
            .route("/ws", get(upgrade))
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

    fn sends(&self) -> Vec<Sent> {
        self.service.lock().unwrap().sends.clone()
    }

    fn take_sends(&self) -> Vec<Sent> {
        std::mem::take(&mut self.service.lock().unwrap().sends)
    }

    fn resumes(&self) -> Vec<Value> {
        self.service.lock().unwrap().resumes.clone()
    }

    fn push_event(&self, event_type: &str, data: Value) {
        let mut service = self.service.lock().unwrap();
        service.sequence += 1;
        let sequence = service.sequence;
        let frame = json!({"op": 0, "s": sequence, "t": event_type, "d": data});
        if let Some(socket) = &service.socket {
            let _ = socket.send(frame);
        }
    }
}

async fn token(Json(body): Json<Value>) -> Json<Value> {
    assert_eq!(body["appId"], APP_ID);
    assert_eq!(body["clientSecret"], APP_SECRET);
    Json(json!({"code":0,"access_token":"fixture-token","expires_in":"7200"}))
}

async fn bot(headers: HeaderMap) -> Json<Value> {
    assert_eq!(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("QQBot fixture-token")
    );
    Json(json!({"code":0,"id":"bot-1","username":"Fixture Bot"}))
}

async fn send_user(
    State(service): State<Arc<Mutex<Service>>>,
    Path(openid): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    send(
        service,
        format!("/v2/users/{openid}/messages"),
        headers,
        body,
    )
}

async fn send_group(
    State(service): State<Arc<Mutex<Service>>>,
    Path(group): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    send(
        service,
        format!("/v2/groups/{group}/messages"),
        headers,
        body,
    )
}

fn send(
    service: Arc<Mutex<Service>>,
    path: String,
    headers: HeaderMap,
    body: Value,
) -> Json<Value> {
    assert_eq!(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("QQBot fixture-token")
    );
    let mut service = service.lock().unwrap();
    service.serial += 1;
    let id = format!("qq-sent-{}", service.serial);
    service.sends.push(Sent { path, body });
    Json(json!({"code":0,"id": id, "timestamp": "2026-12-29T00:00:00Z"}))
}

async fn upgrade(
    State(service): State<Arc<Mutex<Service>>>,
    websocket: WebSocketUpgrade,
) -> Response {
    websocket.on_upgrade(move |socket| run_socket(service, socket))
}

async fn run_socket(service: Arc<Mutex<Service>>, mut socket: WebSocket) {
    let (to_bot, mut outbound) = mpsc::unbounded_channel::<Value>();
    service.lock().unwrap().socket = Some(to_bot);
    let hello = json!({"op": 10, "d": {"heartbeat_interval": 1000}});
    if socket
        .send(WsMessage::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    loop {
        tokio::select! {
            event = outbound.recv() => match event {
                Some(event) => {
                    if socket
                        .send(WsMessage::Text(event.to_string().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                None => return,
            },
            received = socket.recv() => match received {
                Some(Ok(WsMessage::Text(text))) => {
                    let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    match frame["op"].as_i64() {
                        Some(2) => {
                            service.lock().unwrap().identifies.push(frame);
                            service.lock().unwrap().sequence = 1;
                            let ready = json!({
                                "op": 0,
                                "s": 1,
                                "t": "READY",
                                "d": {"session_id":"session-1","user":{"id":"bot-1","username":"Fixture Bot"}}
                            });
                            if socket
                                .send(WsMessage::Text(ready.to_string().into()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        Some(6) => {
                            let sequence = {
                                let mut service = service.lock().unwrap();
                                service.resumes.push(frame);
                                service.sequence
                            };
                            let resumed = json!({"op": 0, "s": sequence, "t": "RESUMED", "d": {}});
                            if socket
                                .send(WsMessage::Text(resumed.to_string().into()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        Some(1) => {
                            if socket
                                .send(WsMessage::Text("{\"op\":11,\"d\":null}".into()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        _ => {}
                    }
                }
                Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => return,
                _ => {}
            }
        }
    }
}

fn model() -> impl std::future::Future<Output = Model> {
    async { Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER) }
}

fn install_qqbot_package(root: &std::path::Path) {
    use mercury_engine::plugins::{Installed, PluginProvenance, PluginSource, updates};
    let row = updates::catalog_for_review(root)
        .unwrap()
        .into_iter()
        .find(|row| row.name == "qqbot")
        .unwrap();
    let source = PluginSource::from_catalog(&row.entry).unwrap();
    let checkout = root.join("plugins/qqbot");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(
        checkout.join("plugin.yaml"),
        "name: qqbot\nversion: 2.0.1\ndescription: Fixture\n",
    )
    .unwrap();
    std::fs::write(checkout.join("__init__.py"), "").unwrap();
    let generation = "generation-0123456789abcdef";
    let packages = root
        .join("plugin-data/qqbot/python-package-generations")
        .join(generation);
    std::fs::create_dir_all(&packages).unwrap();
    let provenance = PluginProvenance::capture(source, &checkout, &[], Some(&packages)).unwrap();
    let installed = Installed {
        name: "qqbot".into(),
        title: "QQ Bot".into(),
        version: "2.0.1".into(),
        description: "Fixture".into(),
        sha: row.entry.sha,
        enabled: true,
        servers: vec!["python".into()],
        skills: vec![],
        revision: 0,
        python_package_generation: Some(generation.into()),
        provenance: Some(provenance),
    };
    std::fs::create_dir_all(root.join("plugins")).unwrap();
    std::fs::write(
        root.join("plugins/installed.json"),
        serde_json::to_vec_pretty(&vec![installed]).unwrap(),
    )
    .unwrap();
}

async fn configure_and_enroll(gateway: &RunningGateway, fixture: &Fixture, name: &str) -> Value {
    let settings = json!({
        "app_id": APP_ID,
        "api_origin": fixture.origin,
        "access": {"users":[ALICE],"operators":[ALICE],"direct_tools":true}
    });
    dispatch(
        gateway,
        "messaging.profile.qqbot.create",
        &json!({"name":name,"settings":settings}),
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
            EnrollmentCredential::new(APP_SECRET.into()).unwrap(),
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
    .expect("QQ Bot gateway status condition")
}

async fn wait_sends(fixture: &Fixture, count: usize) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while fixture.sends().len() < count {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("QQ Bot fixture sends");
}

fn input_row<'a>(status: &'a Value, id: &str) -> &'a Value {
    status["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap_or_else(|| panic!("input row {id} missing from {status}"))
}

#[test]
fn settings_require_an_enabled_qqbot_package() {
    let root = tempfile::tempdir().unwrap();
    let settings = json!({"app_id": APP_ID});
    assert!(crate::configure(root.path(), settings.clone()).is_err());
    install_qqbot_package(root.path());
    assert!(crate::configure(root.path(), settings.clone()).is_ok());
    let mut installed: Vec<mercury_engine::plugins::Installed> =
        serde_json::from_slice(&std::fs::read(root.path().join("plugins/installed.json")).unwrap())
            .unwrap();
    installed[0].enabled = false;
    std::fs::write(
        root.path().join("plugins/installed.json"),
        serde_json::to_vec(&installed).unwrap(),
    )
    .unwrap();
    assert!(crate::configure(root.path(), settings).is_err());
}

#[tokio::test]
async fn qq_bot_conversation_replay_after_reconnect_keeps_one_turn_receipt_and_target() {
    let root = tempfile::tempdir().unwrap();
    install_qqbot_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let status = configure_and_enroll(&gateway, &fixture, "qqbot-one").await;
    assert_eq!(
        status["verification"]["qqbot-one"]["package_version"],
        "2.0.1"
    );

    fixture.push_event(
        "C2C_MESSAGE_CREATE",
        json!({"id":"qq-msg-1","content":"hello","author":{"user_openid":ALICE},"timestamp":"2026-12-29T00:00:00Z"}),
    );
    wait_sends(&fixture, 1).await;
    let first = fixture.take_sends().remove(0);
    assert_eq!(first.path, format!("/v2/users/{ALICE}/messages"));
    assert_eq!(first.body["content"], "answer hello");
    assert_eq!(first.body["msg_id"], "qq-msg-1");
    assert_eq!(first.body["msg_seq"], 1);
    let status = wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "qq-msg-1" && row["state"] == "done")
        })
    })
    .await;
    let turns = model.requests().len();
    let deliveries = status["deliveries"].as_array().unwrap().len();
    gateway.shutdown().await.unwrap();

    let resumed = model.gateway(root.path(), vec![]).await;
    let status = wait_status(&resumed, |status| {
        status["verification"]["qqbot-one"]["ready"] == true
    })
    .await;
    assert_eq!(
        status["verification"]["qqbot-one"]["package_version"],
        "2.0.1"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while fixture.resumes().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let resume = fixture.resumes().remove(0);
    assert_eq!(resume["d"]["session_id"], "session-1");
    assert!(resume["d"]["seq"].as_i64().unwrap() >= 1);

    fixture.push_event(
        "C2C_MESSAGE_CREATE",
        json!({"id":"qq-msg-1","content":"hello","author":{"user_openid":ALICE},"timestamp":"2026-12-29T00:00:00Z"}),
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fixture.sends().len(), 0);
    assert_eq!(model.requests().len(), turns);
    let status = resumed.messaging_status().await.unwrap();
    assert_eq!(status["deliveries"].as_array().unwrap().len(), deliveries);
    assert_eq!(input_row(&status, "qq-msg-1")["state"], "done");

    fixture.push_event(
        "C2C_MESSAGE_CREATE",
        json!({"id":"qq-msg-2","content":"after reconnect","author":{"user_openid":ALICE},"timestamp":"2026-12-29T00:00:01Z"}),
    );
    wait_sends(&fixture, 1).await;
    let followup = fixture.take_sends().remove(0);
    assert_eq!(followup.path, format!("/v2/users/{ALICE}/messages"));
    assert_eq!(followup.body["content"], "answer after reconnect");
    assert_eq!(followup.body["msg_id"], "qq-msg-2");
    assert_eq!(model.requests().len(), turns + 1);

    resumed.enable_adapter("qqbot-one", false).await.unwrap();
    fixture.push_event(
        "C2C_MESSAGE_CREATE",
        json!({"id":"qq-msg-3","content":"disabled","author":{"user_openid":ALICE},"timestamp":"2026-12-29T00:00:02Z"}),
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fixture.sends().len(), 0);
    assert_eq!(model.requests().len(), turns + 1);
    resumed.shutdown().await.unwrap();
}

#[test]
fn settings_and_credentials_are_bound_to_the_application_and_api_origin() {
    use super::{Settings, replace_credential};
    let base = json!({"app_id": APP_ID});
    let mut settings: Settings = serde_json::from_value(base.clone()).unwrap();
    settings.validate().unwrap();
    assert!(!replace_credential(
        &base,
        &json!({"app_id":APP_ID,"intents":12})
    ));
    assert!(replace_credential(&base, &json!({"app_id":"another"})));
    for origin in ["http://localhost:8888", "http://127.0.0.1:1234"] {
        settings.api_origin = Some(origin.into());
        settings.validate().unwrap();
        assert!(replace_credential(
            &base,
            &serde_json::to_value(&settings).unwrap()
        ));
    }
    for origin in [
        "http://example.com:8888",
        "http://localhost",
        "http://user@localhost:1234",
        "http://localhost:1234/path",
    ] {
        settings.api_origin = Some(origin.into());
        assert!(settings.validate().is_err());
    }
    settings.api_origin = None;
    for id in [" ".to_string(), "x".repeat(129), "id\n".to_string()] {
        settings.app_id = id;
        assert!(settings.validate().is_err());
    }
}

#[test]
fn verified_identity_does_not_imply_socket_readiness() {
    use super::{Adapter, AdapterFactory, Api, Connection, Factory, QqBot, Settings};
    for (fixture, expected) in [
        (None, Some("https://api.sgroup.qq.com")),
        (Some("http://localhost:1234"), None),
    ] {
        let settings: Settings =
            serde_json::from_value(json!({"app_id":APP_ID,"api_origin":fixture})).unwrap();
        let (token, api) = settings.origins().unwrap();
        let status = Arc::new(Mutex::new(Value::Null));
        let factory = Factory {
            settings: settings.clone(),
            status: status.clone(),
            package_version: "1".into(),
        };
        assert_eq!(
            factory.descriptor().capabilities.prompt_text,
            super::PROMPT_TEXT
        );
        let adapter = QqBot(Arc::new(Connection {
            api: Api::new(token, api, APP_ID.into(), APP_SECRET.into()),
            settings,
            status,
        }));
        assert!(!adapter.initial_transport_ready());
        let identity = adapter.verified_installation().unwrap();
        assert_eq!(identity.installation, APP_ID);
        assert_eq!(identity.origin.as_deref(), expected);
    }
}
