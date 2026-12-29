use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use base64::Engine;
use cbc::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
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
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpListener, task::JoinHandle};

const APP_ID: &str = "cli_fixture";
const APP_SECRET: &str = "app-secret";
const VERIFY_TOKEN: &str = "verify-token";
const ENCRYPT_KEY: &str = "encrypt-key";
const BOT_OPEN_ID: &str = "ou_bot";
const ALICE: &str = "ou_alice";
const CHAT: &str = "oc_chat_1";

#[derive(Clone, Debug)]
struct Sent {
    kind: &'static str,
    message_id: Option<String>,
    body: Value,
}

#[derive(Default)]
struct Service {
    serial: u64,
    sends: Vec<Sent>,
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
        let origin = format!("http://{}/", listener.local_addr().unwrap());
        let service = Arc::new(Mutex::new(Service::default()));
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(token),
            )
            .route("/open-apis/bot/v3/info", get(bot))
            .route("/open-apis/im/v1/messages", post(create))
            .route("/open-apis/im/v1/messages/{message_id}/reply", post(reply))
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
}

async fn token(Json(body): Json<Value>) -> Json<Value> {
    assert_eq!(body["app_id"], APP_ID);
    assert_eq!(body["app_secret"], APP_SECRET);
    Json(json!({"code":0,"tenant_access_token":"fixture-token","expire":7200}))
}

async fn bot(headers: HeaderMap) -> Json<Value> {
    assert_eq!(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer fixture-token")
    );
    Json(
        json!({"code":0,"bot":{"app_name":"Fixture Bot","open_id":BOT_OPEN_ID,"tenant_key":"tenant-1"}}),
    )
}

async fn create(
    State(service): State<Arc<Mutex<Service>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer fixture-token")
    );
    let mut service = service.lock().unwrap();
    service.serial += 1;
    let id = format!("om_sent_{}", service.serial);
    service.sends.push(Sent {
        kind: "create",
        message_id: None,
        body,
    });
    Json(json!({"code":0,"data":{"message_id":id}}))
}

async fn reply(
    State(service): State<Arc<Mutex<Service>>>,
    Path(message_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer fixture-token")
    );
    let mut service = service.lock().unwrap();
    service.serial += 1;
    let id = format!("om_sent_{}", service.serial);
    service.sends.push(Sent {
        kind: "reply",
        message_id: Some(message_id),
        body,
    });
    Json(json!({"code":0,"data":{"message_id":id}}))
}

fn model() -> impl std::future::Future<Output = Model> {
    async { Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER) }
}

fn install_feishu_package(root: &std::path::Path) {
    use mercury_engine::plugins::{Installed, PluginProvenance, PluginSource, updates};
    let row = updates::catalog_for_review(root)
        .unwrap()
        .into_iter()
        .find(|row| row.name == "feishu")
        .unwrap();
    let source = PluginSource::from_catalog(&row.entry).unwrap();
    let checkout = root.join("plugins/feishu");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(
        checkout.join("plugin.yaml"),
        "name: feishu
version: 2.0.1
description: Fixture
",
    )
    .unwrap();
    std::fs::write(checkout.join("__init__.py"), "").unwrap();
    let generation = "generation-0123456789abcdef";
    let packages = root
        .join("plugin-data/feishu/python-package-generations")
        .join(generation);
    std::fs::create_dir_all(&packages).unwrap();
    let provenance = PluginProvenance::capture(source, &checkout, &[], Some(&packages)).unwrap();
    let installed = Installed {
        name: "feishu".into(),
        title: "Feishu/Lark".into(),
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
        "domain": "feishu",
        "verification_token": VERIFY_TOKEN,
        "encrypt_key": ENCRYPT_KEY,
        "webhook_port": 0,
        "api_origin": fixture.origin,
        "access": {"users":[ALICE],"operators":[ALICE],"direct_tools":true}
    });
    dispatch(
        gateway,
        "messaging.profile.feishu.create",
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
    .expect("Feishu gateway status condition")
}

async fn wait_sends(fixture: &Fixture, count: usize) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while fixture.sends().len() < count {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Feishu fixture sends");
}

fn webhook_url(status: &Value, name: &str) -> String {
    let port = status["verification"][name]["webhook_port"]
        .as_u64()
        .unwrap();
    format!("http://127.0.0.1:{port}{}", crate::intake::WEBHOOK_PATH)
}

