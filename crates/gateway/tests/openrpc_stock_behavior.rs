//! Observed stock-client behavior for the nine OpenRPC changes through
//! upstream `56b897886c` (see the evidence table in `crates/gateway/README.md`).
//!
//! The claimed stock surface is the pinned upstream v0.23.3 client fixture
//! (`caafe5389ae585ef77387a962aee05b1bcf17029`) checked against the v0.23.5
//! contract (`a428f5344f777ccafe389c79d5b09384abef1437`). The legacy `?token=`
//! dial stands in for that client's transport. The other peer uses an HTTP
//! session ticket with native framing. Owner tickets are outside this fixture.
use futures_util::{SinkExt, StreamExt};
use mercury_engine::Config;
use mercury_gateway::{Gateway, GatewayConfig, RunningGateway};
use serde_json::{Value, json};
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;
use tokio_tungstenite::{connect_async, tungstenite::{Message, client::IntoClientRequest, http::HeaderValue}};

struct Client {
    socket: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    id: u64,
}

impl Client {
    /// HTTP session ticket plus native subprotocol (local_native is false).
    async fn session(gateway: &RunningGateway) -> Self {
        let http = reqwest::Client::new();
        let ticket: Value = http
            .post(format!("{}/api/auth/ws-ticket", gateway.http_url()))
            .bearer_auth(gateway.token())
            .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        let mut request = format!("{}?native_dial=1", gateway.websocket_url()).into_client_request().unwrap();
        request.headers_mut().insert(
            "sec-websocket-protocol",
            HeaderValue::from_str(&format!("hermes-gateway-v1, hermes-gateway-ticket.{}", ticket["ticket"].as_str().unwrap())).unwrap(),
        );
        let (socket, _) = connect_async(request).await.unwrap();
        let mut client = Self { socket, id: 0 };
        assert_eq!(client.ready().await["session_authority"], true);
        client
    }

    /// The stock client's compatibility dial: `?token=` legacy WebSocket.
    async fn legacy(gateway: &RunningGateway) -> Self {
        let (socket, _) = connect_async(format!("{}?token={}", gateway.websocket_url(), gateway.token())).await.unwrap();
        let mut client = Self { socket, id: 0 };
        assert_eq!(client.ready().await["session_authority"], false);
        client
    }

    async fn ready(&mut self) -> Value {
        let frame = timeout(Duration::from_secs(10), self.socket.next()).await.unwrap().unwrap().unwrap();
        let frame: Value = serde_json::from_str(&frame.into_text().unwrap()).unwrap();
        assert_eq!(frame["params"]["type"], "gateway.ready", "{frame}");
        frame["params"]["payload"].clone()
    }

    /// One raw JSON-RPC round trip; the reply frame is returned unjudged.
    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.socket.send(Message::Text(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string().into())).await.unwrap();
        loop {
            let frame = timeout(Duration::from_secs(30), self.socket.next()).await.unwrap().unwrap().unwrap();
            let frame: Value = serde_json::from_str(&frame.into_text().unwrap()).unwrap();
            if frame["id"] == id {
                return frame;
            }
        }
    }
}

async fn fixture_gateway() -> (TempDir, RunningGateway) {
    let dir = TempDir::new().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    (dir, gateway)
}

fn error_code(frame: &Value) -> i64 {
    frame["error"]["code"].as_i64().unwrap_or_else(|| panic!("expected an error reply: {frame}"))
}

/// The four additions are absent on both client transports: `-32601`
/// `method_not_found` before any access check. `client.capabilities` does not
/// advertise `client_activity`, so a stock client would not send it anyway.
#[tokio::test]
async fn additions_answer_method_not_found_on_every_connection() {
    let (_dir, gateway) = fixture_gateway().await;
    let mut native = Client::session(&gateway).await;
    let capabilities = native.call("client.capabilities", json!({})).await;
    assert_eq!(
        capabilities["result"],
        json!({"server_requests":[],"declines_not_shown":false,"canonical_clarify_batch":false}),
        "{capabilities}"
    );
    let mut legacy = Client::legacy(&gateway).await;
    for (method, params) in [
        ("client.activity", json!({"sessions":[],"idle_seconds":0,"basis":"keyboard"})),
        ("groups.members.update", json!({"room_id":"r1","event_id":"e1","expected_revision":0,"members":[]})),
        ("shared_metrics.desktop_connections", json!({"day":"2026-12-24"})),
        ("vault.update", json!({"id":"item-1","label":"renamed"})),
    ] {
        for client in [&mut native, &mut legacy] {
            let reply = client.call(method, params.clone()).await;
            assert_eq!(error_code(&reply), -32601, "{method}: {reply}");
            assert_eq!(reply["error"]["data"]["reason"], "method_not_found", "{reply}");
        }
    }
}

/// On the stock `?token=` transport every revised method needs a native
/// session (`4001 unsupported_control`); none is a stock-profile read.
#[tokio::test]
async fn revisions_need_a_native_session_on_the_stock_transport() {
    let (_dir, gateway) = fixture_gateway().await;
    let mut legacy = Client::legacy(&gateway).await;
    for (method, params) in [
        ("bot_relay.deliver", json!({"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","profile":"hermes","message":"hi"})),
        ("mcp.catalog", json!({})),
        ("mcp.servers.add", json!({"name":"fixture","config":{"url":"http://127.0.0.1:1234/mcp"}})),
        ("mcp.servers.test", json!({"name":"fixture"})),
        ("skills.reload", json!({})),
    ] {
        let reply = legacy.call(method, params).await;
        assert_eq!(error_code(&reply), 4001, "{method}: {reply}");
        assert_eq!(reply["error"]["data"]["reason"], "unsupported_control", "{reply}");
    }
}

/// The HTTP session ticket can read the empty catalog. The same peer lacks
/// private server access and receives 4403. See src/methods/tests/mcp.rs
/// for the handler fixtures with owner authority.
#[tokio::test]
async fn mcp_catalog_answers_but_server_changes_stay_private() {
    let (_dir, gateway) = fixture_gateway().await;
    let mut native = Client::session(&gateway).await;

    let catalog = native.call("mcp.catalog", json!({})).await;
    assert_eq!(catalog["result"], json!({"servers":[]}), "{catalog}");

    for (method, params) in [
        ("mcp.servers.add", json!({"name":"fixture","config":{"url":"http://127.0.0.1:1234/mcp"}})),
        ("mcp.servers.test", json!({"name":"fixture"})),
    ] {
        let reply = native.call(method, params).await;
        assert_eq!(error_code(&reply), 4403, "{method}: {reply}");
        assert_eq!(reply["error"]["data"]["reason"], "permission_denied", "{reply}");
    }
}

/// `skills.reload` answers the contract keys; `unchanged` and `commands`
/// from the revised schema are absent (implementation gap, recorded in the
/// README table).
#[tokio::test]
async fn skills_reload_returns_the_pre_rendered_output() {
    let (_dir, gateway) = fixture_gateway().await;
    let mut native = Client::session(&gateway).await;
    let reply = native.call("skills.reload", json!({})).await;
    let result = &reply["result"];
    let total = result["result"]["total"].as_u64().expect("installed skill count");
    assert_eq!(result["output"], format!("{total} skills installed"), "{reply}");
    assert_eq!(result["result"], json!({"added":[],"removed":[],"total":total}), "{reply}");
}

/// `bot_relay.deliver` queues the envelope and answers the contract's queued
/// receipt, `session_id` empty while no Bot Chat admission exists.
#[tokio::test]
async fn bot_relay_deliver_queues_and_reports_the_receipt() {
    let (_dir, gateway) = fixture_gateway().await;
    let mut native = Client::session(&gateway).await;
    let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let reply = native.call("bot_relay.deliver", json!({"id":id,"profile":"hermes","message":"hello"})).await;
    let result = &reply["result"];
    assert_eq!(result["status"], "queued", "{reply}");
    assert_eq!(result["delivery_id"], id, "{reply}");
    assert_eq!(result["session_id"], "", "{reply}");
    assert!(result["profile_home"].as_str().is_some_and(|home| !home.is_empty()), "{reply}");
    let bad = native.call("bot_relay.deliver", json!({"id":"xyz","profile":"hermes","message":"hi"})).await;
    assert_eq!(error_code(&bad), 4090, "{bad}");
    let unknown = native.call("bot_relay.deliver", json!({"id":id,"profile":"ghost","message":"hi"})).await;
    assert_eq!(error_code(&unknown), 4092, "{unknown}");
}