pub(super) fn fresh_nonce() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0; 16];
    SystemRandom::new().fill(&mut bytes).unwrap();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub(super) fn sign(body: &[u8], timestamp: &str, nonce: &str, encrypt_key: &str) -> String {
    let input = format!(
        "{timestamp}{nonce}{encrypt_key}{}",
        String::from_utf8_lossy(body)
    );
    let digest = ring::digest::digest(&ring::digest::SHA256, input.as_bytes());
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn post_signed(url: &str, body: Vec<u8>, encrypt_key: &str) -> reqwest::Response {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string();
    let nonce = fresh_nonce();
    let signature = sign(&body, &timestamp, &nonce, encrypt_key);
    reqwest::Client::new()
        .post(url)
        .header("content-type", "application/json")
        .header("x-lark-request-timestamp", timestamp)
        .header("x-lark-request-nonce", nonce)
        .header("x-lark-signature", signature)
        .body(body)
        .send()
        .await
        .unwrap()
}

fn chat_event(event_id: &str, message_id: &str, text: &str) -> Value {
    json!({
        "schema": "2.0",
        "header": {
            "event_id": event_id,
            "event_type": "im.message.receive_v1",
            "token": VERIFY_TOKEN,
            "app_id": APP_ID,
            "tenant_key": "tenant-1"
        },
        "event": {
            "sender": {"sender_id": {"open_id": ALICE}},
            "message": {
                "message_id": message_id,
                "chat_id": CHAT,
                "chat_type": "p2p",
                "message_type": "text",
                "content": json!({"text": text}).to_string()
            }
        }
    })
}

fn card_event(event_id: &str, action_id: &str, response: &str, message_id: &str) -> Value {
    json!({
        "schema": "2.0",
        "header": {
            "event_id": event_id,
            "event_type": "card.action.trigger",
            "token": VERIFY_TOKEN,
            "app_id": APP_ID,
            "tenant_key": "tenant-1"
        },
        "event": {
            "operator": {"open_id": ALICE},
            "token": "card-token-1",
            "action": {
                "tag": "button",
                "value": {
                    "action_id": action_id,
                    "response": response,
                    "chat_id": CHAT,
                    "room_kind": "direct"
                }
            },
            "context": {"open_chat_id": CHAT, "open_message_id": message_id}
        }
    })
}

fn approval_action_id(send: &Sent) -> String {
    let content: Value = serde_json::from_str(send.body["content"].as_str().unwrap()).unwrap();
    content["elements"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|element| element["actions"].as_array().into_iter().flatten())
        .find_map(|button| {
            (button["value"]["response"] == "approve")
                .then(|| button["value"]["action_id"].as_str().unwrap().to_owned())
        })
        .expect("approval button")
}

fn input_row<'a>(status: &'a Value, id: &str) -> &'a Value {
    status["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap_or_else(|| panic!("input row {id} missing from {status}"))
}

pub(super) fn encrypt_payload(payload: &Value, encrypt_key: &str) -> Vec<u8> {
    let plaintext = serde_json::to_vec(payload).unwrap();
    let key = ring::digest::digest(&ring::digest::SHA256, encrypt_key.as_bytes());
    let iv = [7_u8; 16];
    let encryptor = cbc::Encryptor::<aes::Aes256>::new_from_slices(key.as_ref(), &iv).unwrap();
    let message_len = plaintext.len();
    let mut buffer = plaintext;
    buffer.resize(message_len + 16, 0);
    let ciphertext = encryptor
        .encrypt_padded_mut::<Pkcs7>(&mut buffer, message_len)
        .unwrap()
        .to_vec();
    let mut combined = iv.to_vec();
    combined.extend_from_slice(&ciphertext);
    let encoded = base64::engine::general_purpose::STANDARD.encode(combined);
    serde_json::to_vec(&json!({"encrypt": encoded})).unwrap()
}

#[test]
fn settings_accept_feishu_and_lark_domains_and_reject_unknown() {
    let root = tempfile::tempdir().unwrap();
    install_feishu_package(root.path());
    for domain in ["feishu", "lark"] {
        let settings = json!({"app_id": APP_ID, "domain": domain});
        assert!(crate::configure(root.path(), settings).is_ok());
    }
    let unknown = json!({"app_id": APP_ID, "domain": "other"});
    assert!(crate::configure(root.path(), unknown).is_err());
}

#[test]
fn settings_require_an_enabled_feishu_package() {
    let root = tempfile::tempdir().unwrap();
    let settings = json!({"app_id": APP_ID, "domain": "feishu"});
    assert!(crate::configure(root.path(), settings.clone()).is_err());
    install_feishu_package(root.path());
    let configured = crate::configure(root.path(), settings.clone()).unwrap();
    assert!(configured.factory.descriptor().capabilities.threads);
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
async fn feishu_chat_and_card_replay_after_reconnect_keep_one_result() {
    let root = tempfile::tempdir().unwrap();
    install_feishu_package(root.path());
    mercury_engine::settings::ProfileSettings::update(
        root.path(),
        json!({"approval_mode":"manual"}).as_object().unwrap(),
    )
    .unwrap();
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let status = configure_and_enroll(&gateway, &fixture, "feishu-one").await;
    assert_eq!(
        status["verification"]["feishu-one"]["package_version"],
        "2.0.1"
    );
    let url = webhook_url(&status, "feishu-one");

    let response = post_signed(
        &url,
        serde_json::to_vec(&chat_event("evt-chat-1", "om_user_1", "hello")).unwrap(),
        ENCRYPT_KEY,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_sends(&fixture, 1).await;
    let first = fixture.take_sends().remove(0);
    assert_eq!(first.kind, "reply");
    assert_eq!(first.message_id.as_deref(), Some("om_user_1"));
    assert_eq!(first.body["msg_type"], "text");
    let first_key = first.body["uuid"].as_str().unwrap();
    assert!(!first_key.is_empty() && first_key.len() <= 50);
    assert!(
        first.body["content"]
            .as_str()
            .unwrap()
            .contains("answer hello")
    );

    let response = post_signed(
        &url,
        serde_json::to_vec(&chat_event("evt-approval", "om_user_2", "approval")).unwrap(),
        ENCRYPT_KEY,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_sends(&fixture, 1).await;
    let card = fixture.take_sends().remove(0);
    assert_eq!(card.kind, "reply");
    assert_eq!(card.message_id.as_deref(), Some("om_user_2"));
    assert_eq!(card.body["msg_type"], "interactive");
    let action_id = approval_action_id(&card);

    let response = post_signed(
        &url,
        serde_json::to_vec(&card_event(
            "evt-card-1",
            &action_id,
            "approve",
            "om_card_1",
        ))
        .unwrap(),
        ENCRYPT_KEY,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_sends(&fixture, 1).await;
    let decided = fixture.take_sends().remove(0);
    assert_eq!(decided.body["msg_type"], "text");
    assert!(decided.body["content"].as_str().unwrap().contains("answer"));
    let status = wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "evt-card-1" && row["state"] == "done")
        })
    })
    .await;
    assert_eq!(input_row(&status, "evt-card-1")["reason"], "applied");
    let turns = model.requests().len();
    let deliveries = status["deliveries"].as_array().unwrap().len();
    gateway.shutdown().await.unwrap();

    let resumed = model.gateway(root.path(), vec![]).await;
    let status = wait_status(&resumed, |status| {
        status["verification"]["feishu-one"]["ready"] == true
    })
    .await;
    let url = webhook_url(&status, "feishu-one");
    for event in [
        chat_event("evt-chat-1", "om_user_1", "hello"),
        card_event("evt-card-1", &action_id, "approve", "om_card_1"),
    ] {
        let response = post_signed(&url, serde_json::to_vec(&event).unwrap(), ENCRYPT_KEY).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fixture.sends().len(), 0);
    assert_eq!(model.requests().len(), turns);
    let status = resumed.messaging_status().await.unwrap();
    assert_eq!(status["deliveries"].as_array().unwrap().len(), deliveries);
    assert_eq!(input_row(&status, "evt-chat-1")["state"], "done");
    assert_eq!(input_row(&status, "evt-card-1")["reason"], "applied");

    let response = post_signed(
        &url,
        serde_json::to_vec(&chat_event("evt-chat-2", "om_user_3", "after reconnect")).unwrap(),
        ENCRYPT_KEY,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_sends(&fixture, 1).await;
    let followup = fixture.take_sends().remove(0);
    assert_eq!(followup.kind, "reply");
    assert_eq!(followup.message_id.as_deref(), Some("om_user_3"));
    assert!(
        followup.body["content"]
            .as_str()
            .unwrap()
            .contains("answer after reconnect")
    );
    assert_eq!(model.requests().len(), turns + 1);

    resumed.enable_adapter("feishu-one", false).await.unwrap();
    let response = reqwest::Client::new()
        .post(&url)
        .body(serde_json::to_vec(&chat_event("evt-chat-3", "om_user_4", "disabled")).unwrap())
        .send()
        .await;
    assert!(response.is_err() || !response.unwrap().status().is_success());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fixture.sends().len(), 0);
    assert_eq!(model.requests().len(), turns + 1);
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn feishu_webhook_verifies_challenge_token_signature_and_encryption() {
    let root = tempfile::tempdir().unwrap();
    install_feishu_package(root.path());
    let fixture = Fixture::start().await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let status = configure_and_enroll(&gateway, &fixture, "feishu-one").await;
    let url = webhook_url(&status, "feishu-one");
    let client = reqwest::Client::new();

    let challenge = client
        .post(&url)
        .json(&json!({"type":"url_verification","token":VERIFY_TOKEN,"challenge":"abc123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(challenge.status(), StatusCode::OK);
    let malformed = client.post(&url).body("{").send().await.unwrap();
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    for (len, status) in [
        (1024 * 1024, StatusCode::OK),
        (1024 * 1024 + 1, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let mut bytes = json!({"type":"url_verification","token":VERIFY_TOKEN,"challenge":"limit"})
            .to_string()
            .into_bytes();
        bytes.resize(len, b' ');
        assert_eq!(
            client.post(&url).body(bytes).send().await.unwrap().status(),
            status
        );
    }
    assert_eq!(
        challenge.json::<Value>().await.unwrap()["challenge"],
        "abc123"
    );

    let wrong_token = client
        .post(&url)
        .json(&json!({"type":"url_verification","token":"wrong","challenge":"abc123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_token.status(), StatusCode::UNAUTHORIZED);

    let body = serde_json::to_vec(&chat_event("evt-bad-signature", "om_bad", "hello")).unwrap();
    let bad_signature = client
        .post(&url)
        .header("content-type", "application/json")
        .header("x-lark-request-timestamp", "1")
        .header("x-lark-request-nonce", fresh_nonce())
        .header("x-lark-signature", "00")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_signature.status(), StatusCode::UNAUTHORIZED);

    let body = serde_json::to_vec(&chat_event("evt-stale", "om_stale", "hello")).unwrap();
    let stale = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .saturating_sub(3_600)
        .to_string();
    let nonce = fresh_nonce();
    let signature = sign(&body, &stale, &nonce, ENCRYPT_KEY);
    let stale_response = client
        .post(&url)
        .header("content-type", "application/json")
        .header("x-lark-request-timestamp", stale)
        .header("x-lark-request-nonce", nonce)
        .header("x-lark-signature", signature)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(stale_response.status(), StatusCode::UNAUTHORIZED);

    // Once bot verification identifies a tenant, a callback must identify that same tenant.
    for tenant in [None, Some("other-tenant")] {
        let mut event = chat_event("evt-tenant", "om_tenant", "hello");
        let header = event["header"].as_object_mut().unwrap();
        header.remove("tenant_key");
        if let Some(value) = tenant {
            header.insert("tenant_key".into(), json!(value));
        }
        let response = post_signed(&url, serde_json::to_vec(&event).unwrap(), ENCRYPT_KEY).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    let encrypted = encrypt_payload(
        &chat_event("evt-encrypted", "om_encrypted", "encrypted hello"),
        ENCRYPT_KEY,
    );
    let response = post_signed(&url, encrypted, ENCRYPT_KEY).await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_sends(&fixture, 1).await;
    let sent = fixture.take_sends().remove(0);
    assert!(
        sent.body["content"]
            .as_str()
            .unwrap()
            .contains("answer encrypted hello")
    );
    gateway.shutdown().await.unwrap();
}

#[test]
fn credentials_are_replaced_only_for_account_or_origin_changes() {
    let base = json!({"app_id":APP_ID});
    let settings: crate::Settings = serde_json::from_value(base.clone()).unwrap();
    assert_eq!(settings.domain, "feishu");
    assert_eq!(settings.webhook_port, 8765);
    for (origin, valid) in [
        ("http://localhost:8910/", true),
        ("http://external.test:8910/", false),
        ("http://127.0.0.1:8910/path", false),
    ] {
        let mut fixture = settings.clone();
        fixture.api_origin = Some(origin.into());
        assert_eq!(fixture.origin().is_ok(), valid);
    }
    assert_eq!(
        settings.origin().unwrap().as_str(),
        "https://open.feishu.cn/"
    );
    assert!(!crate::replace_credential(&base, &base));
    for key in ["app_id", "api_origin", "domain", "webhook_port"] {
        let mut changed = base.clone();
        changed[key] = json!("other");
        assert_eq!(
            crate::replace_credential(&base, &changed),
            key != "webhook_port"
        );
    }
}

#[tokio::test]
async fn direct_send_has_a_receipt_before_the_transport_is_ready() {
    use mercury_gateway_core::messaging::Adapter;
    let fixture = Fixture::start().await;
    let settings: crate::Settings =
        serde_json::from_value(json!({"app_id": APP_ID, "api_origin":fixture.origin})).unwrap();
    let api = crate::Api::new(settings.origin().unwrap(), APP_ID.into(), APP_SECRET.into());
    let cancel = tokio_util::sync::CancellationToken::new();
    let token = api.tenant_token(&cancel).await.unwrap();
    let id = api
        .send_message(&token, &json!({"receive_id": CHAT}), &cancel)
        .await
        .unwrap();
    assert_eq!(id, "om_sent_1");
    assert_eq!(fixture.sends()[0].body["receive_id"], CHAT);
    let adapter = crate::Feishu(Arc::new(crate::Connection {
        api,
        settings,
        bot_open_id: None,
        tenant_key: None,
        status: Arc::new(Mutex::new(Value::Null)),
    }));
    assert!(!adapter.initial_transport_ready());
    let verified = adapter.verified_installation().unwrap();
    assert_eq!(verified.installation, APP_ID);
    assert!(verified.origin.is_none());
}
